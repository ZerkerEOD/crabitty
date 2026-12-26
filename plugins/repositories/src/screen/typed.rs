//! The terminal's input as the screen takes it: one byte at a time, each
//! only when the loop wants a key. A key of several bytes is read to its end
//! without asking again, so that its bytes stay as close together as the
//! terminal sent them (a lone Escape is known by nothing following it).

use std::io::Read;
use std::time::{Duration, Instant};

use crabitty_tui::input::ESCAPE_TIMEOUT_MS;

/// The end of a bracketed paste.
const PASTE_END: &[u8] = b"\x1b[201~";
/// Most bytes of a paste handed over at once.
const PIECE: usize = 4096;

/// Where in the terminal's input the last byte stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum At {
    /// Between two keys.
    #[default]
    Between,
    /// After an escape character.
    Escape,
    /// In a control sequence, with the first of its parameters' bytes.
    Sequence(Vec<u8>),
    /// Before the last byte of a three-byte key.
    Single,
    /// In a control string (an answer to a question of the probe).
    Text,
    /// In one, after an escape character.
    TextEscape,
    /// In a character, with this many bytes to come.
    Character(u8),
    /// In a paste, with so many bytes of its end seen.
    Paste(usize),
}

/// Follows the input byte by byte.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Follow(At);

impl Follow {
    /// Takes one byte; whether the ones after it belong to the same key,
    /// answer or paste.
    pub fn more_after(&mut self, b: u8) -> bool {
        self.0 = match std::mem::take(&mut self.0) {
            At::Between => Self::first(b),
            At::Escape => match b {
                b'[' => At::Sequence(Vec::new()),
                b'O' => At::Single,
                b']' | b'P' | b'_' | b'^' | b'X' => At::Text,
                // Alt with a key, which may have several bytes of its own.
                b => Self::first(b),
            },
            At::Sequence(mut seen) => match b {
                b'~' if seen == b"200" => At::Paste(0),
                0x1b => At::Escape,
                0x20..=0x3f => {
                    if seen.len() < 4 {
                        seen.push(b);
                    }
                    At::Sequence(seen)
                }
                _ => At::Between,
            },
            At::Single => At::Between,
            At::Text => match b {
                0x07 | 0x18 | 0x1a => At::Between,
                0x1b => At::TextEscape,
                _ => At::Text,
            },
            At::TextEscape => match b {
                b'\\' => At::Between,
                0x1b => At::TextEscape,
                _ => At::Text,
            },
            At::Character(n) => match b {
                0x80..=0xbf if n > 1 => At::Character(n - 1),
                0x80..=0xbf => At::Between,
                b => Self::first(b),
            },
            At::Paste(n) => {
                let n = if b == PASTE_END[n] {
                    n + 1
                } else {
                    usize::from(b == PASTE_END[0])
                };
                if n == PASTE_END.len() {
                    At::Between
                } else {
                    At::Paste(n)
                }
            }
        };
        self.0 != At::Between
    }

    fn first(b: u8) -> At {
        match b {
            0x1b => At::Escape,
            0xc2..=0xdf => At::Character(1),
            0xe0..=0xef => At::Character(2),
            0xf0..=0xf4 => At::Character(3),
            _ => At::Between,
        }
    }

    fn in_paste(&self) -> bool {
        matches!(self.0, At::Paste(_))
    }
}

/// What was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece {
    /// The bytes.
    pub bytes: Vec<u8>,
    /// When the last of them was read: the time between two bytes tells an
    /// Escape from the beginning of another key, however late the loop looks.
    pub at: Instant,
    /// The key goes on: the reader reads on by itself.
    pub more: bool,
}

