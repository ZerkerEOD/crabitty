//! A lossless `ssh_config` document (the format of `ssh_config(5)`).
//!
//! The document is a list of [`Line`]s. Each keeps its raw bytes,
//! including its line ending, so [`Document::write`] reproduces the input
//! byte for byte. Each line is also classified ([`Kind`]), so the editor
//! can find `Host`, `Match`, `Include` and options and change only the
//! lines it edits; edits replace or insert whole lines and never touch
//! the bytes of other lines (the one exception: inserting after a last
//! line that has no line ending gives that line one, otherwise the new
//! line would join it).
//!
//! **Syntax** (`ssh_config(5)`): a keyword, then whitespace or optional
//! whitespace and exactly one `=`, then arguments; keywords are
//! case-insensitive; arguments may be enclosed in double quotes to hold
//! spaces; lines starting with `#` are comments. Our choice where the page
//! is silent: single quotes quote too, a backslash outside quotes escapes
//! the next character, an unquoted word starting with `#` begins a
//! trailing comment, and a line with an unterminated quote is kept as
//! [`Kind::Other`] (never edited).
//!
//! Hostile input: the file may be anything. Bytes that are not UTF-8 are
//! kept as they are (classified as [`Kind::Other`]); files over
//! [`MAX_BYTES`] or [`MAX_LINES`] are refused; a line with more than
//! [`MAX_ARGS`] arguments is [`Kind::Other`]; nothing panics.

/// Largest config file read.
pub const MAX_BYTES: usize = 4 << 20;
/// Most lines in one file.
pub const MAX_LINES: usize = 200_000;
/// Most arguments on one line.
pub const MAX_ARGS: usize = 4096;

/// The UTF-8 byte-order mark.
pub const BOM: &[u8] = b"\xef\xbb\xbf";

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
    Match(Vec<String>),
    /// `Include paths...`.
    Include(Vec<String>),
    /// `Keyword value` or `Keyword=value` (keyword lower-cased, arguments
    /// unquoted).
    Option {
        /// Keyword, lower-cased.
        keyword: String,
        /// Arguments with quotes removed.
        args: Vec<String>,
    },
    /// Not UTF-8, NUL, an unterminated quote, too many arguments: kept,
    /// never edited.
    Other,
}

impl Kind {
    /// Whether the line starts a block (`Host` or `Match`).
    pub fn is_header(&self) -> bool {
        matches!(self, Self::Host(_) | Self::Match(_))
    }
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

impl Line {
    /// The arguments joined by single spaces (for display).
    pub fn value(&self) -> String {
        match &self.kind {
            Kind::Host(a) | Kind::Match(a) | Kind::Include(a) | Kind::Option { args: a, .. } => {
                a.join(" ")
            }
            _ => String::new(),
        }
    }
}

/// A parsed file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Document {
    /// Lines in order.
    pub lines: Vec<Line>,
}

/// The file is over [`MAX_BYTES`] or [`MAX_LINES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "over {} MiB or {MAX_LINES} lines", MAX_BYTES / (1 << 20))
    }
}

/// Why an edit was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    /// A value that cannot be written safely (a quote, a line break, a
    /// control character, or too long).
    BadValue(String),
    /// The line or block named does not exist or is not of that kind.
    NoSuchBlock,
    /// The keyword is not one the editor writes.
    BadKeyword(String),
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadValue(m) => write!(f, "value refused: {m}"),
            Self::NoSuchBlock => f.write_str("no such block"),
            Self::BadKeyword(k) => write!(f, "keyword refused: {k}"),
        }
    }
}

impl std::error::Error for EditError {}

/// A block: the lines from a `Host`/`Match` header up to the next header
/// (or, for the first block, from the start of the file).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// The header line's index; `None` for the lines before the first
    /// header (they apply to every host).
    pub header: Option<usize>,
    /// First line after the header (or 0).
    pub body_start: usize,
    /// One past the last line of the block.
    pub end: usize,
}

