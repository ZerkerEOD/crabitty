//! A lossless `ssh_config` document (the format of `ssh_config(5)`).
//!
//! The document is a list of [`Line`]s. Each keeps its raw bytes,
//! including its line ending, so [`Document::write`] reproduces the input
//! byte for byte. Each line is also classified ([`Kind`]), so the editor
//! can find `Host`, `Match`, `Include` and options and change only the
//! lines it edits; edits replace or insert whole lines and never touch
//! the bytes of other lines.
//!
//! Hostile input: the file may be anything. Bytes that are not UTF-8 are
//! kept as they are (classified as [`Kind::Other`]); files over
//! [`MAX_BYTES`] are refused; nothing panics.

/// Largest config file read.
pub const MAX_BYTES: usize = 4 << 20;

/// What a line is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Empty or whitespace only.
    Blank,
    /// `# ...`.
    Comment,
    /// `Host patterns...` (starts a block).
    Host(Vec<String>),
    /// `Match criteria...` (starts a block).
    Match(String),
    /// `Include paths...`.
    Include(Vec<String>),
    /// `Keyword value` or `Keyword=value` (keyword lower-cased).
    Option {
        /// Keyword, lower-cased.
        keyword: String,
        /// Value as written (quotes kept).
        value: String,
    },
    /// Not UTF-8, or not understood: kept, never edited.
    Other,
}

/// One line with its terminator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// The bytes, including `\n` or `\r\n` (absent on a last line without
    /// one).
    pub raw: Vec<u8>,
    /// Classification.
    pub kind: Kind,
}

/// A parsed file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Document {
    /// Lines in order.
    pub lines: Vec<Line>,
}

/// The file is over [`MAX_BYTES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge;

impl Document {
    /// Parses a file. UTF-16 files (a byte-order mark) are kept as one
    /// [`Kind::Other`] run; the UI offers a repair (ADR 0104).
    pub fn parse(bytes: &[u8]) -> Result<Self, TooLarge> {
        if bytes.len() > MAX_BYTES {
            return Err(TooLarge);
        }
        let mut lines = Vec::new();
        let mut start = 0;
        while start < bytes.len() {
            let end = bytes[start..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |i| start + i + 1);
            let raw = bytes[start..end].to_vec();
            let kind = classify(&raw);
            lines.push(Line { raw, kind });
            start = end;
        }
        Ok(Self { lines })
    }

    /// The bytes of the document.
    pub fn write(&self) -> Vec<u8> {
        self.lines
            .iter()
            .flat_map(|l| l.raw.iter().copied())
            .collect()
    }

    /// Host patterns of every `Host` line, in order.
    pub fn hosts(&self) -> Vec<&[String]> {
        self.lines
            .iter()
            .filter_map(|l| match &l.kind {
                Kind::Host(p) => Some(p.as_slice()),
                _ => None,
            })
            .collect()
    }

    /// Whether the file uses UTF-16 (ADR 0104: `ssh` cannot read it).
    pub fn looks_utf16(bytes: &[u8]) -> bool {
        bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff])
    }
}

fn classify(raw: &[u8]) -> Kind {
    let Ok(text) = std::str::from_utf8(raw) else {
        return Kind::Other;
    };
    let t = text.trim_end_matches(['\n', '\r']).trim();
    if t.is_empty() {
        return Kind::Blank;
    }
    if t.starts_with('#') {
        return Kind::Comment;
    }
    let split = t
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(t.len());
    let (key, rest) = t.split_at(split);
    let value = rest
        .trim_start()
        .strip_prefix('=')
        .unwrap_or(rest)
        .trim()
        .to_owned();
    let keyword = key.to_ascii_lowercase();
    let words = || {
        value
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    match keyword.as_str() {
        "" => Kind::Other,
        "host" => Kind::Host(words()),
        "match" => Kind::Match(value),
        "include" => Kind::Include(words()),
        _ => Kind::Option { keyword, value },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies() {
        let d = Document::parse(b"# c\n\nHost a b\n  User=x\nMatch host y exec \"z\"\nInclude ~/.ssh/config.d/*\n\xff\xfe\n").unwrap();
        let kinds: Vec<_> = d.lines.iter().map(|l| &l.kind).collect();
        assert_eq!(kinds[0], &Kind::Comment);
        assert_eq!(kinds[1], &Kind::Blank);
        assert_eq!(kinds[2], &Kind::Host(vec!["a".into(), "b".into()]));
        assert_eq!(
            kinds[3],
            &Kind::Option {
                keyword: "user".into(),
                value: "x".into()
            }
        );
        assert!(matches!(kinds[4], Kind::Match(_)));
        assert!(matches!(kinds[5], Kind::Include(_)));
        assert_eq!(kinds[6], &Kind::Other);
    }
}
