//! What may be sent to a desktop, and how it is written.
//!
//! A workspace's name and a monitor's connector come from a record on
//! disk. They are sent only when [`name_ok`] accepts them, and they are
//! written as a string literal by [`quote`], which escapes every byte that
//! could end the literal. Either of the two is enough on its own; both
//! are applied.

use std::fmt::Write as _;

use crate::{Version, Workspace};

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

/// From this version on Hyprland's manual writes a workspace's name as it
/// is; in the versions before, a name follows `name:`.
pub const PLAIN_NAMES_FROM: Version = Version {
    major: 0,
    minor: 57,
    patch: 0,
};

/// Whether Hyprland reads `name`, written as it is, as something other
/// than the workspace of that name: a number, a step from the current
/// workspace, or one of its words for "the workspace before" and "an empty
/// workspace".
fn plain_name_means_more(name: &str) -> bool {
    let bytes = name.as_bytes();
    let stepped = |rest: &[u8]| matches!(rest.first(), Some(b'+' | b'-'));
    bytes.iter().all(u8::is_ascii_digit)
        || stepped(bytes)
        || (matches!(bytes.first(), Some(b'e' | b'm' | b'r')) && stepped(&bytes[1..]))
        || name == "previous"
        || name == "previous_per_monitor"
        || name
            .strip_prefix("empty")
            .is_some_and(|rest| rest.bytes().all(|b| matches!(b, b'm' | b'n')))
}

/// How Hyprland of `version` is told which workspace is meant: the number
/// where the workspace has one, and the name as it is for a special
/// workspace. Any other name follows `name:` before
/// [`PLAIN_NAMES_FROM`] and is written as it is from then on. `None` when
/// the result may not be sent, or when Hyprland would read a name written
/// as it is as something else.
#[must_use]
pub fn workspace_target(workspace: &Workspace, version: Version) -> Option<String> {
    let target = match workspace.number {
        Some(n) if n >= 1 => n.to_string(),
        Some(_) => return None,
        None if workspace.name.starts_with("special:") || workspace.name == "special" => {
            workspace.name.clone()
        }
        None if version < PLAIN_NAMES_FROM => format!("name:{}", workspace.name),
        None if plain_name_means_more(&workspace.name) => return None,
        None => workspace.name.clone(),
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

    const V056: Version = Version {
        major: 0,
        minor: 56,
        patch: 3,
    };
    const V057: Version = Version {
        major: 0,
        minor: 57,
        patch: 2,
    };

    fn ws(name: &str, number: Option<i32>) -> Workspace {
        Workspace {
            name: name.to_owned(),
            number,
        }
    }

    #[test]
    fn a_workspace_is_named_by_its_number_first() {
        for v in [V056, V057] {
            assert_eq!(workspace_target(&ws("3", Some(3)), v).as_deref(), Some("3"));
            assert_eq!(
                workspace_target(&ws("mail", Some(4)), v).as_deref(),
                Some("4")
            );
            assert_eq!(
                workspace_target(&ws("special:pad", None), v).as_deref(),
                Some("special:pad")
            );
            assert_eq!(
                workspace_target(&ws("special", None), v).as_deref(),
                Some("special")
            );
            assert_eq!(workspace_target(&ws("3", Some(0)), v), None);
            assert_eq!(workspace_target(&ws("3", Some(-4)), v), None);
            assert_eq!(workspace_target(&ws("my mail", None), v), None);
            assert_eq!(workspace_target(&ws("my mail", Some(2)), v), None);
            assert_eq!(workspace_target(&ws("", None), v), None);
        }
    }

    #[test]
    fn a_name_follows_its_prefix_before_0_57_and_stands_alone_after() {
        assert_eq!(
            workspace_target(&ws("mail", None), V056).as_deref(),
            Some("name:mail")
        );
        assert_eq!(
            workspace_target(&ws("mail", None), V057).as_deref(),
            Some("mail")
        );
        assert_eq!(
            workspace_target(&ws("mail", None), PLAIN_NAMES_FROM).as_deref(),
            Some("mail")
        );
        // `name:` and the name together stay within the limit.
        assert!(workspace_target(&ws(&"a".repeat(123), None), V056).is_some());
        assert_eq!(workspace_target(&ws(&"a".repeat(124), None), V056), None);
        assert!(workspace_target(&ws(&"a".repeat(128), None), V057).is_some());
        assert_eq!(workspace_target(&ws(&"a".repeat(129), None), V057), None);
    }

    /// Written as it is, a name must not be one of Hyprland's own words
    /// for another workspace. After `name:` it cannot be.
    #[test]
    fn a_name_hyprland_reads_as_something_else_is_not_sent_alone() {
        for name in [
            "7",
            "2147483647",
            "+1",
            "-3",
            "e+1",
            "e-10",
            "m+1",
            "m-2",
            "r+1",
            "previous",
            "previous_per_monitor",
            "empty",
            "emptym",
            "emptyn",
            "emptynm",
        ] {
            assert_eq!(workspace_target(&ws(name, None), V057), None, "{name}");
            assert_eq!(
                workspace_target(&ws(name, None), V056),
                Some(format!("name:{name}")),
                "{name}"
            );
        }
        for name in [
            "m3",
            "e",
            "mail",
            "r2d2",
            "emptying",
            "previous2",
            "web-1",
            "7a",
        ] {
            assert_eq!(
                workspace_target(&ws(name, None), V057).as_deref(),
                Some(name),
                "{name}"
            );
        }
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
