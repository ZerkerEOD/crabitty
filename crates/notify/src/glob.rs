//! Globs for rule conditions (spec 13.1, 13.2): `*` matches any run of
//! characters, `?` exactly one, everything else itself. Compiled once;
//! matching never backtracks beyond one leftmost search per `*`-separated
//! segment, so it costs at most pattern length × text length (both
//! capped) and needs no allocation.

/// Longest pattern, bytes (spec 13.2).
pub const GLOB_MAX: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Char(char),
    One,
}

/// A compiled glob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Glob {
    /// Segments between `*`s (empty ones removed).
    segs: Vec<Vec<Tok>>,
    lead_star: bool,
    trail_star: bool,
    /// The pattern had no `*` at all.
    exact: bool,
}

impl Glob {
    /// Compiles `p`; `None` when it is longer than [`GLOB_MAX`].
    #[must_use]
    pub fn new(p: &str) -> Option<Self> {
        if p.len() > GLOB_MAX {
            return None;
        }
        let parts: Vec<&str> = p.split('*').collect();
        let exact = parts.len() == 1;
        let lead_star = !exact && parts[0].is_empty();
        let trail_star = !exact && parts[parts.len() - 1].is_empty();
        let segs = parts
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.chars()
                    .map(|c| if c == '?' { Tok::One } else { Tok::Char(c) })
                    .collect()
            })
            .collect();
        Some(Self {
            segs,
            lead_star,
            trail_star,
            exact,
        })
    }

    /// Whether `t` matches the whole pattern.
    #[must_use]
    pub fn matches(&self, t: &str) -> bool {
        if self.exact {
            return match self.segs.first() {
                None => t.is_empty(),
                Some(s) => seg_at(s, t, 0) == Some(t.len()),
            };
        }
        let n = self.segs.len();
        if n == 0 {
            return true; // only stars
        }
        let mut pos = 0;
        let mut first = 0;
        if !self.lead_star {
            match seg_at(&self.segs[0], t, 0) {
                Some(e) => pos = e,
                None => return false,
            }
            first = 1;
        }
        let last_anchored = !self.trail_star;
        let middle_end = if last_anchored {
            n.max(first + 1) - 1
        } else {
            n
        };
        for s in &self.segs[first.min(middle_end)..middle_end] {
            match find(s, t, pos) {
                Some(e) => pos = e,
                None => return false,
            }
        }
        if last_anchored && first < n {
            // The last segment must end exactly at the end, after `pos`.
            let s = &self.segs[n - 1];
            let len = s.len();
            // Start `len` characters before the end.
            let mut start = t.len();
            for _ in 0..len {
                match t[..start].char_indices().next_back() {
                    Some((i, _)) => start = i,
                    None => return false,
                }
            }
            return start >= pos && seg_at(s, t, start) == Some(t.len());
        }
        true
    }
}

/// Matches segment `s` at byte offset `at`; the end offset on success.
fn seg_at(s: &[Tok], t: &str, at: usize) -> Option<usize> {
    let mut chars = t[at..].char_indices();
    let mut end = at;
    for tok in s {
        let (i, c) = chars.next()?;
        if let Tok::Char(want) = tok
            && *want != c
        {
            return None;
        }
        end = at + i + c.len_utf8();
    }
    Some(end)
}

/// The leftmost match of `s` at or after `from`; its end offset.
fn find(s: &[Tok], t: &str, from: usize) -> Option<usize> {
    let mut at = from;
    loop {
        if let Some(e) = seg_at(s, t, at) {
            return Some(e);
        }
        let c = t[at..].chars().next()?;
        at += c.len_utf8();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table() {
        let rows: &[(&str, &str, bool)] = &[
            ("", "", true),
            ("", "a", false),
            ("abc", "abc", true),
            ("abc", "abcd", false),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("*", "", true),
            ("*", "anything", true),
            ("**", "x", true),
            ("deploy*", "deploy", true),
            ("deploy*", "deploy-prod", true),
            ("deploy*", "xdeploy", false),
            ("*prod", "eu-prod", true),
            ("*prod", "prod-eu", false),
            ("a*b*c", "abc", true),
            ("a*b*c", "aXbYc", true),
            ("a*b*c", "acb", false),
            ("a*a", "a", false),
            ("a*a", "aa", true),
            ("*a*", "bab", true),
            ("*a*", "bbb", false),
            ("?", "é", true),
            ("??", "é", false),
            ("日*語", "日本語", true),
            ("*?", "", false),
            ("*?", "x", true),
            ("ab*ba", "aba", false),
            ("*ab*ab*", "xabyab", true),
        ];
        for (p, t, want) in rows {
            assert_eq!(Glob::new(p).unwrap().matches(t), *want, "{p:?} ~ {t:?}");
        }
        assert!(Glob::new(&"x".repeat(GLOB_MAX + 1)).is_none());
    }

    #[test]
    fn hostile_pattern_is_bounded() {
        let p = "*a".repeat(GLOB_MAX / 2);
        let g = Glob::new(&p).unwrap();
        let t = "a".repeat(255) + "b";
        let start = std::time::Instant::now();
        assert!(!g.matches(&t));
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }
}
