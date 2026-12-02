//! The lossless editor the settings screen writes through (spec 5.4: "writes
//! to the same TOML file with a lossless editor so comments survive";
//! `docs/specs/daily-driver.md` section 12.4).
//!
//! Rules (implemented by work package WP-S on `toml_edit`'s spans; the
//! editor splices the original text and never re-serialises the document):
//! - Only the user file (and, since Phase 6, `local.toml` beside it, the
//!   `Local` layer; [`move_key`]) is ever written, never the system file or
//!   a `--config` file named on the command line unless it is the user
//!   layer.
//! - [`apply_edits`] is pure: original text in, new text out. Comments,
//!   blank lines, key order, quoting style, inline tables, dotted keys,
//!   line endings (LF or CRLF) and a UTF-8 byte order mark are kept byte
//!   for byte outside the edited value.
//! - A changed value keeps the comment on its line and its quoting style
//!   (a literal string stays literal when it can; an integer written for a
//!   float key stays an integer when the new value is whole). A list edit
//!   changes only the elements that differ; lists written one element per
//!   line stay that way, with their comments.
//! - A new key goes after the last key of its table (with that key's
//!   indentation). A key of a table written with dotted keys
//!   (`font.size = 12`) is added the same way; inside an inline table it is
//!   appended to the braces. A missing table is created at the end of the
//!   file; a missing top-level key goes before the first table.
//! - [`EditValue::Unset`] removes the key and its own line comment; comment
//!   lines above it stay. A table emptied this way is removed too, header
//!   and the blank lines before it, unless it holds or is preceded by a
//!   comment (the user may have annotated it) or is a profile (an empty
//!   `[profile.NAME]` still defines the profile). Unsetting a whole table
//!   removes its header and key lines; comment lines inside it stay.
//! - The result is parsed and validated with [`crate::parse_str`] before it
//!   is returned; an edit that would make the file invalid is refused with
//!   the loader's message, which names the key.
//! - [`write_user_file`] replaces the file atomically (an exclusively
//!   created sibling temporary file, written, flushed with `fsync`, checked
//!   with the real loader, then renamed over the original; the rename
//!   replaces an existing file on Windows as on Unix), keeps the original's
//!   Unix permissions, creates the file and its directory when missing,
//!   refuses a symbolic link or anything but a regular file at the path,
//!   and refuses when the file changed since `expected` (the caller
//!   re-reads and re-applies). The watcher then reloads the file like any
//!   other save.
//!
//! Sizes are bounded: the file by the loader's 1 MiB cap, a key path to 8
//! segments of at most 256 bytes, a value to 16 levels and 10 000 nodes.

use std::io::{Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

pub use toml::{Table, Value};

use toml_edit::{Array as EArray, Document, InlineTable, Item, Table as ETable, Value as EValue};

use crate::load::MAX_FILE_BYTES;
use crate::{Config, Layer};

/// A dotted key path: a [`SETTINGS`](crate::SETTINGS) path, a section
/// (`font`), `theme.dark` / `theme.light`, `keybinds.CHORD`,
/// `shell.env.VAR`, `profile.NAME`, `profile.NAME.KEY` or
/// `profile.NAME.env.VAR`, `plugin.ID` or `plugin.ID.KEY` (a plugin id has
/// dots: build those with [`Edit::set_in`]). Segments are unquoted; the
/// editor quotes them in the file as needed.
#[derive(Clone, Debug, PartialEq)]
pub struct Edit {
    /// The key.
    pub path: Vec<String>,
    /// What to do.
    pub value: EditValue,
}

/// The new value.
#[derive(Clone, Debug, PartialEq)]
pub enum EditValue {
    /// Set to this TOML value. A table value replaces the table's keys
    /// (keys not in it are removed); `theme` tables are written inline.
    Set(toml::Value),
    /// Remove the key (the layer below applies again).
    Unset,
}

impl Edit {
    /// Sets the key at a dotted `path` (split at every `.`; use
    /// [`Edit::set_in`] for a key chord or variable name with a dot).
    pub fn set(path: &str, value: impl Into<Value>) -> Self {
        Self {
            path: path.split('.').map(str::to_owned).collect(),
            value: EditValue::Set(value.into()),
        }
    }

    /// Removes the key at a dotted `path`.
    pub fn unset(path: &str) -> Self {
        Self {
            path: path.split('.').map(str::to_owned).collect(),
            value: EditValue::Unset,
        }
    }

    /// Sets the key at `path`, given segment by segment.
    pub fn set_in(path: &[&str], value: impl Into<Value>) -> Self {
        Self {
            path: path.iter().map(|s| (*s).to_owned()).collect(),
            value: EditValue::Set(value.into()),
        }
    }

    /// Removes the key at `path`, given segment by segment.
    pub fn unset_in(path: &[&str]) -> Self {
        Self {
            path: path.iter().map(|s| (*s).to_owned()).collect(),
            value: EditValue::Unset,
        }
    }
}

/// What the file looked like when the settings screen read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    /// Length in bytes.
    pub len: u64,
    /// 64-bit FNV-1a of the bytes.
    pub hash: u64,
}

impl FileStamp {
    /// The stamp of these bytes.
    pub fn of(bytes: &[u8]) -> Self {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self {
            len: bytes.len() as u64,
            hash,
        }
    }
}

/// Why an edit was not applied.
#[derive(Debug)]
pub enum EditError {
    /// The original text is not valid TOML (the user must fix it by hand).
    Unparsable(String),
    /// The path is not a known key.
    UnknownKey(String),
    /// The edited file would not validate; the diagnostics' first message.
    Invalid(String),
    /// The file changed since it was read.
    Changed,
    /// Reading or writing failed.
    Io(std::io::Error),
    /// Skeleton: not implemented yet. No longer returned.
    NotImplemented,
    /// The path is a symbolic link, a directory or another non-regular
    /// file; the editor never writes through or over one.
    NotRegularFile(PathBuf),
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unparsable(m) => write!(f, "the config file cannot be parsed: {m}"),
            Self::UnknownKey(k) => write!(f, "unknown key `{k}`"),
            Self::Invalid(m) => write!(f, "the change would make the config invalid: {m}"),
            Self::Changed => f.write_str("the config file changed on disk; try again"),
            Self::Io(e) => write!(f, "{e}"),
            Self::NotImplemented => f.write_str("editing the config file is not implemented yet"),
            Self::NotRegularFile(p) => write!(
                f,
                "{} is a symbolic link or not a regular file; edit it by hand",
                p.display()
            ),
        }
    }
}

impl std::error::Error for EditError {}

impl From<std::io::Error> for EditError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Most segments in a key path.
const MAX_SEGMENTS: usize = 8;
/// Longest key path segment, in bytes.
const MAX_SEGMENT_BYTES: usize = 256;
/// Deepest value nesting accepted.
const MAX_VALUE_DEPTH: usize = 16;
/// Most nodes (scalars, arrays, tables) in one value.
const MAX_VALUE_NODES: usize = 10_000;
/// Most edits in one call.
const MAX_EDITS: usize = 1024;

/// The fields of `[profile.NAME]` (checked against the JSON Schema by a
/// test).
pub(crate) const PROFILE_FIELDS: &[&str] = &[
    "title",
    "hidden",
    "program",
    "args",
    "login",
    "working_directory",
    "env",
    "term",
    "theme",
    "font_family",
    "font_size",
    "opacity",
    "cursor_shape",
    "scrollback_lines",
    "shell_integration",
    "persistent",
    "monitor",
];