impl Document {
    /// Parses a file. UTF-16 files (a byte-order mark) end up as
    /// [`Kind::Other`] lines; the UI offers a repair (ADR 0104).
    pub fn parse(bytes: &[u8]) -> Result<Self, TooLarge> {
        if bytes.len() > MAX_BYTES {
            return Err(TooLarge);
        }
        let mut lines = Vec::new();
        let mut start = 0;
        while start < bytes.len() {
            if lines.len() >= MAX_LINES {
                return Err(TooLarge);
            }
            let end = bytes[start..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |i| start + i + 1);
            let raw = bytes[start..end].to_vec();
            let body = if start == 0 {
                raw.strip_prefix(BOM).unwrap_or(&raw)
            } else {
                &raw[..]
            };
            let kind = classify(body);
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

    /// Whether the file starts with a UTF-8 byte-order mark (`ssh` reads
    /// it as part of the first keyword).
    pub fn has_bom(&self) -> bool {
        self.lines.first().is_some_and(|l| l.raw.starts_with(BOM))
    }

    /// The line ending most lines use (`\r\n` when more lines end with it
    /// than with a bare `\n`).
    pub fn eol(&self) -> &'static str {
        let crlf = self
            .lines
            .iter()
            .filter(|l| l.raw.ends_with(b"\r\n"))
            .count();
        let lf = self.lines.iter().filter(|l| l.raw.ends_with(b"\n")).count();
        if crlf * 2 > lf { "\r\n" } else { "\n" }
    }

    /// The indentation option lines inside blocks use (the first one
    /// found), four spaces otherwise.
    pub fn indent(&self) -> String {
        let mut in_block = false;
        for l in &self.lines {
            if l.kind.is_header() {
                in_block = true;
            } else if in_block && matches!(l.kind, Kind::Option { .. }) {
                let t = text_of(&l.raw);
                let ind: String = t.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
                if !ind.is_empty() {
                    return ind;
                }
            }
        }
        "    ".to_owned()
    }

    /// The blocks in order (the leading global block first, possibly
    /// empty).
    pub fn blocks(&self) -> Vec<Block> {
        let mut out = Vec::new();
        let mut header = None;
        let mut body_start = 0;
        for (i, l) in self.lines.iter().enumerate() {
            if l.kind.is_header() {
                out.push(Block {
                    header,
                    body_start,
                    end: i,
                });
                header = Some(i);
                body_start = i + 1;
            }
        }
        out.push(Block {
            header,
            body_start,
            end: self.lines.len(),
        });
        out
    }

    /// The block whose header is line `header`.
    pub fn block_at(&self, header: usize) -> Option<Block> {
        self.blocks().into_iter().find(|b| b.header == Some(header))
    }

    /// The first `Host` block naming `alias` exactly as one of its
    /// patterns.
    pub fn find_host(&self, alias: &str) -> Option<Block> {
        self.blocks().into_iter().find(|b| {
            b.header.is_some_and(
                |h| matches!(&self.lines[h].kind, Kind::Host(p) if p.iter().any(|x| x == alias)),
            )
        })
    }

    /// Values of `keyword` (lower-case) in a block, in order, with their
    /// line indices.
    pub fn options_in(&self, block: &Block, keyword: &str) -> Vec<(usize, Vec<String>)> {
        (block.body_start..block.end)
            .filter_map(|i| match &self.lines[i].kind {
                Kind::Option { keyword: k, args } if k == keyword => Some((i, args.clone())),
                _ => None,
            })
            .collect()
    }

    /// Replaces line `at` with `text` (plus the line's own ending, or the
    /// document's).
    fn replace_line(&mut self, at: usize, text: &str) {
        let eol =
            line_ending(&self.lines[at].raw).map_or_else(|| self.eol().to_owned(), str::to_owned);
        let eol = if at + 1 == self.lines.len() && line_ending(&self.lines[at].raw).is_none() {
            String::new()
        } else {
            eol
        };
        let mut raw = Vec::new();
        if at == 0 && self.lines[0].raw.starts_with(BOM) {
            raw.extend_from_slice(BOM);
        }
        raw.extend_from_slice(text.as_bytes());
        raw.extend_from_slice(eol.as_bytes());
        let kind = classify(raw.strip_prefix(BOM).unwrap_or(&raw));
        self.lines[at] = Line { raw, kind };
    }

    /// Inserts `text` as a new line before line `at` (`at` may be the
    /// number of lines: append).
    pub fn insert_line(&mut self, at: usize, text: &str) {
        let eol = self.eol();
        if at == self.lines.len()
            && let Some(last) = self.lines.last_mut()
            && line_ending(&last.raw).is_none()
        {
            last.raw.extend_from_slice(eol.as_bytes());
        }
        let mut raw = text.as_bytes().to_vec();
        raw.extend_from_slice(eol.as_bytes());
        let kind = classify(&raw);
        // A line inserted before a BOM-carrying first line: the BOM stays
        // at the start of the file.
        if at == 0 && self.lines.first().is_some_and(|l| l.raw.starts_with(BOM)) {
            let first = &mut self.lines[0];
            first.raw.drain(..BOM.len());
            let mut r = BOM.to_vec();
            r.extend_from_slice(&raw);
            self.lines.insert(0, Line { raw: r, kind });
            return;
        }
        self.lines.insert(at, Line { raw, kind });
    }

    /// Removes lines `range`.
    pub fn remove_lines(&mut self, range: std::ops::Range<usize>) {
        let bom = range.start == 0 && self.has_bom();
        self.lines.drain(range);
        if bom && let Some(first) = self.lines.first_mut() {
            let mut r = BOM.to_vec();
            r.extend_from_slice(&first.raw);
            first.raw = r;
        }
    }

    /// Sets the arguments of `keyword` in the block whose header is line
    /// `header` (`None`: the global block). Existing lines of that keyword
    /// are rewritten in place (indentation, the keyword's spelling, the
    /// separator and a trailing comment kept); extra old lines are
    /// removed; extra new values are inserted after the block's last
    /// option line. An empty `values` removes the keyword.
    pub fn set_option(
        &mut self,
        header: Option<usize>,
        keyword: &str,
        values: &[Vec<String>],
    ) -> Result<(), EditError> {
        check_keyword(keyword)?;
        let key_l = keyword.to_ascii_lowercase();
        let rendered: Vec<String> = values
            .iter()
            .map(|args| render_args(args))
            .collect::<Result<_, _>>()?;
        let block = match header {
            Some(h) => self.block_at(h).ok_or(EditError::NoSuchBlock)?,
            None => self.blocks().remove(0),
        };
        let existing = self.options_in(&block, &key_l);
        let mut removed = 0;
        for (n, (line, _)) in existing.iter().enumerate() {
            let line = line - removed;
            if let Some(args) = rendered.get(n) {
                let t = text_of(&self.lines[line].raw);
                let new = rebuild(t.strip_prefix('\u{feff}').unwrap_or(t), args);
                self.replace_line(line, &new);
            } else {
                self.remove_lines(line..line + 1);
                removed += 1;
            }
        }
        if rendered.len() > existing.len() {
            let block = match header {
                Some(h) => self.block_at(h).ok_or(EditError::NoSuchBlock)?,
                None => self.blocks().remove(0),
            };
            let at = (block.body_start..block.end)
                .rev()
                .find(|&i| matches!(self.lines[i].kind, Kind::Option { .. } | Kind::Include(_)))
                .map_or(block.body_start, |i| i + 1);
            let indent = if header.is_some() {
                self.indent()
            } else {
                String::new()
            };
            for (n, args) in rendered[existing.len()..].iter().enumerate() {
                self.insert_line(at + n, &format!("{indent}{keyword} {args}"));
            }
        }
        Ok(())
    }

    /// Replaces the patterns of the `Host` line `header`.
    pub fn set_host_patterns(
        &mut self,
        header: usize,
        patterns: &[String],
    ) -> Result<(), EditError> {
        if !matches!(self.lines.get(header).map(|l| &l.kind), Some(Kind::Host(_))) {
            return Err(EditError::NoSuchBlock);
        }
        let args = render_args(patterns)?;
        let t = text_of(&self.lines[header].raw);
        let new = rebuild(t.strip_prefix('\u{feff}').unwrap_or(t), &args);
        self.replace_line(header, &new);
        Ok(())
    }

    /// The lines a block occupies for removal: its header, the comment
    /// lines directly above it (no blank line between), and its body up
    /// to the blank lines and comments that end it. Those trailing lines
    /// stay (comments introduce the next block, a blank separates it),
    /// except blank lines when the block is itself preceded by one (so
    /// removing a block never leaves two separators).
    pub fn block_extent(&self, header: usize) -> Option<std::ops::Range<usize>> {
        let b = self.block_at(header)?;
        let mut start = header;
        while start > 0 && matches!(self.lines[start - 1].kind, Kind::Comment) {
            start -= 1;
        }
        let mut end = b.end;
        while end > b.body_start && matches!(self.lines[end - 1].kind, Kind::Comment | Kind::Blank)
        {
            end -= 1;
        }
        let preceded = start == 0 || matches!(self.lines[start - 1].kind, Kind::Blank);
        if preceded {
            while end < b.end && matches!(self.lines[end].kind, Kind::Blank) {
                end += 1;
            }
        }
        Some(start..end)
    }

    /// Removes the block whose header is line `header` (see
    /// [`Self::block_extent`]).
    pub fn remove_block(&mut self, header: usize) -> Result<(), EditError> {
        let r = self.block_extent(header).ok_or(EditError::NoSuchBlock)?;
        self.remove_lines(r);
        Ok(())
    }

    /// Appends a `Host` block at the end: a blank separator line when the
    /// file does not end with one, the header, the options (in order).
    /// Returns the header's line index.
    pub fn append_host(
        &mut self,
        patterns: &[String],
        options: &[(String, Vec<String>)],
    ) -> Result<usize, EditError> {
        let header = render_args(patterns)?;
        let mut body = Vec::new();
        for (k, v) in options {
            check_keyword(k)?;
            body.push(format!("{} {}", k, render_args(v)?));
        }
        let indent = self.indent();
        if self
            .lines
            .last()
            .is_some_and(|l| !matches!(l.kind, Kind::Blank))
        {
            let n = self.lines.len();
            self.insert_line(n, "");
        }
        let at = self.lines.len();
        self.insert_line(at, &format!("Host {header}"));
        for b in body {
            let n = self.lines.len();
            self.insert_line(n, &format!("{indent}{b}"));
        }
        Ok(at)
    }

    /// Where an `Include` belongs at the top of a file (owner spec 5.7
    /// "Insert at the top of the config, before any Host block"): after
    /// the leading comments and blank lines, before the first directive.
    pub fn top_insert_point(&self) -> usize {
        self.lines
            .iter()
            .position(|l| !matches!(l.kind, Kind::Blank | Kind::Comment))
            .unwrap_or(self.lines.len())
    }
}

/// Keywords the editor never writes: they execute commands or load code
/// (owner spec 5.7, ADR 0114 amendment), or change the file graph.
pub const NEVER_WRITTEN: &[&str] = &[
    "proxycommand",
    "localcommand",
    "permitlocalcommand",
    "knownhostscommand",
    "match",
    "include",
    "host",
    "pkcs11provider",
    "securitykeyprovider",
    "xauthlocation",
];

fn check_keyword(k: &str) -> Result<(), EditError> {
    if k.is_empty() || k.len() > 64 || !k.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(EditError::BadKeyword(k.chars().take(64).collect()));
    }
    if NEVER_WRITTEN.contains(&k.to_ascii_lowercase().as_str()) {
        return Err(EditError::BadKeyword(k.to_owned()));
    }
    Ok(())
}

