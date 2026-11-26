//! The synced config's exclusions (spec 11.5): every table and key at or
//! below a host-only path (`crabitty_config::placement::HOST_ONLY`:
//! `[sessiond]`, `[relay]`, `[services]`, `[sync]`, `[broker]`, `[sharing]`
//! and the per-host tables under `[session.host."…"]`) is cut from the user's file
//! on upload and kept from the local file on apply. The text is never
//! re-serialised: lines are cut and spliced, so everything else (comments,
//! order, quoting, line endings) is kept byte for byte, and for every file
//! `merge_excluded(&strip_excluded(f), f) == f`.
//!
//! What a line belongs to:
//! - A table header (`[t]`, `[[t]]`) and the comment lines directly above
//!   it (no blank line between) start a block that runs to the next such
//!   block; a header at or below a host-only path makes its whole block
//!   host-only.
//! - Inside any block, a key whose full path is at or below a host-only
//!   path (a dotted key such as `sessiond.listen.enabled = true` at the
//!   top, or `host."prod".read_only = true` under `[session]`), with the
//!   comment lines directly above it, is host-only; a multi-line value
//!   takes all its lines.
//! - An inline table that mixes host-only and other keys on one line
//!   cannot be cut by lines: the file is refused (nothing is uploaded).
//!
//! Both directions fail closed: [`try_strip_excluded`] refuses a file it
//! cannot cut (unparsable, or the cut text still holds a host-only path),
//! and [`try_merge_excluded`] refuses a merge whose result would not parse,
//! would lose part of the remote file or part of the local host-only
//! lines. The infallible forms answer what the WP-0 stubs answered on
//! failure: nothing to upload, and the local file unchanged.

use std::ops::Range;

use crabitty_config::placement::is_host_only;
use toml_edit::{Document, InlineTable, Item, Table, Value};

use crate::SyncError;

/// The config text to upload, without the host-only tables and keys; the
/// empty text when the file cannot be cut safely (see
/// [`try_strip_excluded`]).
#[must_use]
pub fn strip_excluded(config_toml: &str) -> String {
    try_strip_excluded(config_toml).unwrap_or_default()
}

/// The remote config with the local file's host-only lines kept; the local
/// file unchanged when the two cannot be merged safely (see
/// [`try_merge_excluded`]).
#[must_use]
pub fn merge_excluded(remote: &str, local: &str) -> String {
    try_merge_excluded(remote, local).unwrap_or_else(|_| local.to_owned())
}

/// [`strip_excluded`], saying why it refuses.
pub fn try_strip_excluded(config_toml: &str) -> Result<String, SyncError> {
    let c = Classified::of(config_toml)?;
    let out = c.kept();
    check_no_host_only(&out)?;
    Ok(out)
}

