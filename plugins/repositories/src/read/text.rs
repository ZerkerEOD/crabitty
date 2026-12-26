//! Text that came from outside (folder and branch names, commit subjects,
//! command lines, what programs said) made fit to be drawn.

/// Longest name of a row, agent or author, in characters.
pub const NAME: usize = 128;
/// Longest branch name, in characters.
pub const BRANCH: usize = 128;
/// Longest commit subject, command line or sentence, in characters.
pub const SUBJECT: usize = 200;
/// Longest path, in bytes.
pub const PATH: usize = 4096;

/// Whether `c` is left out: control characters, line and paragraph
/// separators, the marks that change the direction of writing, invisible
/// marks and tag characters.
#[must_use]
pub fn is_hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{61c}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}')
}

/// `s` on one line without hidden characters, at most `max` characters. A
/// tab or a line break becomes a space.
#[must_use]
pub fn clean(s: &str, max: usize) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\t' | '\n' => Some(' '),
            c if is_hidden(c) => None,
            c => Some(c),
        })
        .take(max)
        .collect()
}

/// The first line of `s` that is not empty, cleaned.
#[must_use]
pub fn first_line(s: &[u8], max: usize) -> String {
    let head = &s[..s.len().min(64 << 10)];
    String::from_utf8_lossy(head)
        .lines()
        .map(|l| clean(l.trim(), max))
        .find(|l| !l.is_empty())
        .unwrap_or_default()
}

/// Whether `s` is 1 to 64 characters of `[A-Za-z0-9._-]`.
#[must_use]
pub fn is_word(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Milliseconds since 1970 of a time such as `2026-12-26T10:11:12Z` (a
/// fraction of a second is dropped, an offset is counted).
#[must_use]
pub fn time_ms(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if !(20..=40).contains(&b.len()) || !s.is_ascii() {
        return None;
    }
    let num = |from: usize, len: usize| -> Option<i64> {
        let part = b.get(from..from + len)?;
        if !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        s.get(from..from + len)?.parse().ok()
    };
    if b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    if !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (h, mi, sec) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    if !(1970..=9999).contains(&y)
        || !(1..=12).contains(&mo)
        || !(1..=31).contains(&d)
        || h > 23
        || mi > 59
        || sec > 60
    {
        return None;
    }
    let mut at = 19;
    if b[at] == b'.' {
        at += 1;
        while b.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
    }
    let offset = match b.get(at)? {
        b'Z' | b'z' if at + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if at + 6 == b.len() && b[at + 3] == b':' => {
            let o = num(at + 1, 2)? * 3600 + num(at + 4, 2)? * 60;
            if *sign == b'+' { o } else { -o }
        }
        _ => return None,
    };
    // Days since 1970 of a date of the Gregorian calendar, with the year
    // counted from March so that the leap day is its last.
    let shifted = if mo <= 2 { y - 1 } else { y };
    let month = (mo + 9) % 12;
    let days = shifted * 365 + shifted / 4 - shifted / 100
        + shifted / 400
        + (month * 306 + 5) / 10
        + (d - 1)
        - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset;
    u64::try_from(secs).ok().map(|s| s * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Broken, a folder or commit could write control functions to the
    // terminal, or turn the direction of the text round it.
    #[test]
    fn hidden_characters_go_and_the_length_is_kept_to() {
        assert_eq!(clean("a\u{1b}[31mb\u{202e}c\u{7f}\u{9b}", 100), "a[31mbc");
        assert_eq!(clean("one\ntwo\tthree\r", 100), "one two three");
        assert_eq!(clean(&"é".repeat(500), NAME).chars().count(), NAME);
        assert_eq!(first_line(b"\n  \nfatal: no\nmore", 200), "fatal: no");
        assert_eq!(first_line(b"", 200), "");
        assert!(is_word("a.b_c-9") && !is_word("") && !is_word("a/b") && !is_word("a b"));
        assert!(!is_word(&"a".repeat(65)));
    }

    // Broken, the age of a CI run would be wrong, or a strange time text
    // would end the program.
    #[test]
    fn times_are_read() {
        assert_eq!(time_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(time_ms("2000-03-01T00:00:00Z"), Some(951_868_800_000));
        assert_eq!(time_ms("2024-02-29T12:00:00.25Z"), Some(1_709_208_000_000));
        assert_eq!(
            time_ms("2024-02-29T14:00:00+02:00"),
            time_ms("2024-02-29T12:00:00Z")
        );
        for bad in [
            "",
            "2024-02-29",
            "2024-13-01T00:00:00Z",
            "2024-01-01T00:00:00",
            "2024-01-01T00:00:00+0200",
            "1969-12-31T23:59:59Z",
            "2024-01-01T00:00:00Zx",
            "éééééééééééééé",
        ] {
            assert_eq!(time_ms(bad), None, "{bad:?}");
        }
    }
}
