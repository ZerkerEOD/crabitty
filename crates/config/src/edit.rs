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
//! - [`fill_in`] adds to a config file, as comments, what the reference
//!   config file holds and the file lacks (every setting and default key),
//!   and never changes or removes a line. The program's own settings
//!   window saves with [`write_user_file_filled`], and opening the file
//!   for a person goes through [`fill_in_file`]; other writers (the
//!   command-line tools) keep to [`write_user_file`].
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
    write_text(path, expected, |original| {
        let original = original.unwrap_or("");
        let new = apply_edits(original, edits)?;
        Ok((new != original).then_some(new))
    })
}

/// [`write_user_file`] for the program's own settings window: a missing
/// file starts as `reference` (the reference config file of this system)
/// before the edits apply, and the edited text is then filled in from
/// `reference` ([`fill_in`]), so that the file goes on holding every
/// setting and default key. When the edits change nothing, nothing is
/// written, as with [`write_user_file`].
pub fn write_user_file_filled(
    path: &Path,
    expected: Option<FileStamp>,
    edits: &[Edit],
    reference: &str,
) -> Result<FileStamp, EditError> {
    write_text(path, expected, |original| {
        let base = original.unwrap_or(reference);
        let edited = apply_edits(base, edits)?;
        if edited == base {
            return Ok(None);
        }
        Ok(Some(fill_in(&edited, reference)))
    })
}

/// What [`fill_in_file`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filled {
    /// There was no file: it was made, holding the reference.
    Created,
    /// Lines of the reference the file lacked were added to it.
    FilledIn,
    /// Nothing was written: the file lacked nothing, or it does not load
    /// (the person is mending it, and the loader's own message says what is
    /// wrong), or it is not TOML.
    Unchanged,
}

/// Brings the config file at `path` up to date with `reference` (the
/// reference config file of this system): a missing file (and its folder)
/// is made holding `reference`; a file that exists and loads is filled in
/// ([`fill_in`]). The file is replaced atomically, as by
/// [`write_user_file`], and only when nobody saved it in between (one more
/// try when somebody did). Refused as [`write_user_file`] refuses: a
/// symbolic link or another file that is not a regular one, a file over
/// [`MAX_CONFIG_BYTES`], a file that cannot be read or written.
pub fn fill_in_file(path: &Path, reference: &str) -> Result<Filled, EditError> {
    let mut retried = false;
    loop {
        check_target(path)?;
        let expected = read_bytes(path)?.map(|bytes| FileStamp::of(&bytes));
        let mut outcome = Filled::Unchanged;
        let written = write_text(path, expected, |original| match original {
            None => {
                outcome = Filled::Created;
                Ok(Some(reference.to_owned()))
            }
            Some(text) => {
                if crate::parse_str(text, Layer::User).is_err() {
                    return Ok(None);
                }
                let new = fill_in(text, reference);
                if new == text {
                    return Ok(None);
                }
                outcome = Filled::FilledIn;
                Ok(Some(new))
            }
        });
        match written {
            Ok(_) => return Ok(outcome),
            Err(EditError::Changed) if !retried => retried = true,
            Err(EditError::Unparsable(_)) => return Ok(Filled::Unchanged),
            Err(e) => return Err(e),
        }
    }
}

/// Reads `path` (refusing a link or another file that is not a regular
/// one), checks it against `expected`, asks `make` for the new text (given
/// the current text, `None` when the file does not exist; `None` back
/// writes nothing), and replaces the file atomically: an exclusively
/// created sibling temporary file, written, flushed, checked with the real
/// loader, then renamed over the original after a last look that nobody
/// saved it in between. Keeps the original's Unix permissions; makes the
/// file's folder when it is missing.
fn write_text(
    path: &Path,
    expected: Option<FileStamp>,
    make: impl FnOnce(Option<&str>) -> Result<Option<String>, EditError>,
) -> Result<FileStamp, EditError> {
    let existed = check_target(path)?;
    let current = if existed { read_bytes(path)? } else { None };
    let stamp = current.as_deref().map(FileStamp::of);
    if stamp != expected {
        return Err(EditError::Changed);
    }
    let original = match current {
        Some(bytes) => Some(
            String::from_utf8(bytes)
                .map_err(|_| EditError::Unparsable("the file is not valid UTF-8".into()))?,
        ),
        None => None,
    };
    let Some(new) = make(original.as_deref())? else {
        return Ok(stamp.unwrap_or_else(|| FileStamp::of(b"")));
    };
    if new.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large());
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

// ------------------------------------------------------------ fill-in

/// The largest config file read or written, in bytes (the loader's cap).
pub const MAX_CONFIG_BYTES: u64 = MAX_FILE_BYTES;

/// `text` with every line that is not blank, a comment or a `[table]`
/// header line commented out (`# ` put before it), line endings kept. The
/// reference config file is the shipped example run through this: every
/// table stays a real header, so that removing the `#` of one key's line
/// is enough to set it.
pub fn commented_out(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\n', '\r']);
        if !is_blank(content) && !is_comment(content) && real_header(content).is_none() {
            out.push_str("# ");
        }
        out.push_str(line);
    }
    out
}