/// [`merge_excluded`], saying why it refuses. The remote text is cut first
/// (a remote file never brings host-only keys); when its synced form is
/// the local file's, the result is the local file itself.
pub fn try_merge_excluded(remote: &str, local: &str) -> Result<String, SyncError> {
    let r = try_strip_excluded(remote)?;
    let l = Classified::of(local)?;
    if r == l.kept() {
        return Ok(local.to_owned());
    }
    let runs = l.runs();
    if runs.is_empty() {
        return Ok(r);
    }
    let rc = Classified::of(&r)?;
    // Insertion points in the remote text (the line index before which a
    // run goes) and the header line a run needs when its table is gone.
    let mut inserts: Vec<(usize, Option<&str>, &str)> = Vec::with_capacity(runs.len());
    for run in &runs {
        let (at, header) = match &run.anchor {
            None => (rc.root_end(), None),
            Some(h) => match rc.header_by_text(h) {
                Some(i) if run.has_header => (rc.block_end(i), None),
                Some(i) => (rc.content_end(i), None),
                None if run.has_header => (rc.lines.len(), None),
                None => (rc.lines.len(), Some(h.as_str())),
            },
        };
        inserts.push((at, header, &l.text[run.range.clone()]));
    }
    // Stable: runs at one point keep the local order.
    inserts.sort_by_key(|x| x.0);
    // `out` is the result; `expect` what its kept lines must be: the
    // remote's synced text plus the separators and headers added here.
    let mut out = String::with_capacity(local.len() + r.len());
    let mut expect = String::with_capacity(r.len());
    let terminate = |out: &mut String, expect: &mut String, kept: bool| {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
            if kept {
                expect.push('\n');
            }
        }
    };
    let mut last_kept = true;
    let mut k = 0;
    for i in 0..=rc.lines.len() {
        while k < inserts.len() && inserts[k].0 == i {
            let (_, header, piece) = inserts[k];
            terminate(&mut out, &mut expect, last_kept);
            if let Some(h) = header {
                out.push_str(h);
                out.push('\n');
                expect.push_str(h);
                expect.push('\n');
            } else if out.lines().last().is_some_and(is_comment) && !piece.starts_with(['\n', '\r'])
            {
                // A comment right above would attach itself to the run.
                out.push('\n');
                expect.push('\n');
            }
            out.push_str(piece);
            last_kept = false;
            k += 1;
        }
        if let Some(line) = rc.lines.get(i) {
            terminate(&mut out, &mut expect, last_kept);
            out.push_str(&r[line.clone()]);
            expect.push_str(&r[line.clone()]);
            last_kept = true;
        }
    }
    // The result keeps the remote's synced text and every local host-only
    // line, or it is refused.
    let oc = Classified::of(&out).map_err(|_| SyncError::Invalid("merged config (unparsable)"))?;
    if oc.kept() != expect || line_set(&oc.excluded_text()) != line_set(&l.excluded_text()) {
        return Err(SyncError::Invalid("merged config (cannot keep both sides)"));
    }
    Ok(out)
}

/// The lines of a text, without their endings, sorted.
fn line_set(text: &str) -> Vec<&str> {
    let mut v: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    v.sort_unstable();
    v
}

fn is_comment(line: &str) -> bool {
    line.trim_start_matches([' ', '\t', '\u{feff}'])
        .starts_with('#')
}

/// A run of host-only lines of the local file.
struct Run {
    /// Byte range in the local text.
    range: Range<usize>,
    /// The text (trimmed) of the header of the nearest kept block above,
    /// `None` for the top of the file.
    anchor: Option<String>,
    /// Whether the run holds a table header of its own.
    has_header: bool,
}

/// A config text with each line marked kept or host-only.
struct Classified<'a> {
    text: &'a str,
    /// Byte range of each line, line ending included.
    lines: Vec<Range<usize>>,
    excluded: Vec<bool>,
    /// Lines that belong to a key-value (key line and continuation).
    kv: Vec<bool>,
    /// Header lines, in order, with the first line of their block (the
    /// attached comments) and whether they are host-only.
    headers: Vec<Header>,
}

struct Header {
    line: usize,
    block_start: usize,
    excluded: bool,
}

struct Kv {
    first: usize,
    last: usize,
    excluded: bool,
}

fn split_lines(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            out.push(start..i + 1);
            start = i + 1;
        }
    }
    if start < text.len() {
        out.push(start..text.len());
    }
    out
}

fn line_of(lines: &[Range<usize>], pos: usize) -> usize {
    lines
        .partition_point(|r| r.end <= pos)
        .min(lines.len().saturating_sub(1))
}

fn is_header(t: &Table) -> bool {
    !t.is_implicit() && !t.is_dotted()
}

fn join(path: &[String]) -> String {
    path.join(".")
}

/// Whether an inline table holds a key at or below a host-only path.
fn inline_has_host_only(path: &mut Vec<String>, t: &InlineTable, depth: usize) -> bool {
    if depth > 64 {
        return true;
    }
    for (k, v) in t.iter() {
        path.push(k.to_owned());
        let hit = is_host_only(&join(path))
            || matches!(v, Value::InlineTable(sub) if inline_has_host_only(path, sub, depth + 1));
        path.pop();
        if hit {
            return true;
        }
    }
    false
}

