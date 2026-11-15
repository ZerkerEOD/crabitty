//! Sources, layering, parsing and validation.

use std::ffi::OsString;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::validate::{Located, walk_document};
use crate::{Config, SCHEMA_VERSION};

/// A config layer, lowest precedence first (spec 5.4). Phase 2 loads
/// `Defaults`, `System`, `User` and `CommandLine`; Phase 3 adds `Profile`
/// (per shell, host or directory) and `Session` between `User` and
/// `CommandLine` without changing this order.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Layer {
    /// Built-in defaults ([`Config::default`]).
    Defaults,
    /// `/etc/xdg/<dir>/config.toml` (first entry of `XDG_CONFIG_DIRS`);
    /// Windows `%PROGRAMDATA%\<dir>\config.toml`.
    System,
    /// `$XDG_CONFIG_HOME/<dir>/config.toml` (else `~/.config/...`);
    /// Windows `%APPDATA%\<dir>\config.toml`. Or the `--config` path.
    User,
    /// A named profile (Phase 3).
    Profile(String),
    /// Session overrides (Phase 3).
    Session,
    /// `-o key=value` options from the command line.
    CommandLine,
}

/// Where the layers come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sources {
    /// System file, if it exists.
    pub system: Option<PathBuf>,
    /// User file (it need not exist yet; the watcher watches its
    /// directory).
    pub user: Option<PathBuf>,
    /// `key.path=value` overrides, value in TOML syntax.
    pub overrides: Vec<String>,
}

/// The config file's name inside the config directory.
const FILE_NAME: &str = "config.toml";

impl Sources {
    /// The platform's default locations for the directory named by
    /// `hermitty_brand::DIR_NAME`, plus `explicit_user` (`--config`) when
    /// given, which replaces the user file. Reads environment variables
    /// only; no file system access.
    ///
    /// The user file is, first match wins: `explicit_user`; the
    /// `<ENV_PREFIX>_CONFIG` environment variable (when set and not
    /// empty); the platform location. Relative values of the XDG
    /// variables are ignored, as the XDG Base Directory specification
    /// requires.
    pub fn platform_default(explicit_user: Option<PathBuf>) -> Self {
        platform_sources(explicit_user, cfg!(windows), &|name| std::env::var_os(name))
    }

    /// The directories the watcher watches (each existing parent of a
    /// source file; editors replace files by rename, so files are not
    /// watched directly).
    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for file in self.files() {
            if let Some(parent) = file.parent().filter(|p| p.is_dir())
                && !dirs.iter().any(|d| d == parent)
            {
                dirs.push(parent.to_path_buf());
            }
        }
        dirs
    }

    /// The configured files, system first.
    pub(crate) fn files(&self) -> impl Iterator<Item = &Path> {
        self.system
            .iter()
            .chain(self.user.iter())
            .map(PathBuf::as_path)
    }
}

/// [`Sources::platform_default`] with the environment and platform passed
/// in, so both platforms are testable everywhere.
pub(crate) fn platform_sources(
    explicit_user: Option<PathBuf>,
    windows: bool,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Sources {
    let dir = hermitty_brand::DIR_NAME;
    let var = |name: &str| env(name).filter(|v| !v.is_empty());
    let absolute = |name: &str| {
        var(name)
            .map(PathBuf::from)
            .filter(|p| is_absolute(p, windows))
    };
    let config_file = |base: PathBuf| base.join(dir).join(FILE_NAME);

    let env_override = var(&format!("{}_CONFIG", hermitty_brand::ENV_PREFIX)).map(PathBuf::from);
    let (platform_user, system) = if windows {
        (
            absolute("APPDATA").map(config_file),
            absolute("PROGRAMDATA").map(config_file),
        )
    } else {
        let user = absolute("XDG_CONFIG_HOME")
            .or_else(|| absolute("HOME").map(|h| h.join(".config")))
            .map(config_file);
        let system_base = var("XDG_CONFIG_DIRS")
            .and_then(|v| {
                v.to_string_lossy()
                    .split(':')
                    .map(PathBuf::from)
                    .find(|p| is_absolute(p, false))
            })
            .unwrap_or_else(|| PathBuf::from("/etc/xdg"));
        (user, Some(config_file(system_base)))
    };
    Sources {
        system,
        user: explicit_user.or(env_override).or(platform_user),
        overrides: Vec::new(),
    }
}

/// `Path::is_absolute` for the platform under test, not the host.
fn is_absolute(p: &Path, windows: bool) -> bool {
    if !windows {
        return p.to_string_lossy().starts_with('/');
    }
    let s = p.to_string_lossy();
    let b = s.as_bytes();
    // `C:\...`, `C:/...` or a UNC path `\\server\share`.
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || s.starts_with("\\\\")
}

/// Error or warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Severity {
    /// The file was rejected; the previous snapshot stays in force.
    Error,
    /// Applied, but something was ignored (an unknown key).
    Warning,
}

