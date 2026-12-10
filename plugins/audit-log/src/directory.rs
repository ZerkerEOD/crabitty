//! The SSH Manager's published host list (`shared/search-hosts` in its data
//! folder): which hosts, groups and tags exist and which hosts are marked
//! for the history search. The window's instance reads it through the host
//! call `shares.read`; a caller without a plugin host reads the file
//! itself ([`path`], [`read_file`]).
//!
//! The file is another plugin's: it is hostile input. At most
//! [`MAX_BYTES`] and [`MAX_LINES`] are read, every alias passes both alias
//! rules ([`alias_ok`]), every text is cleaned of control and bidirectional
//! characters and cut to its bound, the first of two equal aliases wins,
//! and nothing in it is ever used as a path, a pattern or a command.
//!
//! The format: a first line `<word>-search-hosts 1` (the word is the
//! product's folder name, as the SSH Manager writes it), then one line per host of seven fields
//! separated by tabs: alias, group, env, tags (separated by commas), marked
//! (`0` or `1`, already resolved from the host's own mark and its group's),
//! names (separated by commas: the alias and the `HostName`), config file.
//! Inside a value a backslash escapes: `\\` a backslash, `\t` a tab, `\n`
//! a line feed, `\r` a carriage return, `\,` a comma inside a list item.
//! A line with any other escape, a backslash at its end, a bad alias or
//! fewer than six fields is dropped, not the file; fields after the
//! seventh are ignored.

use std::path::{Path, PathBuf};

use crate::query;
use crate::remote;

/// The plugin that publishes the list.
pub const SSH_MANAGER: &str = "io.zerkersec.ssh-manager";
/// The share's name.
pub const SHARE: &str = "search-hosts";
/// Most bytes read.
pub const MAX_BYTES: usize = 256 * 1024;
/// Most lines read (the header included).
pub const MAX_LINES: usize = 10_000;
/// Most marked hosts used; later marks are ignored.
pub const MAX_MARKED: usize = 512;
/// Longest group name (bytes).
pub const MAX_GROUP: usize = 64;
/// Longest tag (bytes).
pub const MAX_TAG: usize = 32;
/// Longest name (bytes).
pub const MAX_NAME: usize = 255;
/// Longest env (bytes).
pub const MAX_ENV: usize = 64;
/// Longest config file text (bytes).
pub const MAX_CONFIG: usize = 1024;
/// Most tags a host.
pub const MAX_TAGS: usize = 16;
/// Most names a host.
pub const MAX_NAMES: usize = 8;
/// The version this reader knows.
pub const VERSION: &str = "1";

/// The note of a list that could not be read.
pub const NOTE_UNREADABLE: &str = "The SSH Manager's host list could not be read.";
/// The note when the SSH Manager is switched off or not installed.
pub const NOTE_MANAGER_OFF: &str = "Turn on the SSH Manager to search marked computers.";

/// The first line's word before the version.
pub fn header_word() -> String {
    format!("{}-search-hosts", crabitty_brand::DIR_NAME)
}

/// One host of the list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirHost {
    /// The ssh alias (passes [`alias_ok`]).
    pub alias: String,
    /// Its SSH Manager group (cleaned, at most [`MAX_GROUP`] bytes).
    pub group: Option<String>,
    /// Its environment label (cleaned, at most [`MAX_ENV`] bytes).
    pub env: Option<String>,
    /// Its tags (cleaned, at most [`MAX_TAGS`] of [`MAX_TAG`] bytes).
    pub tags: Vec<String>,
    /// Marked for the history search (its own mark or its group's).
    pub marked: bool,
    /// Names it is known by (the alias and its `HostName`; cleaned, at most
    /// [`MAX_NAMES`] of [`MAX_NAME`] bytes, none with `%`).
    pub names: Vec<String>,
    /// The ssh configuration file the SSH Manager reads it from (cleaned,
    /// at most [`MAX_CONFIG`] bytes). Never used by this crate; a caller
    /// that hands it to ssh must check it names a regular file of the
    /// person's own first.
    pub config_file: Option<String>,
}

/// The list as read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Directory {
    /// The hosts, in the file's order.
    pub hosts: Vec<DirHost>,
    /// A sentence when the list could not be read (or the SSH Manager is
    /// off).
    pub note: Option<String>,
}

/// The alias rule ([`remote::alias_ok`]: the one the session transport
/// and the config apply).
pub fn alias_ok(a: &str) -> bool {
    remote::alias_ok(a)
}

/// One field's text with its escapes undone; for a list field, its items
/// (split at commas that are not escaped). `None` for an escape the format
/// does not have (the line is dropped).
fn unescape(field: &str, list: bool) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut it = field.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next()? {
                't' => cur.push('\t'),
                'n' => cur.push('\n'),
                'r' => cur.push('\r'),
                '\\' => cur.push('\\'),
                ',' => cur.push(','),
                _ => return None,
            },
            ',' if list => out.push(std::mem::take(&mut cur)),
            o => cur.push(o),
        }
    }
    out.push(cur);
    Some(out)
}