const BOM: &str = "\u{feff}";

/// Applies `edits` to `original`, keeping everything else byte for byte.
///
/// An empty edit list returns `original` unchanged without looking at it.
/// Otherwise the original must be valid TOML ([`EditError::Unparsable`]),
/// every path must be a known key ([`EditError::UnknownKey`]) and the
/// result must load ([`EditError::Invalid`]).
pub fn apply_edits(original: &str, edits: &[Edit]) -> Result<String, EditError> {
    if edits.is_empty() {
        return Ok(original.to_owned());
    }
    let out = apply_unvalidated(original, edits)?;
    validate_text(&out)?;
    Ok(out)
}

/// A dry run: the text [`apply_edits`] would produce and the lines that
/// change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    /// The edited text.
    pub text: String,
    /// The changed line ranges, in file order.
    pub hunks: Vec<Hunk>,
}

/// One run of changed lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// 1-based line of the first removed line in the original; when
    /// nothing is removed, the line after which the new lines go (0: the
    /// top).
    pub old_line: usize,
    /// The removed lines, without line endings.
    pub removed: Vec<String>,
    /// 1-based line of the first added line in the result; when nothing is
    /// added, the line after which the removed lines were.
    pub new_line: usize,
    /// The added lines, without line endings.
    pub added: Vec<String>,
}

impl Preview {
    /// No line changes.
    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty()
    }

    /// The hunks in unified diff notation (no context lines).
    pub fn unified(&self) -> String {
        let range = |start: usize, n: usize| {
            if n == 1 {
                format!("{start}")
            } else {
                format!("{start},{n}")
            }
        };
        let mut out = String::new();
        for h in &self.hunks {
            out.push_str(&format!(
                "@@ -{} +{} @@\n",
                range(h.old_line, h.removed.len()),
                range(h.new_line, h.added.len())
            ));
            for l in &h.removed {
                out.push('-');
                out.push_str(l);
                out.push('\n');
            }
            for l in &h.added {
                out.push('+');
                out.push_str(l);
                out.push('\n');
            }
        }
        out
    }
}

/// What [`apply_edits`] would do to `original`, without writing anything.
pub fn preview(original: &str, edits: &[Edit]) -> Result<Preview, EditError> {
    let text = apply_edits(original, edits)?;
    let hunks = diff_lines(original, &text);
    Ok(Preview { text, hunks })
}

/// A config file as read for editing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigFile {
    /// The text (empty when the file does not exist), byte order mark
    /// included.
    pub text: String,
    /// The stamp to pass to [`write_user_file`]; `None` when the file does
    /// not exist.
    pub stamp: Option<FileStamp>,
}

/// Reads a config file for editing, with the loader's 1 MiB cap. A missing
/// file reads as empty with no stamp.
pub fn read_config_file(path: &Path) -> Result<ConfigFile, EditError> {
    match read_bytes(path)? {
        None => Ok(ConfigFile {
            text: String::new(),
            stamp: None,
        }),
        Some(bytes) => {
            let stamp = FileStamp::of(&bytes);
            let text = String::from_utf8(bytes)
                .map_err(|_| EditError::Unparsable("the file is not valid UTF-8".into()))?;
            Ok(ConfigFile {
                text,
                stamp: Some(stamp),
            })
        }
    }
}

/// Reads `path`, applies `edits`, validates and replaces the file
/// atomically. `expected` is the stamp from when the screen read the file
/// (`None`: the file did not exist). Returns the new file's stamp. When the
/// edits change nothing, nothing is written (and a missing file is not
/// created).
pub fn write_user_file(
    path: &Path,
    expected: Option<FileStamp>,
    edits: &[Edit],
) -> Result<FileStamp, EditError> {
    let existed = check_target(path)?;
    let current = if existed { read_bytes(path)? } else { None };
    let stamp = current.as_deref().map(FileStamp::of);
    if stamp != expected {
        return Err(EditError::Changed);
    }
    let original = match current {
        Some(bytes) => String::from_utf8(bytes)
            .map_err(|_| EditError::Unparsable("the file is not valid UTF-8".into()))?,
        None => String::new(),
    };
    let new = apply_edits(&original, edits)?;
    if new == original {
        return Ok(stamp.unwrap_or_else(|| FileStamp::of(b"")));
    }
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let Some(name) = path.file_name() else {
        return Err(EditError::NotRegularFile(path.to_path_buf()));
    };
    create_dir(&dir)?;
    let mode = if existed {
        Some(std::fs::symlink_metadata(path)?.permissions())
    } else {
        None
    };
    let tmp = TempFile::create(&dir, &name.to_string_lossy(), mode.is_none())?;
    let written = (|| -> Result<(), EditError> {
        let mut file = tmp.file()?;
        file.write_all(new.as_bytes())?;
        if let Some(perms) = mode {
            keep_permissions(&file, perms)?;
        }
        file.sync_all()?;
        drop(file);
        // The real loader reads the bytes that will be renamed into place
        // (alone: a `local.toml` beside it is a layer of its own).
        if let Err(r) = crate::load::load_file_alone(&tmp.path) {
            return Err(EditError::Invalid(first_error(&r)));
        }
        // Last look before replacing: another writer may have saved since.
        let now_exists = check_target(path)?;
        let now = if now_exists { read_bytes(path)? } else { None };
        if now.as_deref().map(FileStamp::of) != expected {
            return Err(EditError::Changed);
        }
        std::fs::rename(&tmp.path, path)?;
        Ok(())
    })();
    match written {
        Ok(()) => {
            tmp.disarm();
            sync_dir(&dir);
            Ok(FileStamp::of(new.as_bytes()))
        }
        Err(e) => Err(e),
    }
}

/// Moves the key at `path` (given segment by segment, as for
/// [`Edit::set_in`]) from the config file `from` to the config file `to`,
/// with the lossless editor: the settings screen's "this device only"
/// toggle, which moves a key between the user file and `local.toml`
/// ([`Sources::local_file`](crate::Sources::local_file); supporter-services
/// spec 19). `from_expected` and `to_expected` are the stamps from when
/// the screen read each file, as for [`write_user_file`].
///
/// The value is written to `to` first and then removed from `from`, each
/// file replaced atomically; when the second write fails, the value is in
/// both files (`local.toml` wins over the user file, so the value in force
/// does not change) and the error is returned. Returns the new stamps of
/// `from` and `to`, or `None` when `from` does not set the key (nothing
/// is written).
pub fn move_key(
    from: &Path,
    from_expected: Option<FileStamp>,
    to: &Path,
    to_expected: Option<FileStamp>,
    path: &[&str],
) -> Result<Option<(FileStamp, FileStamp)>, EditError> {
    let source = read_config_file(from)?;
    if source.stamp != from_expected {
        return Err(EditError::Changed);
    }
    let segments: Vec<String> = path.iter().map(|s| (*s).to_owned()).collect();
    check_path(&segments)?;
    let table = parse_table(&source.text)
        .ok_or_else(|| EditError::Unparsable("the file is not valid TOML".into()))?;
    let mut value = None;
    let mut level = Some(&table);
    for (i, seg) in path.iter().enumerate() {
        let Some(v) = level.and_then(|t| t.get(*seg)) else {
            break;
        };
        if i + 1 == path.len() {
            value = Some(v.clone());
        } else {
            level = v.as_table();
        }
    }
    let Some(value) = value else {
        return Ok(None);
    };
    let to_stamp = write_user_file(to, to_expected, &[Edit::set_in(path, value)])?;
    let from_stamp = write_user_file(from, from_expected, &[Edit::unset_in(path)])?;
    Ok(Some((from_stamp, to_stamp)))
}