/// A located message (spec 5.4: "a non-blocking error with line and
/// column").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// Error or warning.
    pub severity: Severity,
    /// Which layer.
    pub layer: Layer,
    /// The file, for file layers.
    pub file: Option<PathBuf>,
    /// 1-based line; 0 when unknown.
    pub line: u32,
    /// 1-based column in characters; 0 when unknown.
    pub column: u32,
    /// Human-readable message.
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(file) = &self.file {
            write!(f, "{}:", file.display())?;
        }
        if self.line > 0 {
            write!(f, "{}:{}:", self.line, self.column)?;
        }
        write!(f, " {}", self.message)
    }
}

/// A successful load.
#[derive(Clone, Debug, PartialEq)]
pub struct Loaded {
    /// The resolved configuration.
    pub config: Config,
    /// Warnings (unknown keys, deprecated values).
    pub warnings: Vec<Diagnostic>,
}

/// A rejected load: at least one [`Severity::Error`].
#[derive(Clone, Debug, PartialEq)]
pub struct Rejected {
    /// Every diagnostic found, errors first.
    pub diagnostics: Vec<Diagnostic>,
}

/// Largest config file read (renderer spec section 11.3).
pub(crate) const MAX_FILE_BYTES: u64 = 1 << 20;

/// Largest `-o` override, in bytes.
const MAX_OVERRIDE_BYTES: usize = 64 * 1024;

/// Loads, merges and validates every layer.
///
/// Rules (renderer spec section 11.3):
/// - A missing file is not an error. An unreadable file is.
/// - Tables merge key by key; arrays and scalar values replace.
/// - Unknown keys are warnings, so a newer config works with an older
///   build. Wrong types, out-of-range values and unparsable TOML are
///   errors, and any error rejects the whole load (all or nothing).
/// - Files are read with a size cap of 1 MiB (config is attacker-reachable
///   through dotfile repositories).
pub fn load(sources: &Sources) -> Result<Loaded, Rejected> {
    let mut diags = Vec::new();
    let mut merged = toml::Table::new();
    let files = [
        (Layer::System, sources.system.as_deref()),
        (Layer::User, sources.user.as_deref()),
    ];
    for (layer, path) in files {
        let Some(path) = path else { continue };
        match read_capped(path) {
            Ok(None) => {}
            Ok(Some(bytes)) => {
                let mut sink = Sink::new(layer, Some(path), &mut diags);
                if let Some(table) = parse_bytes(&bytes, &mut sink) {
                    merge(&mut merged, table);
                }
            }
            Err(message) => diags.push(Diagnostic {
                severity: Severity::Error,
                layer,
                file: Some(path.to_path_buf()),
                line: 0,
                column: 0,
                message,
            }),
        }
    }
    for text in &sources.overrides {
        let mut sink = Sink::new(Layer::CommandLine, None, &mut diags);
        sink.prefix = format!("in `-o {}`: ", clip(text, 80));
        if let Some(table) = parse_override(text, &mut sink) {
            merge(&mut merged, table);
        }
    }
    finish(merged, diags)
}

