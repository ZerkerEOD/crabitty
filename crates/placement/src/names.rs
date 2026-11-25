//! What may be sent to a desktop, and how it is written.
//!
//! A workspace's name and a monitor's connector come from a record on
//! disk. They are sent only when [`name_ok`] accepts them, and they are
//! written as a string literal by [`quote`], which escapes every byte that
//! could end the literal. Either of the two is enough on its own; both
//! are applied.

use std::fmt::Write as _;

use crate::Workspace;

/// The longest name that is sent.
pub const MAX_NAME_BYTES: usize = 128;

/// Whether `name` may be sent to a desktop: 1 to 128 bytes of letters,
/// digits and `_ . : + -`. A workspace number (1 to 2^31-1 in decimal) is
/// such a name.
#[must_use]
pub fn name_ok(name: &str) -> bool {
    (1..=MAX_NAME_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'+' | b'-'))
}

/// Whether `part` may be the instance part of a socket path: 1 to 128
/// bytes of letters, digits and `_ . -`, and not a name that means a
/// folder (`.` or `..`).
#[must_use]
pub fn instance_ok(part: &str) -> bool {
    (1..=MAX_NAME_BYTES).contains(&part.len())
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `bytes` as one Lua string literal in double quotes. A backslash and a
/// double quote are escaped, and every byte that is not a printable ASCII
/// character is written as a decimal escape of three digits, so no input
/// ends the literal early.
#[must_use]
pub fn quote(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 2);
    out.push('"');
    for &b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            0x20..=0x7e => out.push(char::from(b)),
            _ => {
                let _ = write!(out, "\\{b:03}");
            }
        }
    }
    out.push('"');
    out
}

/// `name` as a string literal, or `None` when it may not be sent.
#[must_use]
pub fn literal(name: &str) -> Option<String> {
    name_ok(name).then(|| quote(name.as_bytes()))
}

/// How Hyprland is told which workspace is meant: the number where the
/// workspace has one, the name as it is for a special workspace, and
/// `name:` before any other name. `None` when the result may not be
/// sent.
#[must_use]
pub fn workspace_target(workspace: &Workspace) -> Option<String> {
    let target = match workspace.number {
        Some(n) if n >= 1 => n.to_string(),
        Some(_) => return None,
        None if workspace.name.starts_with("special:") || workspace.name == "special" => {
            workspace.name.clone()
        }
        None => format!("name:{}", workspace.name),
    };
    (name_ok(&workspace.name) && name_ok(&target)).then_some(target)
}