/// `text` (a config file, such as the shipped example) without the keys
/// `drop` names, each given as its dotted path (`window.backdrop`): the
/// key's line goes, with the lines its value runs on to and the comment
/// lines directly above it that describe it. Every other line stays as it
/// is. The reference config file of a system is built from the example
/// without the keys that do nothing on that system.
pub fn without_keys(text: &str, drop: impl Fn(&str) -> bool) -> String {
    fn flush(out: &mut String, held: &mut Vec<&str>) {
        for line in held.drain(..) {
            out.push_str(line);
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut table: Vec<String> = Vec::new();
    // The comment lines since the last blank line, header or key: they
    // describe the next key.
    let mut held: Vec<&str> = Vec::new();
    // Brackets the last key's value left open, and whether that key goes.
    let mut depth = 0i64;
    let mut dropping = false;
    // Brackets the last commented key's value left open.
    let mut commented_depth = 0i64;
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\n', '\r']);
        if depth > 0 {
            depth = (depth + bracket_depth(content)).max(0);
            if !dropping {
                out.push_str(line);
            }
            continue;
        }
        if is_blank(content) {
            flush(&mut out, &mut held);
            commented_depth = 0;
            out.push_str(line);
            continue;
        }
        if is_comment(content) {
            if commented_depth > 0 && commented_key(content).is_none() {
                commented_depth = (commented_depth + bracket_depth(comment_text(content))).max(0);
                out.push_str(line);
            } else if let Some((_, value)) = commented_key(content) {
                // A commented key and what describes it stay together.
                held.push(line);
                flush(&mut out, &mut held);
                commented_depth = bracket_depth(value).max(0);
            } else {
                held.push(line);
            }
            continue;
        }
        commented_depth = 0;
        if let Some(path) = real_header(content) {
            flush(&mut out, &mut held);
            table = path;
            out.push_str(line);
            continue;
        }
        if let Some(rest) = content.trim_start_matches([' ', '\t']).strip_prefix("[[") {
            flush(&mut out, &mut held);
            table = dotted_key(rest).map_or_else(|| vec![String::new()], |(path, _)| path);
            out.push_str(line);
            continue;
        }
        let key =
            dotted_key(content).and_then(|(path, rest)| Some((path, rest.strip_prefix('=')?)));
        let Some((path, value)) = key else {
            flush(&mut out, &mut held);
            out.push_str(line);
            continue;
        };
        let full: Vec<String> = table.iter().cloned().chain(path).collect();
        depth = bracket_depth(value).max(0);
        dropping = drop(&full.join("."));
        if dropping {
            held.clear();
        } else {
            flush(&mut out, &mut held);
            out.push_str(line);
        }
    }
    flush(&mut out, &mut held);
    out
}

/// Adds to the config file `text` what the reference config file
/// `reference` holds and `text` lacks, as comments, and never changes or
/// removes a line that is there:
///
/// - the reference's opening comment block, at the top, when the file
///   does not hold its first line;
/// - for each table of the reference whose `[header]` the file has, the
///   reference's commented lines of each key the table has neither as a
///   real key nor as a commented line (`# key = ...`), with the comment
///   lines that describe it, after the table's last key; the same for the
///   keys before the first table; a commented example block (a run that
///   starts with a commented `# [header]`) or a paragraph of comments is
///   added when the file holds no line with its header or its first line;
/// - each table of the reference the file does not have, as a real
///   `[header]` with its commented lines, at the end of the file, in the
///   reference's order. A commented header in the file does not count; a
///   table the file defines in another way (with dotted keys, inline, as
///   an array of tables) is left alone, since a header would clash.
///
/// Only comment lines, blank lines and empty table headers are added, so
/// the file loads to the same configuration, with the same warnings or
/// errors; that is checked, and when it would not hold (or the file would
/// pass [`MAX_CONFIG_BYTES`]) `text` is returned unchanged. A file that is
/// not TOML is returned unchanged too. Line endings (LF or CRLF), a byte
/// order mark and the presence of a final newline are kept. Filling in
/// the result again changes nothing.
pub fn fill_in(text: &str, reference: &str) -> String {
    match fill_in_unchecked(text, reference) {
        Some(out) if out.len() as u64 <= MAX_FILE_BYTES && loads_alike(text, &out) => out,
        _ => text.to_owned(),
    }
}

/// Whether two texts of the user file load to the same configuration with
/// the same warnings, or are refused with the same errors (where they are
/// aside: added lines move them).
pub(crate) fn loads_alike(a: &str, b: &str) -> bool {
    type Outcome = (Option<Config>, Vec<(crate::Severity, String)>);
    fn outcome(text: &str) -> Outcome {
        match crate::parse_str(text, Layer::User) {
            Ok(l) => (
                Some(l.config),
                l.warnings
                    .into_iter()
                    .map(|d| (d.severity, d.message))
                    .collect(),
            ),
            Err(r) => (
                None,
                r.diagnostics
                    .into_iter()
                    .map(|d| (d.severity, d.message))
                    .collect(),
            ),
        }
    }
    outcome(a) == outcome(b)
}

/// [`fill_in`] without its final check: `None` when the file is not TOML
/// or either text is over the cap.
pub(crate) fn fill_in_unchecked(text: &str, reference: &str) -> Option<String> {
    if text.len() as u64 > MAX_FILE_BYTES || reference.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let (bom, body) = match text.strip_prefix(BOM) {
        Some(rest) => (BOM, rest),
        None => ("", text),
    };
    let doc = Document::parse(body).ok()?;
    let reference = Reference::parse(reference);
    let map = FileMap::new(&doc, body);
    let root = doc.as_table();
    let mut inserts: Vec<(usize, Vec<Out<'_>>)> = Vec::new();

    // The opening comment block.
    if let Some(first) = reference.head.first()
        && !map.has_line(first)
    {
        let mut block: Vec<Out<'_>> = reference.head.iter().copied().map(Out::Text).collect();
        block.push(Out::Blank);
        inserts.push((0, block));
    }

    // Keys before the first table.
    let top_end = map
        .headers
        .first()
        .map_or(body.len(), |&h| line_start(body, h));
    let top = map.scan(0, top_end);
    let mut block = Vec::new();
    for item in &reference.top {
        if !map.has_item(item, root, &top.commented) {
            item.emit(&mut block);
        }
    }
    if !block.is_empty() {
        let at = match top
            .last_end
            .max(last_value_end(root).map(|e| line_end(body, e)))
        {
            Some(at) => at,
            None if top_end < body.len() => {
                // Above the comment lines that belong to the first table.
                block.push(Out::Blank);
                map.comments_above(top_end)
            }
            None => body.len(),
        };
        inserts.push((at, block));
    }

    // Tables the file has: their missing keys. Tables it lacks: whole.
    let mut appended: Vec<Out<'_>> = Vec::new();
    for table in &reference.tables {
        match place(root, &table.path) {
            Place::Header(t) => {
                let Some(h) = t.span() else { continue };
                let start = line_end(body, h.end);
                let end = map
                    .headers
                    .iter()
                    .copied()
                    .find(|&s| s > h.start)
                    .map_or(body.len(), |s| line_start(body, s));
                let region = map.scan(start, end.max(start));
                let mut block = Vec::new();
                for item in &table.items {
                    if !map.has_item(item, t, &region.commented) {
                        item.emit(&mut block);
                    }
                }
                if !block.is_empty() {
                    let at = region
                        .last_end
                        .max(last_value_end(t).map(|e| line_end(body, e)))
                        .unwrap_or(start);
                    inserts.push((at, block));
                }
            }
            Place::Absent => {
                appended.push(Out::Blank);
                appended.push(Out::Text(table.header));
                for &line in &table.body {
                    if is_blank(line) {
                        appended.push(Out::Blank);
                    } else {
                        appended.push(Out::Text(line));
                    }
                }
            }
            Place::Elsewhere => {}
        }
    }
    if appended.iter().any(|o| matches!(o, Out::Text(_))) {
        inserts.push((body.len(), appended));
    }
    if inserts.is_empty() {
        return Some(text.to_owned());
    }
    let nl = if body.contains("\r\n") { "\r\n" } else { "\n" };
    Some(format!("{bom}{}", render_filled(body, inserts, nl)))
}

/// A line to add: text (without its line ending), or a blank line that is
/// written only between two lines that are not blank.
#[derive(Clone, Copy, Debug)]
enum Out<'r> {
    Text(&'r str),
    Blank,
}

/// `body` with the blocks of `inserts` added at their line starts (or at
/// the end), in order; a block at the same place as another goes after
/// it. The body's bytes are all kept, in order.
fn render_filled(body: &str, mut inserts: Vec<(usize, Vec<Out<'_>>)>, nl: &str) -> String {
    inserts.sort_by_key(|(at, _)| *at);
    let added: usize = inserts
        .iter()
        .flat_map(|(_, b)| b)
        .map(|o| match o {
            Out::Text(t) => t.len() + 2,
            Out::Blank => 2,
        })
        .sum();
    let mut out = String::with_capacity(body.len() + added);
    // Whether the last line written is blank (the start counts as one, so
    // that nothing starts with a blank line).
    let mut last_blank = true;
    let mut pending = false;
    let mut at = 0;
    let copy = |out: &mut String, chunk: &str, pending: &mut bool, last_blank: &mut bool| {
        if chunk.is_empty() {
            return;
        }
        let first = &chunk[..chunk.find('\n').map_or(chunk.len(), |i| i + 1)];
        if *pending && !*last_blank && !is_blank(first) {
            out.push_str(nl);
        }
        *pending = false;
        out.push_str(chunk);
        let trimmed = chunk.strip_suffix('\n').unwrap_or(chunk);
        let last = &trimmed[trimmed.rfind('\n').map_or(0, |i| i + 1)..];
        *last_blank = is_blank(last);
    };
    let mut wrote_at_end = false;
    for (pos, block) in inserts {
        let pos = pos.min(body.len());
        if pos > at {
            copy(&mut out, &body[at..pos], &mut pending, &mut last_blank);
            at = pos;
        }
        for o in block {
            match o {
                Out::Blank => pending = true,
                Out::Text(t) => {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push_str(nl);
                    }
                    if pending && !last_blank {
                        out.push_str(nl);
                    }
                    pending = false;
                    out.push_str(t);
                    out.push_str(nl);
                    last_blank = is_blank(t);
                    wrote_at_end = at == body.len();
                }
            }
        }
    }
    if at < body.len() {
        copy(&mut out, &body[at..], &mut pending, &mut last_blank);
    } else if wrote_at_end && !body.is_empty() && !body.ends_with('\n') {
        // The file had no final newline: neither has the result.
        let cut = out.len() - nl.len();
        out.truncate(cut);
    }
    out
}

/// What a reference item is known by in a file.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ItemKey {
    /// A key of the table: present as a real key or a commented line.
    Key(String),
    /// A commented example block, by its first commented header (such as
    /// `[[notify.rule]]`): present when a line of the file starts with it,
    /// commented or not.
    Header(String),
    /// A paragraph of comments, by its first line: present when the file
    /// holds that line.
    Prose(String),
}

/// A run of reference lines added as one: the comment lines that describe
/// a key and the key's commented line (with the lines a list or table
/// value runs on to), a commented example block, or a paragraph.
#[derive(Clone, Debug)]
struct RefItem<'r> {
    key: ItemKey,
    lines: Vec<&'r str>,
    /// A blank line stood before it in the reference.
    blank_before: bool,
}