/// Largest value the editor writes.
pub const MAX_VALUE: usize = 1024;

/// Renders arguments for a line: refused if any contains a double quote,
/// a backslash followed by a quote, a line break or another control
/// character; quoted with `"` when it holds whitespace, `#`, `'`, `=` or is
/// empty.
pub fn render_args(args: &[String]) -> Result<String, EditError> {
    if args.is_empty() {
        return Err(EditError::BadValue("no value".into()));
    }
    let mut out = Vec::new();
    for a in args {
        if a.len() > MAX_VALUE {
            return Err(EditError::BadValue("longer than 1024 bytes".into()));
        }
        if a.contains('"') {
            return Err(EditError::BadValue("double quotes are not allowed".into()));
        }
        if a.chars().any(|c| c.is_control() || c == '\u{feff}') {
            return Err(EditError::BadValue(
                "line breaks and control characters are not allowed".into(),
            ));
        }
        let chars: Vec<char> = a.chars().collect();
        if chars.iter().enumerate().any(|(i, &c)| {
            c == '\\'
                && chars
                    .get(i + 1)
                    .is_none_or(|n| matches!(n, '\\' | '\'' | ' ' | '\t'))
        }) {
            return Err(EditError::BadValue(
                "a backslash before a quote, a space, another backslash or at the end".into(),
            ));
        }
        let needs = a.is_empty()
            || a.chars()
                .any(|c| c.is_whitespace() || matches!(c, '#' | '\'' | '='));
        if needs {
            out.push(format!("\"{a}\""));
        } else {
            out.push(a.clone());
        }
    }
    Ok(out.join(" "))
}