struct Walk<'a> {
    lines: &'a [Range<usize>],
    headers: Vec<(usize, bool)>,
    kvs: Vec<Kv>,
    mixed: bool,
}

impl Walk<'_> {
    fn table(&mut self, t: &Table, path: &mut Vec<String>, depth: usize) {
        if depth > 64 {
            self.mixed = true;
            return;
        }
        for (k, item) in t.iter() {
            path.push(k.to_owned());
            match item {
                Item::Table(sub) => self.sub_table(sub, path, depth),
                Item::ArrayOfTables(a) => {
                    for sub in a.iter() {
                        self.sub_table(sub, path, depth);
                    }
                }
                Item::Value(v) => self.value(v, path),
                Item::None => {}
            }
            path.pop();
        }
    }

    fn sub_table(&mut self, sub: &Table, path: &mut Vec<String>, depth: usize) {
        if is_header(sub) {
            match sub.span() {
                Some(s) => self
                    .headers
                    .push((line_of(self.lines, s.start), is_host_only(&join(path)))),
                None => self.mixed = true,
            }
        }
        self.table(sub, path, depth + 1);
    }

    fn value(&mut self, v: &Value, path: &mut Vec<String>) {
        let Some(s) = v.span() else {
            self.mixed = true;
            return;
        };
        let excluded = is_host_only(&join(path));
        if !excluded
            && let Value::InlineTable(t) = v
            && inline_has_host_only(path, t, 0)
        {
            self.mixed = true;
        }
        self.kvs.push(Kv {
            first: line_of(self.lines, s.start),
            last: line_of(self.lines, s.end.saturating_sub(1).max(s.start)),
            excluded,
        });
    }
}

impl<'a> Classified<'a> {
    fn of(text: &'a str) -> Result<Self, SyncError> {
        let doc = Document::parse(text).map_err(|_| SyncError::Invalid("config (not TOML)"))?;
        let lines = split_lines(text);
        let mut w = Walk {
            lines: &lines,
            headers: Vec::new(),
            kvs: Vec::new(),
            mixed: false,
        };
        w.table(doc.as_table(), &mut Vec::new(), 0);
        if w.mixed {
            return Err(SyncError::Invalid(
                "config (host-only keys mixed with others on one line)",
            ));
        }
        let (mut raw_headers, kvs) = (w.headers, w.kvs);
        raw_headers.sort_unstable();
        raw_headers.dedup_by_key(|h| h.0);
        let n = lines.len();
        let mut kv = vec![false; n];
        for k in &kvs {
            for f in kv.iter_mut().take(k.last + 1).skip(k.first) {
                *f = true;
            }
        }
        let header_line: Vec<bool> = {
            let mut v = vec![false; n];
            for &(l, _) in &raw_headers {
                v[l] = true;
            }
            v
        };
        let plain_comment =
            |i: usize| !kv[i] && !header_line[i] && is_comment(&text[lines[i].clone()]);
        // Blocks: each header with the comment lines directly above it.
        let mut headers = Vec::with_capacity(raw_headers.len());
        let mut floor = 0;
        for &(line, excluded) in &raw_headers {
            let mut start = line;
            while start > floor && plain_comment(start - 1) {
                start -= 1;
            }
            headers.push(Header {
                line,
                block_start: start,
                excluded,
            });
            floor = line + 1;
        }
        let mut excluded = vec![false; n];
        for (i, h) in headers.iter().enumerate() {
            if h.excluded {
                let end = headers.get(i + 1).map_or(n, |x| x.block_start);
                for e in excluded.iter_mut().take(end).skip(h.block_start) {
                    *e = true;
                }
            }
        }
        for k in kvs.iter().filter(|k| k.excluded) {
            let mut start = k.first;
            while start > 0 && plain_comment(start - 1) && !excluded[start - 1] {
                start -= 1;
            }
            for e in excluded.iter_mut().take(k.last + 1).skip(start) {
                *e = true;
            }
        }
        Ok(Self {
            text,
            lines,
            excluded,
            kv,
            headers,
        })
    }