impl<'r> RefItem<'r> {
    fn emit(&self, block: &mut Vec<Out<'r>>) {
        if self.blank_before {
            block.push(Out::Blank);
        }
        block.extend(self.lines.iter().copied().map(Out::Text));
    }
}

/// A `[table]` of the reference and what it holds.
#[derive(Clone, Debug)]
struct RefTable<'r> {
    path: Vec<String>,
    header: &'r str,
    /// The comment and blank lines after the header, trailing blank lines
    /// left out.
    body: Vec<&'r str>,
    items: Vec<RefItem<'r>>,
}

/// The reference config file, as fill-in reads it. Only its comment lines,
/// blank lines and `[table]` header lines are ever copied; any other line
/// (a value, an `[[array]]` header and what follows it) is passed over.
#[derive(Clone, Debug, Default)]
struct Reference<'r> {
    /// The comment lines it starts with.
    head: Vec<&'r str>,
    /// The items before the first table.
    top: Vec<RefItem<'r>>,
    /// Its tables, the first of each path only.
    tables: Vec<RefTable<'r>>,
}

impl<'r> Reference<'r> {
    fn parse(text: &'r str) -> Self {
        let text = text.strip_prefix(BOM).unwrap_or(text);
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0;
        let mut head = Vec::new();
        while i < lines.len() && is_comment(lines[i]) {
            head.push(lines[i]);
            i += 1;
        }
        let mut top: Vec<&str> = Vec::new();
        let mut tables: Vec<(Vec<String>, &str, Vec<&str>)> = Vec::new();
        let mut in_array = false;
        for &line in &lines[i..] {
            if let Some(path) = real_header(line) {
                in_array = false;
                tables.push((path, line, Vec::new()));
                continue;
            }
            if line.trim_start_matches([' ', '\t']).starts_with("[[") {
                in_array = true;
                continue;
            }
            if in_array || !(is_blank(line) || is_comment(line)) {
                continue;
            }
            match tables.last_mut() {
                Some((_, _, body)) => body.push(line),
                None => top.push(line),
            }
        }
        let mut out = Self {
            head,
            top: items(&top),
            tables: Vec::new(),
        };
        for (path, header, mut body) in tables {
            if out.tables.iter().any(|t| t.path == path) {
                continue;
            }
            while body.last().is_some_and(|l| is_blank(l)) {
                body.pop();
            }
            let items = items(&body);
            out.tables.push(RefTable {
                path,
                header,
                body,
                items,
            });
        }
        out
    }
}