/// The value at a dotted `path` of a resolved configuration, as TOML
/// (`None` for an optional key that is unset or an unknown path).
pub fn value_at(config: &Config, path: &str) -> Option<Value> {
    lookup(&config_table(config)?, path).cloned()
}

/// A resolved configuration as a TOML table (unset optional keys are
/// absent), for looking up many values with [`lookup`].
pub fn config_table(config: &Config) -> Option<Table> {
    match Value::try_from(config).ok()? {
        Value::Table(t) => Some(t),
        _ => None,
    }
}

/// The value at a dotted `path` of a parsed layer.
pub fn lookup<'a>(table: &'a Table, path: &str) -> Option<&'a Value> {
    let mut segs = path.split('.');
    let mut v = table.get(segs.next()?)?;
    for seg in segs {
        v = v.as_table()?.get(seg)?;
    }
    Some(v)
}

/// Parses a layer's text (a file, byte order mark allowed, or a `-o`
/// override) without validating it, for showing where values come from.
/// `None` when it is not TOML or is over 1 MiB.
pub fn parse_table(text: &str) -> Option<Table> {
    if text.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let text = text.strip_prefix(BOM).unwrap_or(text);
    toml::from_str::<Table>(text).ok()
}

// ------------------------------------------------------------ validation

fn validate_text(text: &str) -> Result<(), EditError> {
    crate::parse_str(text, Layer::User)
        .map(|_| ())
        .map_err(|r| EditError::Invalid(first_error(&r)))
}

fn first_error(r: &crate::Rejected) -> String {
    r.diagnostics
        .iter()
        .find(|d| d.severity == crate::Severity::Error)
        .or(r.diagnostics.first())
        .map_or_else(
            || "rejected".to_owned(),
            |d| {
                if d.line > 0 {
                    format!("{}:{}: {}", d.line, d.column, d.message.trim())
                } else {
                    d.message.trim().to_owned()
                }
            },
        )
}

fn display_path(path: &[String]) -> String {
    path.join(".")
}

/// Whether `path` names a key the editor may write.
fn check_path(path: &[String]) -> Result<(), EditError> {
    let unknown = || EditError::UnknownKey(display_path(path));
    if path.is_empty()
        || path.len() > MAX_SEGMENTS
        || path
            .iter()
            .any(|s| s.is_empty() || s.len() > MAX_SEGMENT_BYTES)
    {
        return Err(unknown());
    }
    let plain = path.iter().all(|s| !s.contains('.'));
    let dotted = display_path(path);
    if plain && (crate::scope_of(&dotted).is_some() || crate::keys::is_section(&dotted)) {
        return Ok(());
    }
    let p: Vec<&str> = path.iter().map(String::as_str).collect();
    let ok = match p.as_slice() {
        ["keybinds", _] => true,
        ["shell", "env", _] => true,
        ["theme", "dark" | "light"] => true,
        ["profile", _] => true,
        ["profile", _, field] => PROFILE_FIELDS.contains(field),
        ["profile", _, "env", _] => true,
        ["profile", _, "theme", "dark" | "light"] => true,
        ["profile", _, "monitor", "activity" | "silence"] => true,
        // Phase 5 (remote-sessions spec 21).
        ["session", "host", alias] => crate::remote::ssh_alias_error(alias).is_none(),
        ["session", "host", alias, "remote_command" | "read_only"] => {
            crate::remote::ssh_alias_error(alias).is_none()
        }
        ["client", "prefix_keys", _] => true,
        // `[plugin."<id>"]` and its keys (plugins spec 9.3).
        ["plugin", id] => crate::plugin::is_plugin_id(id),
        ["plugin", id, key] => {
            crate::plugin::is_plugin_id(id) && crate::plugin::is_setting_key(key)
        }
        _ => false,
    };
    if ok { Ok(()) } else { Err(unknown()) }
}

fn check_value(path: &[String], v: &Value) -> Result<(), EditError> {
    fn walk(v: &Value, depth: usize, nodes: &mut usize) -> bool {
        *nodes += 1;
        if depth > MAX_VALUE_DEPTH || *nodes > MAX_VALUE_NODES {
            return false;
        }
        match v {
            Value::Array(a) => a.iter().all(|x| walk(x, depth + 1, nodes)),
            Value::Table(t) => t
                .iter()
                .all(|(k, x)| k.len() <= MAX_SEGMENT_BYTES && walk(x, depth + 1, nodes)),
            _ => true,
        }
    }
    if walk(v, 0, &mut 0) {
        Ok(())
    } else {
        Err(EditError::Invalid(format!(
            "`{}`: the value is too large or nested too deeply",
            display_path(path)
        )))
    }
}

fn too_large() -> EditError {
    EditError::Invalid(format!(
        "the file would be larger than {} MiB",
        MAX_FILE_BYTES / (1024 * 1024)
    ))
}

fn apply_unvalidated(original: &str, edits: &[Edit]) -> Result<String, EditError> {
    if original.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large());
    }
    if edits.len() > MAX_EDITS {
        return Err(EditError::Invalid(format!(
            "at most {MAX_EDITS} edits at once"
        )));
    }
    let (bom, body) = match original.strip_prefix(BOM) {
        Some(rest) => (BOM, rest),
        None => ("", original),
    };
    if let Err(e) = Document::parse(body) {
        let (line, col) = e
            .span()
            .map_or((0, 0), |s| crate::load::line_col(body, s.start));
        let msg = e.message().trim_end().to_owned();
        return Err(EditError::Unparsable(if line > 0 {
            format!("{line}:{col}: {msg}")
        } else {
            msg
        }));
    }
    let nl = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let mut ed = Editor { nl, budget: 20_000 };
    let mut text = body.to_owned();
    for e in edits {
        check_path(&e.path)?;
        text = match &e.value {
            EditValue::Set(v) => {
                check_value(&e.path, v)?;
                ed.set(&text, &e.path, v)?
            }
            EditValue::Unset => ed.unset(&text, &e.path, true)?,
        };
        if text.len() as u64 > MAX_FILE_BYTES {
            return Err(too_large());
        }
    }
    Ok(format!("{bom}{text}"))
}

// ------------------------------------------------------------ text helpers

/// Start of the line holding `pos`.
fn line_start(text: &str, pos: usize) -> usize {
    text[..pos.min(text.len())].rfind('\n').map_or(0, |i| i + 1)
}

/// Just past the line ending of the line holding `pos` (or the end).
fn line_end(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    text[pos..].find('\n').map_or(text.len(), |i| pos + i + 1)
}

fn is_blank(line: &str) -> bool {
    line.trim_matches([' ', '\t', '\r', '\n']).is_empty()
}

/// The lines `r` covers, as one range of whole lines (line ending
/// included).
fn whole_lines(text: &str, r: &Range<usize>) -> Range<usize> {
    let last = if r.end > r.start { r.end - 1 } else { r.start };
    line_start(text, r.start)..line_end(text, last)
}