/// Parses one TOML document as a full layer, for tests and for the
/// settings screen (Phase 3).
pub fn parse_str(text: &str, layer: Layer) -> Result<Loaded, Rejected> {
    let mut diags = Vec::new();
    let mut sink = Sink::new(layer, None, &mut diags);
    let table = parse_text(text, &mut sink).unwrap_or_default();
    finish(table, diags)
}

/// Resolves the merged layers over the defaults.
fn finish(merged: toml::Table, mut diags: Vec<Diagnostic>) -> Result<Loaded, Rejected> {
    // Errors first; otherwise layer order, then position (stable sort).
    diags.sort_by_key(|d| d.severity != Severity::Error);
    if diags.iter().any(|d| d.severity == Severity::Error) {
        return Err(Rejected { diagnostics: diags });
    }
    match Config::deserialize(toml::Value::Table(merged)) {
        Ok(mut config) => {
            config.version = SCHEMA_VERSION;
            Ok(Loaded {
                config,
                warnings: diags,
            })
        }
        // Unreachable when the validator and the model agree; reported
        // rather than trusted.
        Err(e) => {
            diags.insert(
                0,
                Diagnostic {
                    severity: Severity::Error,
                    layer: Layer::Defaults,
                    file: None,
                    line: 0,
                    column: 0,
                    message: format!("internal error resolving the configuration: {e}"),
                },
            );
            Err(Rejected { diagnostics: diags })
        }
    }
}

/// Most diagnostics kept per layer; a hostile file could otherwise produce
/// one per key (and each costs a line and column computation).
const MAX_DIAGNOSTICS: usize = 100;

/// Collects the diagnostics of one layer, turning byte spans into lines and
/// columns.
pub(crate) struct Sink<'a> {
    layer: Layer,
    file: Option<&'a Path>,
    prefix: String,
    out: &'a mut Vec<Diagnostic>,
    /// Index of this layer's first diagnostic in `out`.
    start: usize,
    /// Whether this layer has an error (kept or suppressed).
    any_error: bool,
    /// Diagnostics dropped over [`MAX_DIAGNOSTICS`].
    suppressed: usize,
}

impl<'a> Sink<'a> {
    pub(crate) fn new(layer: Layer, file: Option<&'a Path>, out: &'a mut Vec<Diagnostic>) -> Self {
        let start = out.len();
        Self {
            layer,
            file,
            prefix: String::new(),
            out,
            start,
            any_error: false,
            suppressed: 0,
        }
    }

    fn report(&mut self, severity: Severity, text: &str, at: Located, message: String) {
        self.any_error |= severity == Severity::Error;
        if self.out.len() - self.start >= MAX_DIAGNOSTICS {
            self.suppressed += 1;
            return;
        }
        let (line, column) = match at {
            Located::Offset(offset) => line_col(text, offset),
            Located::LineCol(l, c) => (l, c),
            Located::Unknown => (0, 0),
        };
        self.out.push(Diagnostic {
            severity,
            layer: self.layer.clone(),
            file: self.file.map(Path::to_path_buf),
            line,
            column,
            message: format!("{}{message}", self.prefix),
        });
    }

    pub(crate) fn error(&mut self, text: &str, at: Located, message: String) {
        self.report(Severity::Error, text, at, message);
    }

    pub(crate) fn warning(&mut self, text: &str, at: Located, message: String) {
        self.report(Severity::Warning, text, at, message);
    }

    pub(crate) fn has_errors(&self) -> bool {
        self.any_error
    }

    /// Whether further diagnostics are only counted.
    pub(crate) fn is_full(&self) -> bool {
        self.out.len() - self.start >= MAX_DIAGNOSTICS
    }

    /// Whether this layer reported anything.
    fn is_empty(&self) -> bool {
        self.out.len() == self.start && self.suppressed == 0
    }