/// Cuts a region of reference lines (comments and blank lines) into items.
fn items<'r>(lines: &[&'r str]) -> Vec<RefItem<'r>> {
    struct Cut<'a> {
        out: Vec<RefItem<'a>>,
        cur: Vec<&'a str>,
        blank_before: bool,
        block: Option<String>,
        /// Brackets the last key's value left open: its next lines belong
        /// to it.
        depth: i64,
    }
    impl Cut<'_> {
        fn flush(&mut self) {
            let block = self.block.take();
            if self.cur.is_empty() {
                return;
            }
            let lines = std::mem::take(&mut self.cur);
            let key = match block {
                Some(h) => ItemKey::Header(h),
                None => ItemKey::Prose(lines[0].trim_end().to_owned()),
            };
            self.out.push(RefItem {
                key,
                lines,
                blank_before: self.blank_before,
            });
            self.blank_before = false;
        }
    }
    let mut c = Cut {
        out: Vec::new(),
        cur: Vec::new(),
        blank_before: false,
        block: None,
        depth: 0,
    };
    for &line in lines {
        if is_blank(line) {
            c.flush();
            c.depth = 0;
            c.blank_before = true;
            continue;
        }
        // A commented key line starts a key of its own even where the
        // value above it left a bracket open (as in a file: `FileMap::scan`).
        if c.depth > 0 && commented_key(line).is_none() {
            if let Some(last) = c.out.last_mut() {
                last.lines.push(line);
            }
            c.depth = (c.depth + bracket_depth(comment_text(line))).max(0);
            continue;
        }
        if c.block.is_some() {
            c.cur.push(line);
            continue;
        }
        if let Some(h) = commented_header(line) {
            c.block = Some(h.to_owned());
            c.cur.push(line);
            continue;
        }
        if let Some((key, value)) = commented_key(line) {
            c.cur.push(line);
            let lines = std::mem::take(&mut c.cur);
            c.out.push(RefItem {
                key: ItemKey::Key(key),
                lines,
                blank_before: c.blank_before,
            });
            c.blank_before = false;
            c.depth = bracket_depth(value).max(0);
            continue;
        }
        c.cur.push(line);
    }
    c.flush();
    c.out
}

/// Where a table of the reference is in a file.
enum Place<'d> {
    /// Not there, or only implied by tables under it: a header may be
    /// added.
    Absent,
    /// Under its own `[header]`.
    Header(&'d ETable),
    /// Defined in a way a header would clash with (dotted keys, inline,
    /// an array of tables, a value).
    Elsewhere,
}

fn place<'d>(root: &'d ETable, path: &[String]) -> Place<'d> {
    let mut t = root;
    for seg in path {
        match t.get(seg) {
            None | Some(Item::None) => return Place::Absent,
            Some(Item::Table(sub)) => t = sub,
            Some(_) => return Place::Elsewhere,
        }
    }
    if is_header(t) {
        if t.span().is_some() {
            Place::Header(t)
        } else {
            Place::Elsewhere
        }
    } else if t.is_dotted() {
        Place::Elsewhere
    } else {
        Place::Absent
    }
}

/// What a region of the file holds, for fill-in.
struct Scan {
    /// The keys of its commented key lines.
    commented: std::collections::BTreeSet<String>,
    /// Just past its last commented key line (and the lines its value runs
    /// on to).
    last_end: Option<usize>,
}

/// The lines of the file, with what fill-in needs to know about them.
struct FileMap<'a> {
    body: &'a str,
    /// Starts of every header (`[t]` and `[[t]]`), in order.
    headers: Vec<usize>,
    /// The values that run over several lines, merged, in order: a line
    /// that starts inside one is part of a value, not a line of its own.
    multi: Vec<Range<usize>>,
    /// Every line, without its line ending and trailing white space.
    lines: std::collections::HashSet<&'a str>,
    /// Every line without the `#` characters and white space it starts
    /// with.
    stripped: Vec<&'a str>,
}