/// The leading white space of the line holding `pos`.
fn indent_at(text: &str, pos: usize) -> String {
    let start = line_start(text, pos);
    text[start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn ends_with_blank_line(text: &str) -> bool {
    let Some(body) = text.strip_suffix('\n') else {
        return false;
    };
    let body = body.strip_suffix('\r').unwrap_or(body);
    let last = &body[line_start(body, body.len())..];
    body.is_empty() || is_blank(last)
}

/// Applies non-overlapping splices (any order).
fn splice(text: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    // Back to front; at the same start, the longer range (a deletion)
    // before an insertion.
    edits.sort_by(|a, b| {
        b.0.start
            .cmp(&a.0.start)
            .then_with(|| b.0.end.cmp(&a.0.end))
    });
    let mut out = text.to_owned();
    let mut limit = usize::MAX;
    for (r, s) in edits {
        if r.end > limit || r.start > r.end || r.end > out.len() {
            continue;
        }
        out.replace_range(r.clone(), &s);
        limit = r.start;
    }
    out
}

fn has_comment(s: &str) -> bool {
    // Strings were excluded by the callers' ranges or cannot contain a
    // `#` where this is used (white space, comments, headers of bare keys).
    s.contains('#')
}

// ------------------------------------------------------------ rendering

fn bare_key(k: &str) -> bool {
    !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn render_key(k: &str) -> String {
    if bare_key(k) {
        k.to_owned()
    } else {
        basic_string(k)
    }
}

fn render_keys(path: &[String]) -> String {
    path.iter()
        .map(|k| render_key(k))
        .collect::<Vec<_>>()
        .join(".")
}

fn basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn can_be_literal(s: &str) -> bool {
    !s.chars()
        .any(|c| c == '\'' || c == '\u{7f}' || ((c as u32) < 0x20 && c != '\t'))
}

fn render_float(f: f64) -> String {
    if f.is_nan() {
        "nan".into()
    } else if f.is_infinite() {
        if f > 0.0 { "inf".into() } else { "-inf".into() }
    } else {
        // Debug always has a `.` or an exponent: a TOML float.
        format!("{f:?}")
    }
}

/// How existing values of a place are written.
#[derive(Clone, Copy, Default)]
struct Style {
    /// Strings as literal strings (`'…'`) where possible.
    literal: bool,
    /// Whole floats as integers.
    integer: bool,
}

fn render(v: &Value, style: Style) -> String {
    match v {
        Value::String(s) => {
            if style.literal && can_be_literal(s) {
                format!("'{s}'")
            } else {
                basic_string(s)
            }
        }
        Value::Integer(i) => i.to_string(),
        Value::Float(f) => {
            if style.integer && f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 {
                format!("{}", *f as i64)
            } else {
                render_float(*f)
            }
        }
        Value::Boolean(b) => b.to_string(),
        Value::Datetime(d) => d.to_string(),
        Value::Array(a) => {
            let inner = Style {
                integer: false,
                ..style
            };
            let items: Vec<String> = a.iter().map(|x| render(x, inner)).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Table(t) => {
            if t.is_empty() {
                "{}".into()
            } else {
                let items: Vec<String> = t
                    .iter()
                    .map(|(k, x)| format!("{} = {}", render_key(k), render(x, Style::default())))
                    .collect();
                format!("{{ {} }}", items.join(", "))
            }
        }
    }
}

/// Whether an existing value equals a new one.
fn same(old: &EValue, new: &Value) -> bool {
    match (old, new) {
        (EValue::String(a), Value::String(b)) => a.value() == b,
        (EValue::Integer(a), Value::Integer(b)) => a.value() == b,
        (EValue::Float(a), Value::Float(b)) => a.value() == b,
        (EValue::Integer(a), Value::Float(b)) => (*a.value() as f64) == *b,
        (EValue::Boolean(a), Value::Boolean(b)) => a.value() == b,
        (EValue::Datetime(a), Value::Datetime(b)) => a.value().to_string() == b.to_string(),
        (EValue::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same(x, y))
        }
        (EValue::InlineTable(a), Value::Table(b)) => {
            a.len() == b.len() && b.iter().all(|(k, y)| a.get(k).is_some_and(|x| same(x, y)))
        }
        _ => false,
    }
}

fn is_literal_repr(v: &EValue, text: &str) -> bool {
    v.span()
        .and_then(|s| text.get(s))
        .is_some_and(|s| s.starts_with('\'') && !s.starts_with("'''"))
}

// ------------------------------------------------------------ locating

/// Where a missing key would go.
enum Container {
    /// The document root.
    Root {
        /// End of the last top-level key/value.
        last_end: Option<usize>,
        /// Start of the first table header.
        first_header: Option<usize>,
    },
    /// A `[header]` table: new lines go at `at`.
    Header { at: usize, indent: String },
    /// A table written with dotted keys under its nearest header (or the
    /// root): new lines repeat `prefix`.
    Dotted {
        prefix: Vec<String>,
        at: usize,
        indent: String,
    },
    /// A table that only exists because of a deeper header.
    Implicit,
    /// An inline table.
    Inline {
        span: Option<Range<usize>>,
        last_end: Option<usize>,
        dotted: bool,
    },
}

/// What a path resolves to.
enum Found {
    Missing {
        depth: usize,
        container: Container,
    },
    /// A non-table value sits on the path before its end.
    Blocked,
    ArrayOfTables,
    /// A key/value pair in a standard table.
    Pair {
        old: EValue,
        value: Range<usize>,
        line: Range<usize>,
    },
    /// An entry of an inline table.
    Entry {
        old: EValue,
        value: Range<usize>,
        /// The text to delete to remove the entry; `None` when it cannot be
        /// cut out precisely (dotted keys inside the braces).
        remove: Option<Range<usize>>,
        /// The containing inline table, when the entry is its only one.
        only_in: Option<Range<usize>>,
    },
    /// A table (header, implicit or dotted).
    Table(TableInfo),
}

struct TableInfo {
    /// The header's span, for a `[header]` table.
    header: Option<Range<usize>>,
    /// Keys, in order.
    keys: Vec<String>,
    /// Every line to delete to remove the table (headers and key/value
    /// lines, its descendants' too), not including comment lines.
    lines: Vec<Range<usize>>,
    /// Whether it has no keys and no sub-tables.
    empty: bool,
    /// Whether a comment sits above the header, on its line, or in its
    /// body.
    commented: bool,
}

/// End of the last key/value directly in `t` (through dotted tables).
fn last_value_end(t: &ETable) -> Option<usize> {
    let mut end = None;
    for (_, item) in t.iter() {
        let e = match item {
            Item::Value(v) => v.span().map(|s| s.end),
            Item::Table(sub) if sub.is_dotted() => last_value_end(sub),
            _ => None,
        };
        end = end.max(e);
    }
    end
}

fn inline_last_end(t: &InlineTable) -> Option<usize> {
    let mut end = None;
    for (_, v) in t.iter() {
        let e = match v {
            EValue::InlineTable(sub) if sub.is_dotted() => inline_last_end(sub),
            v => v.span().map(|s| s.end),
        };
        end = end.max(e);
    }
    end
}

fn is_header(t: &ETable) -> bool {
    !t.is_implicit() && !t.is_dotted()
}

/// Starts of every header (`[t]` and `[[t]]`) in the document.
fn header_starts(t: &ETable, out: &mut Vec<usize>) {
    for (_, item) in t.iter() {
        match item {
            Item::Table(sub) => {
                if is_header(sub)
                    && let Some(s) = sub.span()
                {
                    out.push(s.start);
                }
                header_starts(sub, out);
            }
            Item::ArrayOfTables(a) => {
                for sub in a.iter() {
                    if let Some(s) = sub.span() {
                        out.push(s.start);
                    }
                    header_starts(sub, out);
                }
            }
            _ => {}
        }
    }
}

/// Lines to delete for removing `t`: its header line, key/value lines and
/// its descendants'.
fn table_lines(t: &ETable, text: &str, out: &mut Vec<Range<usize>>) {
    if is_header(t)
        && let Some(s) = t.span()
    {
        out.push(whole_lines(text, &s));
    }
    for (_, item) in t.iter() {
        match item {
            Item::Value(v) => {
                if let Some(s) = v.span() {
                    out.push(whole_lines(text, &s));
                }
            }
            Item::Table(sub) => table_lines(sub, text, out),
            Item::ArrayOfTables(a) => {
                for sub in a.iter() {
                    table_lines(sub, text, out);
                }
            }
            Item::None => {}
        }
    }
}

fn table_info(t: &ETable, text: &str, all_headers: &[usize]) -> TableInfo {
    let mut lines = Vec::new();
    table_lines(t, text, &mut lines);
    let header = if is_header(t) { t.span() } else { None };
    let commented = match &header {
        Some(h) => {
            let above = t
                .decor()
                .prefix()
                .and_then(|p| p.span())
                .and_then(|s| text.get(s))
                .is_some_and(has_comment);
            let line_end_at = line_end(text, h.end);
            let on_line = text.get(h.end..line_end_at).is_some_and(has_comment);
            let next = all_headers
                .iter()
                .copied()
                .filter(|&s| s > h.start)
                .min()
                .map_or(text.len(), |s| line_start(text, s));
            let body = text.get(line_end_at..next.max(line_end_at)).unwrap_or("");
            // Only white space, comments and this table's own key lines
            // live between its header and the next one.
            let mut body_comment = false;
            for line in body.split_inclusive('\n') {
                if line.trim_start().starts_with('#') {
                    body_comment = true;
                }
            }
            above || on_line || body_comment
        }
        None => false,
    };
    TableInfo {
        header,
        keys: t.iter().map(|(k, _)| k.to_owned()).collect(),
        lines,
        empty: t.is_empty(),
        commented,
    }
}

fn locate(doc: &Document<&str>, text: &str, path: &[String]) -> Found {
    let mut headers = Vec::new();
    header_starts(doc.as_table(), &mut headers);
    let mut table: &ETable = doc.as_table();
    // Depth of the nearest table that is not dotted (0: the root).
    let mut owner = 0;
    for (i, seg) in path.iter().enumerate() {
        let last = i + 1 == path.len();
        match table.get(seg) {
            None | Some(Item::None) => {
                let container = if i == 0 {
                    Container::Root {
                        last_end: last_value_end(table),
                        first_header: headers.iter().copied().min(),
                    }
                } else if table.is_dotted() {
                    let at = last_value_end(table).unwrap_or(0);
                    Container::Dotted {
                        prefix: path[owner..i].to_vec(),
                        at: line_end(text, at),
                        indent: indent_at(text, at),
                    }
                } else if table.is_implicit() {
                    Container::Implicit
                } else {
                    match last_value_end(table) {
                        Some(end) => Container::Header {
                            at: line_end(text, end),
                            indent: indent_at(text, end),
                        },
                        None => Container::Header {
                            at: line_end(text, table.span().map_or(0, |s| s.end)),
                            indent: String::new(),
                        },
                    }
                };
                return Found::Missing {
                    depth: i,
                    container,
                };
            }
            Some(Item::ArrayOfTables(_)) => return Found::ArrayOfTables,
            Some(Item::Table(sub)) => {
                if last {
                    return Found::Table(table_info(sub, text, &headers));
                }
                if !sub.is_dotted() {
                    owner = i + 1;
                }
                table = sub;
            }
            Some(Item::Value(v)) => {
                let Some(span) = v.span() else {
                    return Found::Blocked;
                };
                if last {
                    return Found::Pair {
                        old: v.clone(),
                        line: whole_lines(text, &span),
                        value: span,
                    };
                }
                return match v {
                    EValue::InlineTable(it) => locate_inline(it, path, i + 1),
                    _ => Found::Blocked,
                };
            }
        }
    }
    Found::Blocked
}

fn locate_inline(mut it: &InlineTable, path: &[String], mut i: usize) -> Found {
    loop {
        let seg = &path[i];
        let last = i + 1 == path.len();
        match it.get(seg) {
            None => {
                return Found::Missing {
                    depth: i,
                    container: Container::Inline {
                        span: it.span(),
                        last_end: inline_last_end(it),
                        dotted: it.is_dotted() || it.span().is_none(),
                    },
                };
            }
            Some(v) if last => {
                let Some(value) = v.span() else {
                    return Found::Blocked;
                };
                let keys: Vec<&str> = it.iter().map(|(k, _)| k).collect();
                let idx = keys.iter().position(|k| *k == seg.as_str()).unwrap_or(0);
                let key_start = |k: &str| it.key(k).and_then(|k| k.span()).map(|s| s.start);
                let simple = !it.is_dotted()
                    && it
                        .iter()
                        .all(|(_, v)| !matches!(v, EValue::InlineTable(t) if t.is_dotted()));
                let remove = if !simple {
                    None
                } else if idx + 1 < keys.len() {
                    match (key_start(seg), key_start(keys[idx + 1])) {
                        (Some(a), Some(b)) if a <= b => Some(a..b),
                        _ => None,
                    }
                } else if idx > 0 {
                    it.get(keys[idx - 1])
                        .and_then(EValue::span)
                        .map(|p| p.end..value.end)
                } else {
                    None
                };
                let only_in = if keys.len() == 1 && simple {
                    it.span()
                } else {
                    None
                };
                return Found::Entry {
                    old: v.clone(),
                    value,
                    remove,
                    only_in,
                };
            }
            Some(EValue::InlineTable(sub)) => {
                it = sub;
                i += 1;
            }
            Some(_) => return Found::Blocked,
        }
    }
}

// ------------------------------------------------------------ editing

struct Editor {
    nl: &'static str,
    /// Re-parses left; a guard against pathological recursion.
    budget: u32,
}

fn parse(text: &str) -> Result<Document<&str>, EditError> {
    Document::parse(text).map_err(|e| {
        EditError::Invalid(format!(
            "internal error: an edit produced unparsable TOML ({})",
            e.message().trim_end()
        ))
    })
}

/// Paths whose table values are written inline.
fn inline_target(path: &[String]) -> bool {
    matches!(
        path.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        ["theme"] | ["profile", _, "theme"]
    )
}

fn join(path: &[String], key: &str) -> Vec<String> {
    let mut p = path.to_vec();
    p.push(key.to_owned());
    p
}

impl Editor {
    fn spend(&mut self) -> Result<(), EditError> {
        if self.budget == 0 {
            return Err(EditError::Invalid("the edit is too large".into()));
        }
        self.budget -= 1;
        Ok(())
    }

    fn set(&mut self, text: &str, path: &[String], v: &Value) -> Result<String, EditError> {
        self.spend()?;
        if let Value::Table(t) = v
            && !inline_target(path)
        {
            let doc = parse(text)?;
            match locate(&doc, text, path) {
                Found::Table(info) => {
                    drop(doc);
                    let mut out = text.to_owned();
                    for (k, sub) in t {
                        let p = join(path, k);
                        check_path(&p)?;
                        out = self.set(&out, &p, sub)?;
                    }
                    for k in info.keys.iter().filter(|k| !t.contains_key(*k)) {
                        out = self.unset(&out, &join(path, k), false)?;
                    }
                    return Ok(out);
                }
                Found::Missing {
                    container: Container::Root { .. } | Container::Implicit,
                    ..
                } if t.is_empty() => {
                    return Ok(self.append_table(text, path, &[]));
                }
                Found::Missing {
                    container: Container::Inline { .. },
                    ..
                } => {}
                Found::Missing { .. } if !t.is_empty() => {
                    drop(doc);
                    let mut out = text.to_owned();
                    for (k, sub) in t {
                        let p = join(path, k);
                        check_path(&p)?;
                        out = self.set(&out, &p, sub)?;
                    }
                    return Ok(out);
                }
                _ => {}
            }
        }
        let doc = parse(text)?;
        match locate(&doc, text, path) {
            Found::Pair { old, value, .. } | Found::Entry { old, value, .. } => {
                Ok(splice(text, replace_value(text, &old, value, v, self.nl)))
            }
            Found::Table(_) => {
                drop(doc);
                let cleared = self.unset(text, path, false)?;
                let doc = parse(&cleared)?;
                match locate(&doc, &cleared, path) {
                    Found::Missing { depth, container } => {
                        Ok(self.insert(&cleared, path, depth, container, v)?)
                    }
                    _ => Err(EditError::Invalid(format!(
                        "`{}`: cannot replace this table; edit the file by hand",
                        display_path(path)
                    ))),
                }
            }
            Found::Missing { depth, container } => self.insert(text, path, depth, container, v),
            Found::Blocked => Err(EditError::Invalid(format!(
                "`{}`: a value that is not a table is in the way",
                display_path(path)
            ))),
            Found::ArrayOfTables => Err(EditError::Invalid(format!(
                "`{}` is an array of tables; edit the file by hand",
                display_path(path)
            ))),
        }
    }

    fn insert(
        &mut self,
        text: &str,
        path: &[String],
        depth: usize,
        container: Container,
        v: &Value,
    ) -> Result<String, EditError> {
        let rem = &path[depth..];
        let value = render(v, Style::default());
        let nl = self.nl;
        Ok(match container {
            Container::Inline {
                span,
                last_end,
                dotted,
            } => {
                let Some(span) = span.filter(|_| !dotted) else {
                    return Err(EditError::Invalid(format!(
                        "`{}`: cannot add to a dotted key inside an inline table; edit the file by hand",
                        display_path(path)
                    )));
                };
                let entry = format!("{} = {value}", render_keys(rem));
                match last_end {
                    Some(end) => splice(text, vec![(end..end, format!(", {entry}"))]),
                    None => splice(text, vec![(span, format!("{{ {entry} }}"))]),
                }
            }
            Container::Header { at, indent } => {
                let line = format!("{indent}{} = {value}", render_keys(rem));
                insert_line(text, at, &line, nl)
            }
            Container::Dotted { prefix, at, indent } => {
                let mut keys = prefix;
                keys.extend_from_slice(rem);
                let line = format!("{indent}{} = {value}", render_keys(&keys));
                insert_line(text, at, &line, nl)
            }
            Container::Implicit => {
                let (table, key) = path.split_at(path.len() - 1);
                let line = format!("{} = {value}", render_keys(key));
                self.append_table(text, table, &[line])
            }
            Container::Root {
                last_end,
                first_header,
            } => {
                if rem.len() > 1 {
                    let (table, key) = path.split_at(path.len() - 1);
                    let line = format!("{} = {value}", render_keys(key));
                    return Ok(self.append_table(text, table, &[line]));
                }
                let line = format!("{} = {value}", render_keys(rem));
                if let Some(end) = last_end {
                    insert_line(text, line_end(text, end), &line, nl)
                } else if let Some(h) = first_header {
                    // Above the comment lines attached to the first header.
                    let mut at = line_start(text, h);
                    while at > 0 {
                        let prev = line_start(text, at - 1);
                        if text[prev..at].trim_start().starts_with('#') {
                            at = prev;
                        } else {
                            break;
                        }
                    }
                    let next = &text[at..line_end(text, at)];
                    let gap = if is_blank(next) { "" } else { nl };
                    splice(text, vec![(at..at, format!("{line}{nl}{gap}"))])
                } else {
                    let mut out = text.to_owned();
                    if !out.is_empty() {
                        if !out.ends_with('\n') {
                            out.push_str(nl);
                        }
                        if !ends_with_blank_line(&out) {
                            out.push_str(nl);
                        }
                    }
                    out.push_str(&line);
                    out.push_str(nl);
                    out
                }
            }
        })
    }

    /// Appends `[table]` and `lines` at the end of the file.
    fn append_table(&self, text: &str, table: &[String], lines: &[String]) -> String {
        let nl = self.nl;
        let mut out = text.to_owned();
        if !out.is_empty() {
            if !out.ends_with('\n') {
                out.push_str(nl);
            }
            if !ends_with_blank_line(&out) {
                out.push_str(nl);
            }
        }
        out.push('[');
        out.push_str(&render_keys(table));
        out.push(']');
        out.push_str(nl);
        for l in lines {
            out.push_str(l);
            out.push_str(nl);
        }
        out
    }

    fn unset(&mut self, text: &str, path: &[String], cleanup: bool) -> Result<String, EditError> {
        self.spend()?;
        let doc = parse(text)?;
        let out = match locate(&doc, text, path) {
            Found::Missing { .. } | Found::Blocked => return Ok(text.to_owned()),
            Found::ArrayOfTables => {
                return Err(EditError::Invalid(format!(
                    "`{}` is an array of tables; edit the file by hand",
                    display_path(path)
                )));
            }
            Found::Pair { line, .. } => splice(text, vec![(line, String::new())]),
            Found::Entry {
                remove, only_in, ..
            } => match (only_in, remove) {
                (Some(span), _) => splice(text, vec![(span, "{}".into())]),
                (None, Some(r)) => splice(text, vec![(r, String::new())]),
                (None, None) => {
                    return Err(EditError::Invalid(format!(
                        "`{}`: cannot remove a dotted key inside an inline table; edit the file by hand",
                        display_path(path)
                    )));
                }
            },
            Found::Table(info) => remove_table(text, &info),
        };
        drop(doc);
        if cleanup {
            self.cleanup(out, &path[..path.len() - 1])
        } else {
            Ok(out)
        }
    }

    /// Removes tables emptied by an unset, innermost first.
    fn cleanup(&mut self, mut text: String, mut path: &[String]) -> Result<String, EditError> {
        while !path.is_empty() {
            if path.len() == 2 && path[0] == "profile" {
                break;
            }
            self.spend()?;
            let doc = parse(&text)?;
            let next = match locate(&doc, &text, path) {
                Found::Missing { .. } => None,
                Found::Table(info) => {
                    if !info.empty || info.commented {
                        break;
                    }
                    if info.header.is_some() {
                        Some(remove_table(&text, &info))
                    } else {
                        None
                    }
                }
                Found::Pair { old, line, value } => match &old {
                    EValue::InlineTable(t) if t.is_empty() => {
                        let outside = format!(
                            "{}{}",
                            &text[line.start..value.start],
                            &text[value.end..line.end]
                        );
                        if has_comment(&outside) {
                            break;
                        }
                        Some(splice(&text, vec![(line, String::new())]))
                    }
                    _ => break,
                },
                Found::Entry {
                    old,
                    remove,
                    only_in,
                    ..
                } => match &old {
                    EValue::InlineTable(t) if t.is_empty() => match (only_in, remove) {
                        (Some(span), _) => Some(splice(&text, vec![(span, "{}".into())])),
                        (None, Some(r)) => Some(splice(&text, vec![(r, String::new())])),
                        (None, None) => break,
                    },
                    _ => break,
                },
                Found::Blocked | Found::ArrayOfTables => break,
            };
            drop(doc);
            if let Some(t) = next {
                text = t;
            }
            path = &path[..path.len() - 1];
        }
        Ok(text)
    }
}

/// Inserts `line` at the line start `at` (or the end of the file).
fn insert_line(text: &str, at: usize, line: &str, nl: &str) -> String {
    if at >= text.len() && !text.is_empty() && !text.ends_with('\n') {
        return format!("{text}{nl}{line}");
    }
    splice(text, vec![(at..at, format!("{line}{nl}"))])
}

/// Deletes a table's header and key lines; with the blank lines before
/// its header (and after it, when nothing precedes it).
fn remove_table(text: &str, info: &TableInfo) -> String {
    let mut ranges = info.lines.clone();
    if let Some(h) = &info.header {
        let mut start = line_start(text, h.start);
        while start > 0 {
            let prev = line_start(text, start - 1);
            if is_blank(&text[prev..start]) {
                start = prev;
            } else {
                break;
            }
        }
        let header_line = whole_lines(text, h);
        let end = header_line.end;
        if start == 0 {
            // Nothing before it: drop the blank lines after its block too
            // (the header and the removed lines that follow it directly).
            let mut covered = header_line.end;
            let mut sorted: Vec<_> = ranges.iter().filter(|r| r.start >= covered).collect();
            sorted.sort_by_key(|r| r.start);
            for r in sorted {
                if r.start == covered {
                    covered = r.end;
                } else if r.start > covered {
                    break;
                }
            }
            let mut after = covered;
            while after < text.len() {
                let e = line_end(text, after);
                if is_blank(&text[after..e]) {
                    after = e;
                } else {
                    break;
                }
            }
            if after > covered {
                ranges.push(covered..after);
            }
        }
        ranges.push(start..end);
    }
    // Merge overlapping and adjacent ranges.
    ranges.sort_by_key(|r| r.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for r in ranges {
        if let Some(last) = merged.last_mut()
            && r.start <= last.end
        {
            last.end = last.end.max(r.end);
            continue;
        }
        merged.push(r);
    }
    splice(
        text,
        merged.into_iter().map(|r| (r, String::new())).collect(),
    )
}

/// The splices that replace the value at `span` with `new`.
fn replace_value(
    text: &str,
    old: &EValue,
    span: Range<usize>,
    new: &Value,
    nl: &str,
) -> Vec<(Range<usize>, String)> {
    if same(old, new) {
        return Vec::new();
    }
    if let (EValue::Array(a), Value::Array(b)) = (old, new)
        && let Some(edits) = array_edits(text, a, span.clone(), b, nl)
    {
        return edits;
    }
    let style = Style {
        literal: is_literal_repr(old, text),
        integer: matches!(old, EValue::Integer(_)),
    };
    vec![(span, render(new, style))]
}

/// Element-wise list edits: the common head and tail stay, differing
/// elements are replaced in place, extra ones deleted or added. `None`
/// when the array has no usable spans.
fn array_edits(
    text: &str,
    old: &EArray,
    span: Range<usize>,
    new: &[Value],
    nl: &str,
) -> Option<Vec<(Range<usize>, String)>> {
    let elems: Vec<(&EValue, Range<usize>)> = old
        .iter()
        .map(|v| v.span().map(|s| (v, s)))
        .collect::<Option<_>>()?;
    let literal = elems
        .iter()
        .find(|(v, _)| matches!(v, EValue::String(_)))
        .is_some_and(|(v, _)| is_literal_repr(v, text));
    let style = Style {
        literal,
        integer: false,
    };
    if elems.is_empty() {
        return Some(vec![(span, render(&Value::Array(new.to_vec()), style))]);
    }
    let (n_old, n_new) = (elems.len(), new.len());
    let mut p = 0;
    while p < n_old && p < n_new && same(elems[p].0, &new[p]) {
        p += 1;
    }
    let mut s = 0;
    while s < n_old - p && s < n_new - p && same(elems[n_old - 1 - s].0, &new[n_new - 1 - s]) {
        s += 1;
    }
    let mid_old = p..n_old - s;
    let mid_new = p..n_new - s;
    let k = mid_old.len().min(mid_new.len());
    let mut edits = Vec::new();
    for i in 0..k {
        edits.push((elems[p + i].1.clone(), render(&new[p + i], style)));
    }
    let line_mode = one_per_line(text, &elems, &span);
    if mid_old.len() > k {
        let gone = p + k..mid_old.end;
        if line_mode {
            for e in &elems[gone] {
                edits.push((whole_lines(text, &e.1), String::new()));
            }
        } else if gone.start > 0 {
            edits.push((
                elems[gone.start - 1].1.end..elems[gone.end - 1].1.end,
                String::new(),
            ));
        } else if gone.end < n_old {
            edits.push((elems[0].1.start..elems[gone.end].1.start, String::new()));
        } else {
            return Some(vec![(span, "[]".into())]);
        }
    }
    if mid_new.len() > k {
        let added = &new[p + k..mid_new.end];
        let after = p + k; // number of old elements before the new ones
        if line_mode {
            let indent = indent_at(text, elems[0].1.start);
            let mut block = String::new();
            for v in added {
                block.push_str(&format!("{indent}{},{nl}", render(v, style)));
            }
            if after == 0 {
                let at = line_end(text, span.start);
                edits.push((at..at, block));
            } else {
                let prev = &elems[after - 1].1;
                let rest = &text[prev.end..line_end(text, prev.end)];
                if !rest.trim_start().starts_with(',') {
                    edits.push((prev.end..prev.end, ",".into()));
                }
                let at = line_end(text, prev.end);
                edits.push((at..at, block));
            }
        } else {
            let items: Vec<String> = added.iter().map(|v| render(v, style)).collect();
            if after == 0 {
                let at = elems[0].1.start;
                edits.push((at..at, format!("{}, ", items.join(", "))));
            } else {
                let at = elems[after - 1].1.end;
                edits.push((at..at, format!(", {}", items.join(", "))));
            }
        }
    }
    Some(edits)
}

/// Whether every element sits alone on its line (with an optional comma
/// and comment) and the closing bracket has its own line.
fn one_per_line(text: &str, elems: &[(&EValue, Range<usize>)], span: &Range<usize>) -> bool {
    if span.end == 0 || !text[span.clone()].contains('\n') {
        return false;
    }
    let close = span.end - 1;
    if !text[line_start(text, close)..close].trim().is_empty() {
        return false;
    }
    elems.iter().all(|(_, r)| {
        let before = &text[line_start(text, r.start)..r.start];
        let after_end = line_end(text, r.end);
        let after = text[r.end..after_end].trim_start_matches([' ', '\t']);
        let after = after
            .strip_prefix(',')
            .unwrap_or(after)
            .trim_start_matches([' ', '\t']);
        before.trim().is_empty()
            && !text[r.clone()].contains('\n')
            && (after.is_empty()
                || after.starts_with('#')
                || after.starts_with('\n')
                || after.starts_with("\r\n"))
    })
}

// ------------------------------------------------------------ diff

fn diff_lines(old: &str, new: &str) -> Vec<Hunk> {
    let split = |s: &str| -> Vec<String> {
        s.split_inclusive('\n')
            .map(|l| l.trim_end_matches(['\n', '\r']).to_owned())
            .collect()
    };
    let a = split(old);
    let b = split(new);
    let mut p = 0;
    while p < a.len() && p < b.len() && a[p] == b[p] {
        p += 1;
    }
    let mut s = 0;
    while s < a.len() - p && s < b.len() - p && a[a.len() - 1 - s] == b[b.len() - 1 - s] {
        s += 1;
    }
    let ma = &a[p..a.len() - s];
    let mb = &b[p..b.len() - s];
    // (old index, new index) pairs of equal lines in the middle.
    let mut common: Vec<(usize, usize)> = Vec::new();
    if !ma.is_empty() && !mb.is_empty() && ma.len().saturating_mul(mb.len()) <= 4_000_000 {
        let (n, m) = (ma.len(), mb.len());
        let mut dp = vec![0u32; (n + 1) * (m + 1)];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i * (m + 1) + j] = if ma[i] == mb[j] {
                    dp[(i + 1) * (m + 1) + j + 1] + 1
                } else {
                    dp[(i + 1) * (m + 1) + j].max(dp[i * (m + 1) + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n && j < m {
            if ma[i] == mb[j] {
                common.push((i, j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * (m + 1) + j] >= dp[i * (m + 1) + j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    common.push((ma.len(), mb.len()));
    let mut hunks = Vec::new();
    let (mut i, mut j) = (0, 0);
    for (ci, cj) in common {
        if ci > i || cj > j {
            let removed = ma[i..ci].to_vec();
            let added = mb[j..cj].to_vec();
            let old_line = if removed.is_empty() { p + i } else { p + i + 1 };
            let new_line = if added.is_empty() { p + j } else { p + j + 1 };
            hunks.push(Hunk {
                old_line,
                removed,
                new_line,
                added,
            });
        }
        i = ci + 1;
        j = cj + 1;
    }
    hunks
}

// ------------------------------------------------------------ files

/// Reads with the loader's cap. `None` when the file does not exist.
fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, EditError> {
    // As root the file and the folders above it pass the chain check
    // first, as for the loader.
    #[cfg(unix)]
    if crabitty_privilege::uid::is_root() {
        return crate::load::read_checked(
            path,
            MAX_FILE_BYTES,
            &crabitty_privilege::chain::Policy::root(),
        )
        .map_err(EditError::Invalid);
    }
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(EditError::Io(e)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(EditError::Invalid(format!(
            "the file is larger than {} MiB",
            MAX_FILE_BYTES / (1024 * 1024)
        )));
    }
    Ok(Some(bytes))
}

/// Whether a regular file exists at `path`; an error for a symbolic link
/// (dangling or not) or anything that is not a regular file.
fn check_target(path: &Path) -> Result<bool, EditError> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Ok(true),
        Ok(_) => Err(EditError::NotRegularFile(path.to_path_buf())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(EditError::Io(e)),
    }
}

fn create_dir(dir: &Path) -> Result<(), EditError> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)?;
    Ok(())
}

#[cfg(unix)]
fn keep_permissions(file: &std::fs::File, perms: std::fs::Permissions) -> std::io::Result<()> {
    // fchmod on the open temporary file: no path, so no link to follow.
    file.set_permissions(perms)
}

#[cfg(not(unix))]
fn keep_permissions(_file: &std::fs::File, _perms: std::fs::Permissions) -> std::io::Result<()> {
    // Windows: the only permission bit is read-only; replacing a read-only
    // file fails at the rename and is reported.
    Ok(())
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// A temporary sibling file, removed on drop unless disarmed.
struct TempFile {
    path: PathBuf,
    file: Option<std::fs::File>,
    armed: bool,
}

impl TempFile {
    fn create(dir: &Path, name: &str, new_file: bool) -> Result<Self, EditError> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let mut last = None;
        for _ in 0..16 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".{name}.{}-{n}-{nanos:x}.tmp", std::process::id()));
            let mut opts = std::fs::OpenOptions::new();
            // create_new: O_CREAT|O_EXCL, which never follows a link
            // planted at the name.
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(if new_file { 0o666 } else { 0o600 });
            }
            #[cfg(not(unix))]
            let _ = new_file;
            match opts.open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                        armed: true,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => return Err(EditError::Io(e)),
            }
        }
        Err(EditError::Io(last.unwrap_or_else(|| {
            std::io::Error::other("cannot create a temporary file")
        })))
    }

    fn file(&self) -> Result<std::fs::File, EditError> {
        match &self.file {
            Some(f) => Ok(f.try_clone()?),
            None => Err(EditError::Io(std::io::Error::other(
                "temporary file closed",
            ))),
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        self.file = None;
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_fields_match_the_schema() {
        let schema = crate::json_schema();
        let props = schema.as_value()["$defs"]["Profile"]["properties"]
            .as_object()
            .expect("Profile properties");
        let mut schema_keys: Vec<&str> = props.keys().map(String::as_str).collect();
        schema_keys.sort_unstable();
        let mut ours = PROFILE_FIELDS.to_vec();
        ours.sort_unstable();
        assert_eq!(schema_keys, ours);
    }

    #[test]
    fn keys_and_strings_render() {
        assert_eq!(render_key("ctrl+a"), "\"ctrl+a\"");
        assert_eq!(render_key("font_size"), "font_size");
        assert_eq!(basic_string("a\u{1}b"), "\"a\\u0001b\"");
        assert_eq!(render_float(1e-7), "1e-7");
        assert_eq!(render_float(12.0), "12.0");
        assert_eq!(render_float(f64::NAN), "nan");
    }

    #[test]
    fn diff_hunks() {
        let h = diff_lines("a\nb\nc\n", "a\nx\nc\nd\n");
        assert_eq!(h.len(), 2);
        assert_eq!((h[0].old_line, h[0].new_line), (2, 2));
        assert_eq!((h[1].old_line, h[1].new_line), (3, 4));
        assert!(diff_lines("", "").is_empty());
        assert_eq!(diff_lines("", "a\n")[0].added, ["a"]);
    }

    #[test]
    fn line_helpers() {
        let t = "ab\ncd\r\nef";
        assert_eq!(line_start(t, 4), 3);
        assert_eq!(line_end(t, 4), 7);
        assert_eq!(line_end(t, 8), t.len());
        assert!(ends_with_blank_line("a\n\n"));
        assert!(ends_with_blank_line("a\r\n\r\n"));
        assert!(!ends_with_blank_line("a\n"));
    }
}