/// The line's text without its line ending (lossy for non-UTF-8: only
/// used on lines that classified, which are UTF-8).
fn text_of(raw: &[u8]) -> &str {
    let t = std::str::from_utf8(raw).unwrap_or("");
    t.trim_end_matches(['\n', '\r'])
}

fn line_ending(raw: &[u8]) -> Option<&'static str> {
    if raw.ends_with(b"\r\n") {
        Some("\r\n")
    } else if raw.ends_with(b"\n") {
        Some("\n")
    } else {
        None
    }
}

/// A directive line `t` with its arguments replaced by `args`: the
/// indentation, the keyword as spelled, the separator and a trailing
/// comment are kept (a comment that touched the old arguments is set off
/// by a space, or it would join the new value).
fn rebuild(t: &str, args: &str) -> String {
    let lay = layout(t);
    let sep = if lay.sep.is_empty() { " " } else { lay.sep };
    let gap = if lay.trailer.starts_with('#') {
        " "
    } else {
        ""
    };
    format!(
        "{}{}{sep}{args}{gap}{}",
        lay.indent, lay.keyword, lay.trailer
    )
}

/// The parts of a directive line.
struct Layout<'a> {
    indent: &'a str,
    keyword: &'a str,
    sep: &'a str,
    /// Whitespace before a trailing comment, and the comment.
    trailer: &'a str,
}