impl<'a> FileMap<'a> {
    fn new(doc: &Document<&str>, body: &'a str) -> Self {
        let mut headers = Vec::new();
        header_starts(doc.as_table(), &mut headers);
        headers.sort_unstable();
        let mut spans = Vec::new();
        value_spans(doc.as_table(), &mut spans);
        spans.retain(|r| body.get(r.clone()).is_some_and(|v| v.contains('\n')));
        spans.sort_by_key(|r| r.start);
        let mut multi: Vec<Range<usize>> = Vec::new();
        for r in spans {
            match multi.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => multi.push(r),
            }
        }
        let mut lines = std::collections::HashSet::new();
        let mut stripped = Vec::new();
        for line in body.lines() {
            lines.insert(line.trim_end());
            stripped.push(
                line.trim_start_matches([' ', '\t'])
                    .trim_start_matches('#')
                    .trim_start_matches([' ', '\t']),
            );
        }
        Self {
            body,
            headers,
            multi,
            lines,
            stripped,
        }
    }

    /// Whether the line that starts at `pos` lies inside a value.
    fn in_value(&self, pos: usize) -> bool {
        let i = self.multi.partition_point(|r| r.start < pos);
        i > 0 && pos < self.multi[i - 1].end
    }

    /// Whether the file holds `line` (trailing white space aside).
    fn has_line(&self, line: &str) -> bool {
        self.lines.contains(line.trim_end())
    }

    fn has_item(
        &self,
        item: &RefItem<'_>,
        table: &ETable,
        commented: &std::collections::BTreeSet<String>,
    ) -> bool {
        match &item.key {
            ItemKey::Key(k) => table.contains_key(k) || commented.contains(k),
            ItemKey::Header(h) => self.stripped.iter().any(|l| l.starts_with(h.as_str())),
            ItemKey::Prose(first) => self.has_line(first),
        }
    }

    /// The commented keys of the lines from `start` to `end` (line
    /// starts), leaving out lines inside values.
    fn scan(&self, start: usize, end: usize) -> Scan {
        let mut scan = Scan {
            commented: std::collections::BTreeSet::new(),
            last_end: None,
        };
        let mut depth = 0i64;
        let mut pos = start;
        while pos < end {
            let next = line_end(self.body, pos);
            let line = &self.body[pos..next];
            let content = line.trim_end_matches(['\n', '\r']);
            if self.in_value(pos) {
                depth = 0;
            } else if let Some((key, value)) = commented_key(content) {
                // Also where the commented value above left a bracket
                // open: a commented key line is never read as the rest of
                // that value. A value that is never closed would take
                // every comment line after it, the keys fill-in adds
                // there included, and the next fill-in would add them
                // again.
                scan.commented.insert(key);
                scan.last_end = Some(next);
                depth = bracket_depth(value).max(0);
            } else if depth > 0 && is_comment(content) {
                depth = (depth + bracket_depth(comment_text(content))).max(0);
                scan.last_end = Some(next);
            } else {
                depth = 0;
            }
            if next <= pos {
                break;
            }
            pos = next;
        }
        scan
    }

    /// The start of the comment lines directly above the header line that
    /// starts at `header` (blank lines end them), or `header`.
    fn comments_above(&self, header: usize) -> usize {
        let mut at = header;
        while at > 0 {
            let prev = line_start(self.body, at - 1);
            if !self.in_value(prev) && is_comment(&self.body[prev..at]) {
                at = prev;
            } else {
                break;
            }
        }
        at
    }
}

/// Spans of every value of `t` and the tables in it.
fn value_spans(t: &ETable, out: &mut Vec<Range<usize>>) {
    for (_, item) in t.iter() {
        match item {
            Item::Value(v) => out.extend(v.span()),
            Item::Table(sub) => value_spans(sub, out),
            Item::ArrayOfTables(a) => {
                for sub in a.iter() {
                    value_spans(sub, out);
                }
            }
            Item::None => {}
        }
    }
}

fn is_comment(line: &str) -> bool {
    line.trim_start_matches([' ', '\t']).starts_with('#')
}

/// The text after the first `#` of a comment line.
fn comment_text(line: &str) -> &str {
    line.find('#').map_or("", |i| &line[i + 1..])
}

/// The path of a `[table]` header line (white space and a comment allowed
/// around it); `None` for any other line, `[[array]]` headers included.
fn real_header(line: &str) -> Option<Vec<String>> {
    let rest = line.trim_start_matches([' ', '\t']).strip_prefix('[')?;
    if rest.starts_with('[') {
        return None;
    }
    let (path, rest) = dotted_key(rest)?;
    let rest = rest.strip_prefix(']')?.trim_start_matches([' ', '\t']);
    let rest = rest.trim_end_matches(['\r', '\n']);
    (rest.is_empty() || rest.starts_with('#')).then_some(path)
}

/// The bracketed text of a commented header line (`# [table]`,
/// `# [[array]]`); `None` for any other line.
fn commented_header(line: &str) -> Option<&str> {
    let body = line.trim_start_matches([' ', '\t']).strip_prefix('#')?;
    let t = body.trim_matches([' ', '\t', '\r', '\n']);
    (t.starts_with('[') && t.ends_with(']')).then_some(t)
}

/// The key of a commented key line (`# key = value`, also `#key=value`;
/// of a dotted key its first part, the key of the table) and the text
/// after its `=`; `None` for any other line.
fn commented_key(line: &str) -> Option<(String, &str)> {
    let body = line.trim_start_matches([' ', '\t']).strip_prefix('#')?;
    let (path, rest) = dotted_key(body)?;
    let rest = rest.strip_prefix('=')?;
    Some((path.into_iter().next()?, rest))
}