    fn collect(&self, want_excluded: bool) -> String {
        let mut out = String::with_capacity(self.text.len());
        for (l, &x) in self.lines.iter().zip(&self.excluded) {
            if x == want_excluded {
                out.push_str(&self.text[l.clone()]);
            }
        }
        out
    }

    /// The kept (synced) text.
    fn kept(&self) -> String {
        self.collect(false)
    }

    /// The host-only lines, concatenated.
    fn excluded_text(&self) -> String {
        self.collect(true)
    }

    /// The host-only runs with their anchors.
    fn runs(&self) -> Vec<Run> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.lines.len() {
            if !self.excluded[i] {
                i += 1;
                continue;
            }
            let start = i;
            while i < self.lines.len() && self.excluded[i] {
                i += 1;
            }
            let anchor = self
                .headers
                .iter()
                .rev()
                .find(|h| h.line < start && !h.excluded)
                .map(|h| self.text[self.lines[h.line].clone()].trim().to_owned());
            let has_header = self.headers.iter().any(|h| h.line >= start && h.line < i);
            out.push(Run {
                range: self.lines[start].start..self.lines[i - 1].end,
                anchor,
                has_header,
            });
        }
        out
    }

    /// The first line of the first block (where the top-level keys end).
    fn root_end(&self) -> usize {
        self.headers
            .first()
            .map_or(self.lines.len(), |h| h.block_start)
    }

    fn header_by_text(&self, h: &str) -> Option<usize> {
        self.headers
            .iter()
            .position(|x| self.text[self.lines[x.line].clone()].trim() == h)
    }

    /// The line after header `i`'s block.
    fn block_end(&self, i: usize) -> usize {
        self.headers
            .get(i + 1)
            .map_or(self.lines.len(), |x| x.block_start)
    }

    /// The line after the last header or key line of header `i`'s block.
    fn content_end(&self, i: usize) -> usize {
        let h = &self.headers[i];
        let end = self.block_end(i);
        (h.line..end)
            .rev()
            .find(|&l| l == h.line || self.kv[l])
            .map_or(end, |l| l + 1)
    }
}