fn is_ws(c: char) -> bool {
    c == ' ' || c == '\t' || c == '\r'
}

fn layout(t: &str) -> Layout<'_> {
    let indent_end = t.find(|c: char| !is_ws(c)).unwrap_or(t.len());
    let rest = &t[indent_end..];
    let kw_end = rest
        .find(|c: char| is_ws(c) || c == '=')
        .unwrap_or(rest.len());
    let after_kw = &rest[kw_end..];
    let mut sep_len = after_kw.find(|c: char| !is_ws(c)).unwrap_or(after_kw.len());
    if after_kw[sep_len..].starts_with('=') {
        sep_len += 1;
        sep_len += after_kw[sep_len..]
            .find(|c: char| !is_ws(c))
            .unwrap_or(after_kw.len() - sep_len);
    }
    let args = &after_kw[sep_len..];
    let (comment_at, last_end) = match split_args(args) {
        Ok(s) => (s.comment, s.last_end),
        Err(_) => (None, args.len()),
    };
    let trailer_start = match comment_at {
        Some(_) => last_end,
        None => args.len(),
    };
    let trailer = if comment_at.is_some() {
        &args[trailer_start..]
    } else {
        ""
    };
    Layout {
        indent: &t[..indent_end],
        keyword: &rest[..kw_end],
        sep: &after_kw[..sep_len],
        trailer,
    }
}

/// Arguments split from the rest of a line.
#[derive(Debug, PartialEq, Eq)]
pub struct Split {
    /// The arguments, unquoted.
    pub args: Vec<String>,
    /// Byte offset of a trailing comment's `#`.
    pub comment: Option<usize>,
    /// Byte offset just after the last argument.
    pub last_end: usize,
}

/// Why a line's arguments could not be split.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitError {
    /// A quote is not closed.
    Unterminated,
    /// More than [`MAX_ARGS`] arguments.
    TooMany,
}