    /// Orders this layer's diagnostics by position and notes any that were
    /// dropped.
    fn finish(&mut self) {
        self.out[self.start..].sort_by_key(|d| (d.line, d.column));
        if self.suppressed > 0 {
            let severity = if self.any_error {
                Severity::Error
            } else {
                Severity::Warning
            };
            let n = std::mem::take(&mut self.suppressed);
            self.out.push(Diagnostic {
                severity,
                layer: self.layer.clone(),
                file: self.file.map(Path::to_path_buf),
                line: 0,
                column: 0,
                message: format!("{}{n} more problems are not shown", self.prefix),
            });
        }
    }
}

/// Parses bytes (UTF-8, optional BOM) as one layer.
pub(crate) fn parse_bytes(bytes: &[u8], sink: &mut Sink<'_>) -> Option<toml::Table> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => parse_text(text, sink),
        Err(e) => {
            let valid = &bytes[..e.valid_up_to()];
            // The prefix is valid UTF-8 by construction.
            let prefix = std::str::from_utf8(valid).unwrap_or("");
            let (line, column) = line_col(prefix, prefix.len());
            sink.error(
                "",
                Located::LineCol(line, column),
                "the file is not valid UTF-8".into(),
            );
            None
        }
    }
}

/// Parses and validates one TOML document. `None` when it has errors (they
/// are in the sink).
pub(crate) fn parse_text(text: &str, sink: &mut Sink<'_>) -> Option<toml::Table> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.len() as u64 > MAX_FILE_BYTES {
        sink.error(text, Located::Unknown, too_large());
        return None;
    }
    let doc = match toml::de::DeTable::parse(text) {
        Ok(doc) => doc,
        Err(e) => {
            let at = e
                .span()
                .map_or(Located::Unknown, |s| Located::Offset(s.start));
            sink.error(
                text,
                at,
                format!("invalid TOML: {}", e.message().trim_end()),
            );
            return None;
        }
    };
    let table = walk_document(text, doc.get_ref(), sink);
    sink.finish();
    if sink.has_errors() { None } else { Some(table) }
}

/// One `-o key.path=value`: a single-line TOML key/value pair.
fn parse_override(text: &str, sink: &mut Sink<'_>) -> Option<toml::Table> {
    let trimmed = text.trim_start();
    let problem = if text.len() > MAX_OVERRIDE_BYTES {
        Some("an override is limited to 64 KiB")
    } else if text.contains(['\n', '\r']) {
        Some("an override must be on one line")
    } else if !text.contains('=') || trimmed.starts_with(['[', '#']) {
        Some("expected key.path=value with the value in TOML syntax")
    } else {
        None
    };
    if let Some(problem) = problem {
        sink.error("", Located::Unknown, problem.into());
        return None;
    }
    let table = parse_text(text, sink)?;
    if table.is_empty() && sink.is_empty() {
        sink.error("", Located::Unknown, "expected key.path=value".into());
        return None;
    }
    Some(table)
}

fn too_large() -> String {
    format!(
        "the file is larger than {} MiB",
        MAX_FILE_BYTES / (1024 * 1024)
    )
}

/// Reads a file with the size cap. `Ok(None)` when it does not exist.
pub(crate) fn read_capped(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot open the file: {e}")),
    };
    let mut bytes = Vec::new();
    match file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes) {
        Ok(_) if bytes.len() as u64 > MAX_FILE_BYTES => Err(too_large()),
        Ok(_) => Ok(Some(bytes)),
        Err(e) => Err(format!("cannot read the file: {e}")),
    }
}

/// Tables merge key by key; everything else replaces.
pub(crate) fn merge(base: &mut toml::Table, over: toml::Table) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge(b, o),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// 1-based line and character column of a byte offset.
pub(crate) fn line_col(text: &str, offset: usize) -> (u32, u32) {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line = before.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let column = before[line_start..].chars().count() + 1;
    (
        u32::try_from(line).unwrap_or(u32::MAX),
        u32::try_from(column).unwrap_or(u32::MAX),
    )
}