/// A window's address as a selector.
#[must_use]
pub fn address_selector(address: u64) -> String {
    format!("address:0x{address:x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCEPTED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.:+-";

    /// Reads one Lua string literal in double quotes from the start of
    /// `text`: what it holds and how many bytes it took. Written from the
    /// Lua reference manual's section on string literals.
    fn read_literal(text: &[u8]) -> Option<(Vec<u8>, usize)> {
        if text.first() != Some(&b'"') {
            return None;
        }
        let mut out = Vec::new();
        let mut i = 1;
        while i < text.len() {
            match text[i] {
                b'"' => return Some((out, i + 1)),
                b'\n' => return None,
                b'\\' => {
                    let next = *text.get(i + 1)?;
                    if next.is_ascii_digit() {
                        let mut value = 0u32;
                        let mut used = 0;
                        while used < 3 && text.get(i + 1 + used).is_some_and(u8::is_ascii_digit) {
                            value = value * 10 + u32::from(text[i + 1 + used] - b'0');
                            used += 1;
                        }
                        out.push(u8::try_from(value).ok()?);
                        i += 1 + used;
                    } else if next == b'\\' || next == b'"' {
                        out.push(next);
                        i += 2;
                    } else {
                        return None;
                    }
                }
                b => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        None
    }

    fn one_literal(input: &[u8]) {
        let text = quote(input);
        let (inner, used) = read_literal(text.as_bytes()).expect("a literal");
        assert_eq!(used, text.len(), "the literal ends at the last byte");
        assert_eq!(inner, input, "the literal holds the input");
        assert!(text.bytes().all(|b| (0x20..=0x7e).contains(&b)));
    }

    #[test]
    fn the_accepted_alphabet_is_the_documented_one() {
        for b in 0..=255u8 {
            let s = [b];
            let Ok(s) = std::str::from_utf8(&s) else {
                continue;
            };
            assert_eq!(name_ok(s), ACCEPTED.contains(&b), "{b}");
        }
        assert!(!name_ok(""));
        assert!(name_ok(&"a".repeat(128)));
        assert!(!name_ok(&"a".repeat(129)));
        assert!(name_ok("2147483647"));
        for bad in [
            "a b", "a\"b", "a\\b", "a\nb", "a,b", "a/b", "a'b", "é", "a)b", "a]]b",
        ] {
            assert!(!name_ok(bad), "{bad:?}");
            assert_eq!(literal(bad), None);
        }
    }

    /// Every accepted name of one or two bytes, and longer ones made of
    /// every accepted byte, gives exactly one string literal.
    #[test]
    fn every_accepted_name_gives_one_string_literal() {
        for &a in ACCEPTED {
            one_literal(&[a]);
            assert_eq!(
                literal(std::str::from_utf8(&[a]).unwrap()).unwrap().len(),
                3
            );
            for &b in ACCEPTED {
                let name = [a, b];
                let text = literal(std::str::from_utf8(&name).unwrap()).expect("accepted");
                let (inner, used) = read_literal(text.as_bytes()).unwrap();
                assert_eq!((inner.as_slice(), used), (&name[..], text.len()));
            }
        }
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..2000 {
            let mut name = Vec::new();
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let len = 1 + (state % 128) as usize;
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                name.push(ACCEPTED[(state % ACCEPTED.len() as u64) as usize]);
            }
            let name = String::from_utf8(name).unwrap();
            assert!(name_ok(&name));
            one_literal(name.as_bytes());
            assert_eq!(literal(&name).unwrap(), format!("\"{name}\""));
        }
    }

    /// The encoder alone is enough: no byte string at all ends the
    /// literal early.
    #[test]
    fn no_byte_string_ends_the_literal() {
        one_literal(b"");
        for a in 0..=255u8 {
            one_literal(&[a]);
            for b in 0..=255u8 {
                one_literal(&[a, b]);
            }
        }
        one_literal(b"\" }) os.execute(\"x\") --");
        one_literal(b"a\\\"b");
        one_literal(b"\\");
        one_literal(b"1\x0723");
        assert_eq!(quote(b"a\"b"), "\"a\\\"b\"");
        assert_eq!(quote(b"\x07" as &[u8]), "\"\\007\"");
    }

    #[test]
    fn a_workspace_is_named_by_its_number_first() {
        let ws = |name: &str, number| Workspace {
            name: name.to_owned(),
            number,
        };
        assert_eq!(workspace_target(&ws("3", Some(3))).as_deref(), Some("3"));
        assert_eq!(workspace_target(&ws("mail", Some(4))).as_deref(), Some("4"));
        assert_eq!(
            workspace_target(&ws("mail", None)).as_deref(),
            Some("name:mail")
        );
        assert_eq!(
            workspace_target(&ws("special:pad", None)).as_deref(),
            Some("special:pad")
        );
        assert_eq!(workspace_target(&ws("3", Some(0))), None);
        assert_eq!(workspace_target(&ws("3", Some(-4))), None);
        assert_eq!(workspace_target(&ws("my mail", None)), None);
        assert_eq!(workspace_target(&ws("my mail", Some(2))), None);
        assert_eq!(workspace_target(&ws("", None)), None);
        // `name:` and the name together stay within the limit.
        assert!(workspace_target(&ws(&"a".repeat(123), None)).is_some());
        assert_eq!(workspace_target(&ws(&"a".repeat(124), None)), None);
    }

    #[test]
    fn an_instance_part_cannot_leave_its_folder() {
        assert!(instance_ok("a1b2c3_1700000000_123456"));
        assert!(instance_ok("v0.57-x"));
        for bad in ["", ".", "..", "a/b", "../x", "a b", "a:b", "a\0b"] {
            assert!(!instance_ok(bad), "{bad:?}");
        }
        assert!(!instance_ok(&"a".repeat(129)));
    }

    #[test]
    fn an_address_is_written_in_hexadecimal() {
        assert_eq!(address_selector(0x55d4_c0a1_b2c0), "address:0x55d4c0a1b2c0");
        assert!(name_ok(&address_selector(u64::MAX)));
    }
}