/// Splits arguments: whitespace separates; `"…"` and `'…'` quote; a
/// backslash escapes a backslash, a quote or (outside quotes) a space or
/// tab and is kept as written before anything else (so `C:\Users\me`
/// stays a path); an unquoted word starting with `#` begins a comment.
pub fn split_args(s: &str) -> Result<Split, SplitError> {
    let mut args = Vec::new();
    let mut it = s.char_indices().peekable();
    let mut last_end = 0;
    loop {
        while it.peek().is_some_and(|&(_, c)| is_ws(c)) {
            it.next();
        }
        let Some(&(start, c)) = it.peek() else {
            return Ok(Split {
                args,
                comment: None,
                last_end,
            });
        };
        if c == '#' {
            return Ok(Split {
                args,
                comment: Some(start),
                last_end,
            });
        }
        if args.len() >= MAX_ARGS {
            return Err(SplitError::TooMany);
        }
        let mut word = String::new();
        let mut end = start;
        while let Some(&(i, c)) = it.peek() {
            if is_ws(c) {
                break;
            }
            it.next();
            end = i + c.len_utf8();
            match c {
                '"' | '\'' => {
                    let q = c;
                    let mut closed = false;
                    while let Some((j, d)) = it.next() {
                        end = j + d.len_utf8();
                        if d == q {
                            closed = true;
                            break;
                        }
                        if d == '\\'
                            && let Some(&(k, e)) = it.peek()
                            && (e == q || e == '\\')
                        {
                            it.next();
                            end = k + e.len_utf8();
                            word.push(e);
                            continue;
                        }
                        word.push(d);
                    }
                    if !closed {
                        return Err(SplitError::Unterminated);
                    }
                }
                '\\' => match it.peek() {
                    Some(&(j, d)) if matches!(d, '\\' | '"' | '\'' | ' ' | '\t') => {
                        it.next();
                        end = j + d.len_utf8();
                        word.push(d);
                    }
                    // Anything else keeps the backslash (Windows paths).
                    _ => word.push('\\'),
                },
                _ => word.push(c),
            }
        }
        last_end = end;
        args.push(word);
    }
}