/// At most `max` characters of `s`, for messages.
fn clip(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().nth(max).is_some() {
        out.push('…');
    }
    out.replace(['\n', '\r'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn file(base: &str) -> PathBuf {
        PathBuf::from(base)
            .join(hermitty_brand::DIR_NAME)
            .join(FILE_NAME)
    }

    #[test]
    fn unix_paths() {
        let s = platform_sources(
            None,
            false,
            &env(&[
                ("HOME", "/home/u"),
                ("XDG_CONFIG_HOME", "/xdg"),
                ("XDG_CONFIG_DIRS", "relative:/etc/a:/etc/b"),
            ]),
        );
        assert_eq!(s.user, Some(file("/xdg")));
        assert_eq!(s.system, Some(file("/etc/a")));

        let s = platform_sources(
            None,
            false,
            &env(&[("HOME", "/home/u"), ("XDG_CONFIG_HOME", "rel")]),
        );
        assert_eq!(s.user, Some(file("/home/u/.config")));
        assert_eq!(s.system, Some(file("/etc/xdg")));

        let s = platform_sources(None, false, &env(&[]));
        assert_eq!(s.user, None);
    }

    #[test]
    fn windows_paths() {
        let s = platform_sources(
            None,
            true,
            &env(&[
                ("APPDATA", r"C:\Users\u\AppData\Roaming"),
                ("PROGRAMDATA", r"C:\ProgramData"),
            ]),
        );
        assert_eq!(s.user, Some(file(r"C:\Users\u\AppData\Roaming")));
        assert_eq!(s.system, Some(file(r"C:\ProgramData")));
        let s = platform_sources(None, true, &env(&[("APPDATA", "relative")]));
        assert_eq!(s.user, None);
        assert_eq!(s.system, None);
    }

    #[test]
    fn explicit_then_env_var_then_platform() {
        let var = format!("{}_CONFIG", hermitty_brand::ENV_PREFIX);
        let e = env(&[("HOME", "/home/u"), (var.as_str(), "/env/c.toml")]);
        let s = platform_sources(Some("/cli/c.toml".into()), false, &e);
        assert_eq!(s.user, Some(PathBuf::from("/cli/c.toml")));
        let s = platform_sources(None, false, &e);
        assert_eq!(s.user, Some(PathBuf::from("/env/c.toml")));
        let e = env(&[("HOME", "/home/u"), (var.as_str(), "")]);
        assert_eq!(
            platform_sources(None, false, &e).user,
            Some(file("/home/u/.config"))
        );
    }

    #[test]
    fn line_col_counts_chars() {
        let t = "ab\r\nçd\nx";
        assert_eq!(line_col(t, 0), (1, 1));
        assert_eq!(line_col(t, 4), (2, 1));
        assert_eq!(line_col(t, 6), (2, 2));
        assert_eq!(line_col(t, 5), (2, 1), "inside a char rounds down");
        assert_eq!(line_col(t, 999), (3, 2));
    }

    #[test]
    fn merge_rules() {
        let mut a: toml::Table = toml::from_str("x = [1, 2]\n[t]\na = 1\nb = 2").unwrap();
        let b: toml::Table = toml::from_str("x = [3]\n[t]\nb = 3").unwrap();
        merge(&mut a, b);
        let want: toml::Table = toml::from_str("x = [3]\n[t]\na = 1\nb = 3").unwrap();
        assert_eq!(a, want);
    }

    #[test]
    fn watch_dirs_are_existing_parents() {
        let here = std::env::current_dir().unwrap();
        let s = Sources {
            system: Some(here.join("a.toml")),
            user: Some(here.join("does-not-exist").join("b.toml")),
            overrides: Vec::new(),
        };
        assert_eq!(s.watch_dirs(), [here]);
    }
}