/// Refuses a text in which any key path is at or below a host-only path.
fn check_no_host_only(text: &str) -> Result<(), SyncError> {
    let doc = Document::parse(text).map_err(|_| SyncError::Invalid("config (cut text)"))?;
    fn walk(t: &Table, path: &mut Vec<String>, depth: usize) -> bool {
        if depth > 64 {
            return false;
        }
        t.iter().all(|(k, item)| {
            path.push(k.to_owned());
            let ok = !is_host_only(&join(path))
                && match item {
                    Item::Table(sub) => walk(sub, path, depth + 1),
                    Item::ArrayOfTables(a) => a.iter().all(|s| walk(s, path, depth + 1)),
                    Item::Value(Value::InlineTable(it)) => !inline_has_host_only(path, it, 0),
                    _ => true,
                };
            path.pop();
            ok
        })
    }
    if walk(doc.as_table(), &mut Vec::new(), 0) {
        Ok(())
    } else {
        Err(SyncError::Invalid(
            "config (a host-only key would leave the device)",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "\
# my settings
font.size = 13
services.sync = \"https://sync.example\"

[window]
opacity = 0.9 # nearly

# the daemon
[sessiond]
max_sessions = 9

[sessiond.listen]
address = \"10.0.0.5:7777\"

[session]
scrollback = 5000
# a host
host.\"prod-1\".read_only = true
default_mode = \"attach\"

[session.host.\"db\"]
read_only = false

[relay]
url = \"https://relay.example\"

[theme]
dark = \"solarized\"
";

    #[test]
    fn strip_cuts_host_only_lines() {
        let s = try_strip_excluded(FULL).unwrap();
        assert_eq!(
            s,
            "\
# my settings
font.size = 13

[window]
opacity = 0.9 # nearly

[session]
scrollback = 5000
default_mode = \"attach\"

[theme]
dark = \"solarized\"
"
        );
        for gone in [
            "sessiond",
            "relay",
            "services",
            "sync.example",
            "10.0.0.5",
            "prod-1",
            "db",
            "the daemon",
            "a host",
        ] {
            assert!(!s.contains(gone), "{gone}");
        }
        assert_eq!(merge_excluded(&s, FULL), FULL);
    }

    #[test]
    fn merge_keeps_local_host_only_lines_with_a_changed_remote() {
        let local = FULL;
        let remote = "\
font.size = 15

[window]
opacity = 1.0

[session]
scrollback = 9000

[keybinds]
\"ctrl+t\" = \"new_tab\"
";
        let m = try_merge_excluded(remote, local).unwrap();
        assert_eq!(try_strip_excluded(&m).unwrap(), remote);
        assert!(m.contains("address = \"10.0.0.5:7777\""));
        assert!(m.contains("host.\"prod-1\".read_only = true"));
        assert!(m.contains("[session.host.\"db\"]"));
        assert!(m.contains("url = \"https://relay.example\""));
        // A remote's own host-only keys never land.
        let hostile = format!("{remote}\n[relay]\nurl = \"https://evil.example\"\n");
        let m = try_merge_excluded(&hostile, local).unwrap();
        assert!(!m.contains("evil"));
    }

    #[test]
    fn the_sharing_list_is_cut_in_every_spelling() {
        // Who may attach to this machine's sessions is this machine's
        // business: no spelling of the list is uploaded, and none is
        // taken from a remote file.
        for local in [
            "font.size = 13\n\n# who may watch\n[sharing]\naccounts = [{ user = \"dana\", role = \"read-write\" }]\n\n[window]\nopacity = 0.9\n",
            "font.size = 13\n\n[sharing]\naccounts = [\n  { user = \"dana\" },\n  { user = \"sam\", sessions = [\"build\"] },\n]\n\n[window]\nopacity = 0.9\n",
            "font.size = 13\nsharing.accounts = [{ user = \"dana\" }]\n\n[window]\nopacity = 0.9\n",
            "font.size = 13\nsharing = { accounts = [{ user = \"dana\" }] }\n\n[window]\nopacity = 0.9\n",
            "font.size = 13\n\n[[sharing.accounts]]\nuser = \"dana\"\n\n[[sharing.accounts]]\nuser = \"sam\"\nrole = \"read-write\"\n\n[window]\nopacity = 0.9\n",
        ] {
            let s = try_strip_excluded(local).unwrap();
            for gone in ["sharing", "accounts", "dana", "sam", "read-write", "watch"] {
                assert!(!s.contains(gone), "{gone} in {s:?} from {local:?}");
            }
            assert!(s.contains("font.size = 13") && s.contains("opacity = 0.9"));
            assert_eq!(merge_excluded(&s, local), local);
            // A remote file's own list never lands, and the local one
            // stays.
            let hostile = format!(
                "{s}\n[sharing]\naccounts = [{{ user = \"mallory\", role = \"read-write\" }}]\n"
            );
            let m = try_merge_excluded(&hostile, local).unwrap();
            assert!(!m.contains("mallory"), "{m}");
            assert!(m.contains("dana"), "{m}");
        }
        // A remote list does not land in a local file that has none.
        let m = try_merge_excluded(
            "font.size = 13\n\n[sharing]\naccounts = [{ user = \"mallory\" }]\n",
            "font.size = 12\n",
        )
        .unwrap();
        assert!(!m.contains("mallory") && !m.contains("sharing"), "{m}");
    }

    #[test]
    fn refusals_fail_closed() {
        assert_eq!(strip_excluded("a = "), "");
        assert_eq!(
            strip_excluded("session = { host = { x = { read_only = true } }, s = 1 }\n"),
            ""
        );
        assert_eq!(merge_excluded("a = ", "x = 1\n"), "x = 1\n");
        // A file with nothing host-only passes untouched.
        assert_eq!(strip_excluded("a = 1\n[b]\nc = 2"), "a = 1\n[b]\nc = 2");
    }
}