/// A dotted key at the start of `s` (white space around it and its dots
/// allowed), and the text after it with its leading white space removed.
fn dotted_key(s: &str) -> Option<(Vec<String>, &str)> {
    let mut path = Vec::new();
    let mut rest = s.trim_start_matches([' ', '\t']);
    loop {
        let (k, r) = simple_key(rest)?;
        path.push(k);
        let r = r.trim_start_matches([' ', '\t']);
        match r.strip_prefix('.') {
            Some(r) => rest = r.trim_start_matches([' ', '\t']),
            None => return Some((path, r)),
        }
    }
}

/// One key at the start of `s`: bare, a basic string or a literal string;
/// and the text after it.
fn simple_key(s: &str) -> Option<(String, &str)> {
    let bare = s
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
        .count();
    if bare > 0 {
        return Some((s[..bare].to_owned(), &s[bare..]));
    }
    if let Some(r) = s.strip_prefix('\'') {
        let end = r.find('\'')?;
        let key = &r[..end];
        if key.contains(['\n', '\r']) {
            return None;
        }
        return Some((key.to_owned(), &r[end + 1..]));
    }
    let r = s.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = r.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((out, &r[i + 1..])),
            '\\' => {
                let (_, e) = chars.next()?;
                match e {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'b' => out.push('\u{8}'),
                    't' => out.push('\t'),
                    'n' => out.push('\n'),
                    'f' => out.push('\u{c}'),
                    'r' => out.push('\r'),
                    'u' | 'U' => {
                        let n = if e == 'u' { 4 } else { 8 };
                        let mut v: u32 = 0;
                        for _ in 0..n {
                            let (_, h) = chars.next()?;
                            v = v.checked_mul(16)?.checked_add(h.to_digit(16)?)?;
                        }
                        out.push(char::from_u32(v)?);
                    }
                    _ => return None,
                }
            }
            '\t' => out.push('\t'),
            c if c.is_control() => return None,
            c => out.push(c),
        }
    }
    None
}