fn classify(raw: &[u8]) -> Kind {
    let Ok(text) = std::str::from_utf8(raw) else {
        return Kind::Other;
    };
    if text.contains('\0') {
        return Kind::Other;
    }
    let t = text.trim_end_matches(['\n', '\r']);
    let trimmed = t.trim_matches(is_ws);
    if trimmed.is_empty() {
        return Kind::Blank;
    }
    if trimmed.starts_with('#') {
        return Kind::Comment;
    }
    let lay = layout(t);
    let keyword = lay.keyword.to_ascii_lowercase();
    if keyword.is_empty() {
        return Kind::Other;
    }
    let args_text = &t[lay.indent.len() + lay.keyword.len() + lay.sep.len()..];
    let Ok(split) = split_args(args_text) else {
        return Kind::Other;
    };
    let args = split.args;
    match keyword.as_str() {
        "host" => Kind::Host(args),
        "match" => Kind::Match(args),
        "include" => Kind::Include(args),
        _ => Kind::Option { keyword, args },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn classifies() {
        let d = Document::parse(b"# c\n\nHost a b\n  User=x\nMatch host y exec \"z w\"\nInclude ~/.ssh/config.d/*\n\xff\xfe\n").unwrap();
        let kinds: Vec<_> = d.lines.iter().map(|l| &l.kind).collect();
        assert_eq!(kinds[0], &Kind::Comment);
        assert_eq!(kinds[1], &Kind::Blank);
        assert_eq!(kinds[2], &Kind::Host(s(&["a", "b"])));
        assert_eq!(
            kinds[3],
            &Kind::Option {
                keyword: "user".into(),
                args: s(&["x"])
            }
        );
        assert_eq!(kinds[4], &Kind::Match(s(&["host", "y", "exec", "z w"])));
        assert!(matches!(kinds[5], Kind::Include(_)));
        assert_eq!(kinds[6], &Kind::Other);
    }

    #[test]
    fn splits_quotes_comments_and_separators() {
        let d = Document::parse(
            b"Port = 2222\nHostName=10.0.0.1 # where\nIdentityFile \"~/.ssh/id x\" 'b c'\nUser a\\ b\nBad \"x\n\xef\xbb\xbf\n",
        )
        .unwrap();
        let k = |i: usize| d.lines[i].kind.clone();
        assert_eq!(
            k(0),
            Kind::Option {
                keyword: "port".into(),
                args: s(&["2222"])
            }
        );
        assert_eq!(
            k(1),
            Kind::Option {
                keyword: "hostname".into(),
                args: s(&["10.0.0.1"])
            }
        );
        assert_eq!(
            k(2),
            Kind::Option {
                keyword: "identityfile".into(),
                args: s(&["~/.ssh/id x", "b c"])
            }
        );
        assert_eq!(
            k(3),
            Kind::Option {
                keyword: "user".into(),
                args: s(&["a b"])
            }
        );
        assert_eq!(k(4), Kind::Other);
        // A BOM at the start of a later line is not a BOM: ssh would read it
        // as a keyword, and so do we.
        assert!(matches!(k(5), Kind::Option { .. }));
    }

    #[test]
    fn bom_is_kept_and_ignored_for_classification() {
        let d = Document::parse(b"\xef\xbb\xbfHost a\r\n  User b\r\n").unwrap();
        assert!(d.has_bom());
        assert_eq!(d.lines[0].kind, Kind::Host(s(&["a"])));
        assert_eq!(d.eol(), "\r\n");
    }

    #[test]
    fn set_option_rewrites_in_place() {
        let src = b"Host a\n\tHostName = old.example # keep me\n\tUser x\n\nHost b\n  User y\n";
        let mut d = Document::parse(src).unwrap();
        let h = d.find_host("a").unwrap().header;
        d.set_option(h, "HostName", &[s(&["new.example"])]).unwrap();
        d.set_option(h, "Port", &[s(&["2222"])]).unwrap();
        d.set_option(h, "User", &[]).unwrap();
        assert_eq!(
            String::from_utf8(d.write()).unwrap(),
            "Host a\n\tHostName = new.example # keep me\n\tPort 2222\n\nHost b\n  User y\n"
        );
    }

    #[test]
    fn values_are_quoted_or_refused() {
        assert_eq!(render_args(&s(&["a b"])).unwrap(), "\"a b\"");
        assert_eq!(render_args(&s(&["x#y"])).unwrap(), "\"x#y\"");
        for bad in ["a\"b", "a\nProxyCommand x", "a\rb", "a\0b"] {
            assert!(render_args(&s(&[bad])).is_err(), "{bad:?}");
        }
        let mut d = Document::parse(b"Host a\n").unwrap();
        assert!(matches!(
            d.set_option(Some(0), "ProxyCommand", &[s(&["nc %h %p"])]),
            Err(EditError::BadKeyword(_))
        ));
        assert!(d.set_option(Some(0), "User\nX", &[s(&["a"])]).is_err());
    }

    #[test]
    fn append_and_remove_blocks() {
        let mut d =
            Document::parse(b"# top\nHost a\n  User x\n# about b\nHost b\n  User y").unwrap();
        let at = d
            .append_host(&s(&["c"]), &[("HostName".into(), s(&["c.example"]))])
            .unwrap();
        assert_eq!(
            String::from_utf8(d.write()).unwrap(),
            "# top\nHost a\n  User x\n# about b\nHost b\n  User y\n\nHost c\n  HostName c.example\n"
        );
        let b = d.find_host("b").unwrap().header.unwrap();
        d.remove_block(b).unwrap();
        assert_eq!(
            String::from_utf8(d.write()).unwrap(),
            "# top\nHost a\n  User x\n\nHost c\n  HostName c.example\n"
        );
        assert!(at > 0);
    }

    #[test]
    fn insert_before_bom_line_keeps_bom_first() {
        let mut d = Document::parse(b"\xef\xbb\xbfHost a\n").unwrap();
        d.insert_line(0, "Include x");
        assert_eq!(d.write(), b"\xef\xbb\xbfInclude x\nHost a\n");
        assert_eq!(d.lines[1].kind, Kind::Host(s(&["a"])));
        d.remove_lines(0..1);
        assert_eq!(d.write(), b"\xef\xbb\xbfHost a\n");
    }
}