fn text(field: &str, max: usize) -> Option<Option<String>> {
    let t = query::clean(&unescape(field, false)?.concat(), max);
    let t = t.trim();
    Some((!t.is_empty()).then(|| t.to_owned()))
}

fn list(field: &str, max: usize, most: usize) -> Option<Vec<String>> {
    let mut v: Vec<String> = Vec::new();
    for item in unescape(field, true)? {
        let t = query::clean(&item, max);
        let t = t.trim();
        if t.is_empty() || v.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            continue;
        }
        if v.len() == most {
            break;
        }
        v.push(t.to_owned());
    }
    Some(v)
}

/// One line of the list; `None` drops it.
fn host_line(line: &str) -> Option<DirHost> {
    let f: Vec<&str> = line.split('\t').collect();
    if f.len() < 6 {
        return None;
    }
    let alias = unescape(f[0], false)?.concat();
    if !alias_ok(&alias) {
        return None;
    }
    let mut names: Vec<String> = list(f[5], MAX_NAME, 64)?
        .into_iter()
        .filter(|n| !n.contains('%'))
        .collect();
    names.truncate(MAX_NAMES);
    let config_file = match f.get(6) {
        Some(c) => text(c, MAX_CONFIG)?,
        None => None,
    };
    Some(DirHost {
        group: text(f[1], MAX_GROUP)?,
        env: text(f[2], MAX_ENV)?,
        tags: list(f[3], MAX_TAG, MAX_TAGS)?,
        marked: f[4].trim() == "1",
        names,
        config_file,
        alias,
    })
}

impl Directory {
    /// Reads the published list (bounded, cleaned; never fails: a list it
    /// cannot read is empty with [`NOTE_UNREADABLE`]).
    pub fn parse(bytes: &[u8]) -> Self {
        let cut = &bytes[..bytes.len().min(MAX_BYTES)];
        // A line cut by the byte bound is not read.
        let cut = if bytes.len() > MAX_BYTES {
            match cut.iter().rposition(|&b| b == b'\n') {
                Some(i) => &cut[..i],
                None => &[][..],
            }
        } else {
            cut
        };
        let text = String::from_utf8_lossy(cut);
        let mut lines = text.split('\n').take(MAX_LINES);
        let unreadable = || Self {
            hosts: Vec::new(),
            note: Some(NOTE_UNREADABLE.to_owned()),
        };
        let Some(first) = lines.next() else {
            return unreadable();
        };
        let mut head = first.trim_end_matches('\r').split(' ');
        if head.next() != Some(header_word().as_str())
            || head.next() != Some(VERSION)
            || head.next().is_some()
        {
            return unreadable();
        }
        let mut hosts: Vec<DirHost> = Vec::new();
        let mut marked = 0usize;
        for line in lines {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let Some(mut h) = host_line(line) else {
                continue;
            };
            if hosts.iter().any(|o| o.alias.eq_ignore_ascii_case(&h.alias)) {
                continue;
            }
            if h.marked {
                if marked < MAX_MARKED {
                    marked += 1;
                } else {
                    h.marked = false;
                }
            }
            hosts.push(h);
        }
        Self { hosts, note: None }
    }

    /// An empty list with a note.
    pub fn with_note(note: &str) -> Self {
        Self {
            hosts: Vec::new(),
            note: Some(note.to_owned()),
        }
    }

    /// The host with this alias (without regard to case).
    pub fn get(&self, alias: &str) -> Option<&DirHost> {
        self.hosts
            .iter()
            .find(|h| h.alias.eq_ignore_ascii_case(alias))
    }

    /// The marked hosts, in the file's order.
    pub fn marked(&self) -> impl Iterator<Item = &DirHost> {
        self.hosts.iter().filter(|h| h.marked)
    }
}

/// Where the published list is, under a data root (the folder that holds
/// `plugins/`), for a caller without a plugin host.
pub fn path(data_root: &Path) -> PathBuf {
    data_root
        .join("plugins")
        .join(SSH_MANAGER)
        .join("data")
        .join("shared")
        .join(SHARE)
}

/// Reads the list at `p` (see [`path`]): never through a link, only a
/// regular file, at most [`MAX_BYTES`] and one byte more (so a longer file
/// is cut as [`Directory::parse`] cuts it). A missing file is an empty list
/// without a note (the SSH Manager has not written it yet); any other
/// failure is [`NOTE_UNREADABLE`].
pub fn read_file(p: &Path) -> Directory {
    use std::io::Read;
    match std::fs::symlink_metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Directory::default(),
        Err(_) => return Directory::with_note(NOTE_UNREADABLE),
        Ok(m) if !m.file_type().is_file() => return Directory::with_note(NOTE_UNREADABLE),
        Ok(_) => {}
    }
    let Ok(f) = std::fs::File::open(p) else {
        return Directory::with_note(NOTE_UNREADABLE);
    };
    if !f.metadata().is_ok_and(|m| m.is_file()) {
        return Directory::with_note(NOTE_UNREADABLE);
    }
    let mut buf = Vec::new();
    if f.take(MAX_BYTES as u64 + 1).read_to_end(&mut buf).is_err() {
        return Directory::with_note(NOTE_UNREADABLE);
    }
    Directory::parse(&buf)
}