/// Reads one key (answer, paste) and hands over its bytes as they come;
/// false when the input ended or nobody listens any more.
pub fn read_one(
    input: &mut dyn Read,
    follow: &mut Follow,
    mut to: impl FnMut(Piece) -> bool,
) -> bool {
    let mut bytes = Vec::new();
    let mut last: Option<Instant> = None;
    loop {
        let mut one = [0u8; 1];
        match input.read(&mut one) {
            Ok(n) if n > 0 => {}
            _ => return false,
        }
        let at = Instant::now();
        // What comes this late is a key of its own, as the decoder sees it
        // too: Alt+P begins like an answer that never ends.
        let late = |l: Instant| at.duration_since(l) >= Duration::from_millis(ESCAPE_TIMEOUT_MS);
        if !follow.in_paste() && last.is_some_and(late) {
            *follow = Follow::default();
        }
        last = Some(at);
        let more = follow.more_after(one[0]);
        bytes.push(one[0]);
        // A paste is no key anybody waits for: in larger pieces.
        if more && follow.in_paste() && bytes.len() < PIECE {
            continue;
        }
        let piece = Piece {
            bytes: std::mem::take(&mut bytes),
            at,
            more,
        };
        if !to(piece) {
            return false;
        }
        if !more {
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many bytes of `input` one key is.
    fn one(input: &[u8]) -> usize {
        let mut left = input;
        let mut got = Vec::new();
        let went_on = read_one(&mut left, &mut Follow::default(), |p| {
            got.extend_from_slice(&p.bytes);
            true
        });
        let n = input.len() - left.len();
        assert_eq!(got.len(), n, "handed over what was read: {input:?}");
        assert!(went_on, "{input:?} did not end");
        n
    }

    /// Broken, this shows a key behind the one that opens something taken
    /// along with it, or a key cut in two.
    #[test]
    fn one_key_is_read_and_no_more() {
        for key in [
            &b"e"[..],
            b"\r",
            b"\x1b[A",
            b"\x1b[13;1u",
            b"\x1b[27;5;13~",
            b"\x1b[<0;12;7M",
            b"\x1bOM",
            b"\x1be",
            "\u{e9}".as_bytes(),
            "\u{6f22}".as_bytes(),
            "\u{1f980}".as_bytes(),
            "\x1b\u{e9}".as_bytes(),
            b"\x1b[?62;4c",
            b"\x1bP1+r524742=38\x1b\\",
            b"\x1b]11;rgb:00/00/00\x07",
            b"\x1b[200~two\nlines \x1b[31m and \x1b\x1b[201~",
        ] {
            let mut input = key.to_vec();
            input.extend_from_slice(b"ls\r");
            assert_eq!(one(&input), key.len(), "{key:?}");
        }
    }

    /// Broken, this shows an Escape that waits for the next key before it
    /// does anything.
    #[test]
    fn an_escape_is_handed_over_at_once() {
        let mut got = Vec::new();
        let went_on = read_one(&mut &b"\x1b"[..], &mut Follow::default(), |p| {
            got.push((p.bytes, p.more));
            true
        });
        assert!(!went_on, "the input ended");
        assert_eq!(got, [(b"\x1b".to_vec(), true)]);
    }

    /// Broken, this shows every key after Alt+P read ahead of the loop.
    #[test]
    fn a_key_that_begins_like_an_answer_ends_with_time() {
        struct Slow(Vec<u8>);
        impl Read for Slow {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let b = self.0.remove(0);
                if b == b'e' {
                    std::thread::sleep(Duration::from_millis(4 * ESCAPE_TIMEOUT_MS));
                }
                buf[0] = b;
                Ok(1)
            }
        }
        let mut input = Slow(b"\x1bPels".to_vec());
        assert!(read_one(&mut input, &mut Follow::default(), |_| true));
        assert_eq!(input.0, b"ls");
    }

    /// Broken, this shows a long paste held back until its end, or lost.
    #[test]
    fn a_long_paste_comes_in_pieces() {
        let mut input = b"\x1b[200~".to_vec();
        input.extend(std::iter::repeat_n(b'x', 3 * PIECE));
        input.extend_from_slice(PASTE_END);
        let (mut all, mut pieces) = (Vec::new(), 0);
        assert!(read_one(&mut &input[..], &mut Follow::default(), |p| {
            all.extend_from_slice(&p.bytes);
            pieces += 1;
            true
        }));
        assert_eq!(all, input);
        assert!((4..20).contains(&pieces), "{pieces}");
    }
}