/// Brackets (`[`, `{`) a line of TOML value text opens, less those it
/// closes, outside strings and before a comment.
fn bracket_depth(s: &str) -> i64 {
    let mut depth = 0i64;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in s.chars() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if q == '"' && c == '\\' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                '#' => break,
                _ => {}
            },
        }
    }
    depth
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

    /// A reference in the shape of the real one: an opening block, keys
    /// before the first table, tables with described keys, a commented
    /// example block and key bindings.
    const REF: &str = "# Head line one.\n# Head line two.\n\n# Schema version.\n# version = 1\n\n\
        # Colour theme.\n# theme = \"crab-crimson\"\n\n[window]\n# Initial size.\n# columns = 80\n\
        # rows = 24\n# Style.\n# style = \"solid\"\n# Blur.\n# blur = false\n\n[cursor]\n# Shape.\n\
        # shape = \"block\"\n\n[status_bar]\n# Commands.\n# command = []\n\
        # [[status_bar.command]]\n# name = \"branch\"\n# argv = [\"git\"]\n\n[keybinds]\n\
        # Every key.\n# \"ctrl+shift+c\" = \"copy\"\n# \"ctrl+shift+v\" = \"paste\"\n";

    fn config_of(text: &str) -> Config {
        crate::parse_str(text, Layer::User)
            .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
            .config
    }

    /// Whether every byte of `a` is in `b`, in order.
    fn kept_in(a: &str, b: &str) -> bool {
        let mut it = b.bytes();
        a.bytes().all(|x| it.any(|y| y == x))
    }

    /// The properties every fill-in has, and that the file needed no
    /// last-minute refusal: it was right by construction.
    fn filled(text: &str) -> String {
        let out = fill_in(text, REF);
        assert_eq!(fill_in_unchecked(text, REF).as_deref(), Some(out.as_str()));
        assert_eq!(fill_in(&out, REF), out, "a second fill-in changed:\n{out}");
        assert!(kept_in(text, &out), "a byte of the file is gone:\n{out}");
        assert!(loads_alike(text, &out), "{out}");
        out
    }

    /// Broken, this shows a person's own lines changed, moved apart or
    /// dropped, a key they set added again as a comment, a table they have
    /// added twice, or the missing ones not added where a person looks for
    /// them (under their table, as real headers at the end).
    #[test]
    fn a_six_line_file_gets_what_it_lacks() {
        let text = "theme = \"abyssal\"\n\n[window]\nstyle = \"glass\"\nblur = false\n";
        let out = filled(text);
        assert_eq!(
            out,
            "# Head line one.\n# Head line two.\n\ntheme = \"abyssal\"\n\n# Schema version.\n\
             # version = 1\n\n[window]\nstyle = \"glass\"\nblur = false\n# Initial size.\n\
             # columns = 80\n# rows = 24\n\n[cursor]\n# Shape.\n# shape = \"block\"\n\n\
             [status_bar]\n# Commands.\n# command = []\n# [[status_bar.command]]\n\
             # name = \"branch\"\n# argv = [\"git\"]\n\n[keybinds]\n# Every key.\n\
             # \"ctrl+shift+c\" = \"copy\"\n# \"ctrl+shift+v\" = \"paste\"\n"
        );
        assert_eq!(config_of(&out), config_of(text));
        // An empty file gets everything, and loads as one.
        let out = filled("");
        assert!(out.starts_with("# Head line one.\n"), "{out}");
        assert!(out.contains("\n[keybinds]\n"), "{out}");
        assert_eq!(config_of(&out), Config::default());
    }

    /// Broken, this shows a file that grows each time it is filled in: a
    /// commented value that opens a bracket and never closes it took the
    /// comment lines after it for its own, the keys added there included,
    /// so each fill-in added them again. Found by the `fill_in` fuzz
    /// target (`fuzz/regressions/fill_in`).
    #[test]
    fn a_commented_value_never_closed_does_not_take_the_keys_after_it() {
        let text = "[window]\n# columns = [80,\n#   \"more = 1\n";
        let out = filled(text);
        assert_eq!(out.matches("# rows = 24\n").count(), 1, "{out}");
        assert_eq!(out.matches("# style = \"solid\"\n").count(), 1, "{out}");
        assert!(!out.contains("# columns = 80"), "{out}");
        // The same with the key that is never closed last in the file,
        // without a line ending.
        let out = filled("[cursor]\n# shape = [\"block\"");
        assert_eq!(out.matches("\n[window]\n").count(), 1, "{out}");
        // In a reference, the key after such a value is a key of its own.
        let reference = "[window]\n# columns = [80,\n# rows = 24\n";
        let once = fill_in("[window]\n", reference);
        assert_eq!(once, "[window]\n# columns = [80,\n# rows = 24\n");
        assert_eq!(fill_in(&once, reference), once);
        assert_eq!(
            fill_in("[window]\n# rows = 30\n", reference),
            "[window]\n# rows = 30\n# columns = [80,\n"
        );
        // And where keys are dropped from a text, the comment above a
        // dropped key goes with it there too.
        assert_eq!(
            without_keys(
                "[window]\n# columns = [80,\n# rows = 24\n# Blur.\nblur = true\n",
                |k| k == "window.blur"
            ),
            "[window]\n# columns = [80,\n# rows = 24\n"
        );
    }

    /// Broken, this shows a key the person keeps as a comment added again,
    /// a commented header taken for a real one (so a line uncommented under
    /// it lands in the wrong table), or a binding of theirs doubled.
    #[test]
    fn what_counts_as_there() {
        // A commented key line counts; the rest of the table is added.
        let out = filled("[window]\n# columns = 100\n");
        assert!(!out.contains("# columns = 80"), "{out}");
        assert!(out.contains("# columns = 100\n# rows = 24\n"), "{out}");
        // A commented header does not: the real one is added once, at the
        // end, with all of its lines.
        let out = filled("# [window]\n# columns = 100\n");
        assert_eq!(out.matches("\n[window]\n").count(), 1, "{out}");
        assert!(
            out.contains("\n[window]\n# Initial size.\n# columns = 80\n"),
            "{out}"
        );
        assert!(out.starts_with("# Head line one."), "{out}");
        // A binding of the person's own: the other default is added.
        let out = filled("[keybinds]\n\"ctrl+shift+c\" = \"paste\"\n");
        assert!(!out.contains("# \"ctrl+shift+c\""), "{out}");
        // Its describing line went with the key the person set.
        assert!(
            out.contains("\"ctrl+shift+c\" = \"paste\"\n# \"ctrl+shift+v\" = \"paste\"\n"),
            "{out}"
        );
        // A commented example block counts once its header is there.
        let out = filled("[status_bar]\n# [[status_bar.command]]\n");
        assert!(!out.contains("# name = \"branch\""), "{out}");
        assert!(out.contains("# command = []"), "{out}");
    }

    /// Broken, this shows a table header added where the file defines the
    /// table in another way (which would make the file fail to load), or a
    /// table implied by one under it left without its keys.
    #[test]
    fn tables_written_another_way() {
        // Dotted keys at the top: no [window] header could follow.
        let out = filled("window.style = \"glass\"\n");
        assert!(!out.contains("\n[window]"), "{out}");
        assert!(out.contains("\n[cursor]\n"), "{out}");
        // Inline: the same.
        let out = filled("window = { style = \"glass\" }\n");
        assert!(!out.contains("\n[window]"), "{out}");
        // Implied by a table under it: its header is added.
        let out = filled("[window.x]\n");
        assert!(out.contains("\n[window]\n# Initial size."), "{out}");
        // Implied by an array of tables under it: the same.
        let out = filled("[[status_bar.command]]\nname = \"w\"\nargv = [\"date\"]\n");
        assert!(out.contains("\n[status_bar]\n# Commands."), "{out}");
    }

    /// Broken, this shows lines added inside a multi-line string (changing
    /// its value), or text inside one taken for a key or a table.
    #[test]
    fn text_inside_a_value_is_not_a_line_of_the_file() {
        let text = "note = \"\"\"\n# version = 1\n[cursor]\n\"\"\"\n";
        let out = filled(text);
        assert!(out.contains(text), "{out}");
        assert_eq!(out.matches("# version = 1").count(), 2, "{out}");
        assert_eq!(out.matches("\n[cursor]\n# Shape.").count(), 1, "{out}");
        // A comment inside a list is not a commented key of the table.
        let text = "[window]\nextra = [\n  # rows = 3\n  1,\n]\n";
        let out = filled(text);
        assert!(out.contains(text), "{out}");
        assert!(
            out.contains("]\n# Initial size.\n# columns = 80\n# rows = 24\n"),
            "{out}"
        );
    }

    /// Broken, this shows a file's line endings, byte order mark or missing
    /// final newline changed, or a file that does not parse rewritten.
    #[test]
    fn the_file_keeps_its_form() {
        let out = filled("[window]\r\nstyle = \"glass\"\r\n");
        assert!(!out.replace("\r\n", "").contains('\n'), "{out:?}");
        let out = filled("[window]\nstyle = \"glass\"");
        assert!(!out.ends_with('\n'), "{out:?}");
        assert!(
            out.contains("[window]\nstyle = \"glass\"\n# Initial size."),
            "{out:?}"
        );
        let out = filled("\u{feff}[cursor]\n");
        assert!(out.starts_with("\u{feff}# Head line one.\n"), "{out:?}");
        for broken in [
            "[window\n",
            "a = \n",
            "[cursor]\nshape = \"block\"\nshape = \"bar\"\n",
        ] {
            assert_eq!(fill_in(broken, REF), broken);
        }
        // A file that parses but is refused is filled in all the same,
        // and refused with the same words.
        let refused = "[cursor]\nshape = 7\n";
        let out = fill_in(refused, REF);
        assert_ne!(out, refused);
        assert!(loads_alike(refused, &out));
    }

    /// Broken, this shows the reference losing a line a person uncomments
    /// (its tables not real headers), or a value of the example left in
    /// force.
    #[test]
    fn commented_out_keeps_headers_and_comments() {
        let text = "a = 1\n\n# note\n[font]\nsize = 12.0  # big\n[[x]]\n  b = [\n";
        assert_eq!(
            commented_out(text),
            "# a = 1\n\n# note\n[font]\n# size = 12.0  # big\n# [[x]]\n#   b = [\n"
        );
        let r = commented_out(crate::EXAMPLE_CONFIG);
        assert_eq!(config_of(&r), Config::default());
        assert!(r.contains("\n[font]\n"));
    }

    /// Broken, this shows the lines fill-in reads wrongly: a key's name, a
    /// quoted chord, a header path or the brackets a value leaves open.
    #[test]
    fn line_readers() {
        assert_eq!(
            commented_key("# size = 1").map(|(k, _)| k),
            Some("size".into())
        );
        assert_eq!(
            commented_key("#size=1").map(|(k, _)| k),
            Some("size".into())
        );
        assert_eq!(
            commented_key("# \"ctrl+\\\"\" = \"x\"").map(|(k, _)| k),
            Some("ctrl+\"".into())
        );
        assert_eq!(
            commented_key("# when.any = []").map(|(k, _)| k),
            Some("when".into())
        );
        assert_eq!(
            commented_key("# 'a b' = 1").map(|(k, _)| k),
            Some("a b".into())
        );
        assert_eq!(commented_key("# Modifiers: ctrl"), None);
        assert_eq!(commented_key("size = 1"), None);
        assert_eq!(
            commented_header("# [[notify.rule]]"),
            Some("[[notify.rule]]")
        );
        assert_eq!(
            commented_header("# [profile] tables, one per profile"),
            None
        );
        assert_eq!(
            real_header("[session.host.\"prod 1\"] # x"),
            Some(vec!["session".into(), "host".into(), "prod 1".into()])
        );
        assert_eq!(real_header("[[a]]"), None);
        assert_eq!(real_header("[a] b"), None);
        assert_eq!(bracket_depth(" [\"#1\", \"]\",  # ]"), 1);
        assert_eq!(bracket_depth(" { a = [1] }"), 0);
    }

    /// A folder of this test's own under the system's temporary folder.
    fn scratch(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("fillin-{name}-{}-{nanos}", std::process::id()))
    }

    /// Broken, this shows the file a person opens not made, made holding
    /// something else than the reference, filled in twice, a file that
    /// does not load rewritten, or a link written through.
    #[test]
    fn fill_in_file_makes_fills_and_leaves_alone() {
        let dir = scratch("file");
        let path = dir.join("nested").join("config.toml");
        assert_eq!(fill_in_file(&path, REF).unwrap(), Filled::Created);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), REF);
        assert_eq!(fill_in_file(&path, REF).unwrap(), Filled::Unchanged);
        std::fs::write(&path, "[cursor]\nshape = \"bar\"\n").unwrap();
        assert_eq!(fill_in_file(&path, REF).unwrap(), Filled::FilledIn);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, fill_in("[cursor]\nshape = \"bar\"\n", REF));
        assert_eq!(fill_in_file(&path, REF).unwrap(), Filled::Unchanged);
        // A file that does not load is left for the person to mend.
        std::fs::write(&path, "[cursor]\nshape = 7\n").unwrap();
        assert_eq!(fill_in_file(&path, REF).unwrap(), Filled::Unchanged);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[cursor]\nshape = 7\n"
        );
        #[cfg(unix)]
        {
            let link = dir.join("link.toml");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(matches!(
                fill_in_file(&link, REF),
                Err(EditError::NotRegularFile(_))
            ));
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "[cursor]\nshape = 7\n"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Broken, this shows the settings window's first save making a file
    /// that holds only the changed line (the reference never arrives), an
    /// existing file saved without what it lacks, or a save that changes
    /// nothing creating a file.
    #[test]
    fn the_settings_save_fills_in() {
        let dir = scratch("save");
        let path = dir.join("config.toml");
        let stamp = write_user_file_filled(&path, None, &[Edit::unset("font.size")], REF).unwrap();
        assert_eq!(stamp, FileStamp::of(b""));
        assert!(!path.exists());
        write_user_file_filled(&path, None, &[Edit::set("cursor.shape", "bar")], REF).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Head line one.\n"), "{text}");
        assert!(text.contains("[cursor]\nshape = \"bar\"\n"), "{text}");
        assert_eq!(config_of(&text), config_of("[cursor]\nshape = \"bar\"\n"));
        std::fs::write(&path, "[window]\nblur = true\n").unwrap();
        let read = read_config_file(&path).unwrap();
        write_user_file_filled(
            &path,
            read.stamp,
            &[Edit::set("window.style", "glass")],
            REF,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[window]\nblur = true\nstyle = \"glass\"\n"),
            "{text}"
        );
        assert!(text.contains("# columns = 80"), "{text}");
        assert!(text.contains("\n[keybinds]\n"), "{text}");
        assert_eq!(fill_in(&text, REF), text);
        let _ = std::fs::remove_dir_all(&dir);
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
