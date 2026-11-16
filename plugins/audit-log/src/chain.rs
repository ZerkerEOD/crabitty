//! The hash chain (owner spec 5.7: "Hash-chained records").
//!
//! A log file is JSON Lines. Line *n* (from 1) contains `"prev":"<hex>"`,
//! the SHA-256 of line *n − 1*'s bytes without its newline; line 1's
//! `prev` is the SHA-256 of the session header (line 0). Changing,
//! removing or reordering any line breaks every later link, which
//! [`verify`] reports with the first bad line.

use sha2::{Digest, Sha256};

/// SHA-256 of a line, lower-case hex.
pub fn link(line: &[u8]) -> String {
    Sha256::digest(line)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Where a chain breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Broken {
    /// 0-based line index of the first line whose `prev` is wrong or
    /// missing.
    pub line: usize,
}

/// Checks the `"prev"` field of every line after the first.
pub fn verify(log: &[u8]) -> Result<usize, Broken> {
    let lines: Vec<&[u8]> = log
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .collect();
    for i in 1..lines.len() {
        let want = format!("\"prev\":\"{}\"", link(lines[i - 1]));
        let has = lines[i].windows(want.len()).any(|w| w == want.as_bytes());
        if !has {
            return Err(Broken { line: i });
        }
    }
    Ok(lines.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(n: usize) -> Vec<u8> {
        let mut out = b"{\"kind\":\"session\"}\n".to_vec();
        let mut prev = b"{\"kind\":\"session\"}".to_vec();
        for i in 0..n {
            let line = format!(
                "{{\"kind\":\"command\",\"seq\":{i},\"prev\":\"{}\"}}",
                link(&prev)
            );
            out.extend_from_slice(line.as_bytes());
            out.push(b'\n');
            prev = line.into_bytes();
        }
        out
    }

    #[test]
    fn detects_tampering() {
        let log = build(5);
        assert_eq!(verify(&log), Ok(6));
        let s = String::from_utf8(log).unwrap();
        let edited = s.replacen("\"seq\":2", "\"seq\":9", 1);
        assert_eq!(verify(edited.as_bytes()), Err(Broken { line: 4 }));
        let mut lines: Vec<&str> = s.lines().collect();
        lines.remove(2);
        assert_eq!(verify(lines.join("\n").as_bytes()), Err(Broken { line: 2 }));
    }
}
