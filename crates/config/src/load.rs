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
/// `CommandLine` without changing this order; Phase 6 adds `Local`
/// between `User` and `Profile` (supporter-services spec 11.5).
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
    /// `local.toml` next to the user file: settings for this device only,
    /// never synced (Phase 6; [`Sources::local_file`]).
    Local,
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
    /// The system appearance, for `theme = { dark, light }` (daily-driver
    /// spec 9.2 and 9.5): `Some(true)` dark, `Some(false)` light, `None`
    /// unknown (the dark theme applies). The shells supply it: the startup
    /// cache's last known value for the first frame, then the portal or
    /// registry value; a change goes to [`Watcher::set_prefers_dark`]
    /// (crate::Watcher::set_prefers_dark). Part of the snapshot
    /// fingerprint.
    pub prefers_dark: Option<bool>,
}

/// The config file's name inside the config directory.
const FILE_NAME: &str = "config.toml";

/// The `Local` layer's file name, next to the user file.
pub const LOCAL_FILE_NAME: &str = "local.toml";

/// The user theme directory's name, next to the user file.
const THEME_DIR: &str = "themes";

/// Most entries of the theme directory looked at (fingerprint, listing).
const MAX_THEME_FILES: usize = 256;

impl Sources {
    /// The platform's default locations for the directory named by
    /// `crabitty_brand::DIR_NAME`, plus `explicit_user` (`--config`) when
    /// given, which replaces the user file. Reads environment variables
    /// only; no file system access.
    ///
    /// The user file is, first match wins: `explicit_user`; the
    /// `<ENV_PREFIX>_CONFIG` environment variable (when set and not
    /// empty); the platform location. Relative values of the XDG
    /// variables are ignored, as the XDG Base Directory specification
    /// requires.
    ///
    /// As root the environment's folder variables and the user config
    /// override are not read (`explicit_user` still is), and each one that
    /// names another place is said once on standard error
    /// ([`crate::account`]).
    pub fn platform_default(explicit_user: Option<PathBuf>) -> Self {
        let (sources, ignored) = platform_sources_on(
            explicit_user,
            cfg!(windows),
            &|name| std::env::var_os(name),
            &crate::account::ThisHost,
        );
        crate::account::warn_once(&ignored);
        sources
    }

    /// The directories the watcher watches (each existing parent of a
    /// source file; editors replace files by rename, so files are not
    /// watched directly).
    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for file in &self.files() {
            if let Some(parent) = file.parent().filter(|p| p.is_dir())
                && !dirs.iter().any(|d| d == parent)
            {
                dirs.push(parent.to_path_buf());
            }
        }
        dirs
    }

    /// The configured files in layer order: system, user, local.
    pub(crate) fn files(&self) -> Vec<PathBuf> {
        self.system
            .iter()
            .chain(self.user.iter())
            .cloned()
            .chain(self.local_file())
            .collect()
    }

    /// The `Local` layer's file, `<directory of the user file>/local.toml`
    /// (supporter-services spec 11.5: settings for this device only, never
    /// synced); `None` without a user file, or when the user file itself is
    /// named `local.toml`. No file system access.
    pub fn local_file(&self) -> Option<PathBuf> {
        let user = self.user.as_deref()?;
        if user.file_name().is_some_and(|n| n == LOCAL_FILE_NAME) {
            return None;
        }
        user.parent().map(|d| d.join(LOCAL_FILE_NAME))
    }

    /// The user theme directory, `<directory of the user file>/themes`
    /// (spec 9.2); `None` without a user file. No file system access.
    pub fn theme_dir(&self) -> Option<PathBuf> {
        self.user
            .as_deref()
            .and_then(Path::parent)
            .map(|d| d.join(THEME_DIR))
    }

    /// The theme files in the theme directory that the loader could use
    /// (`<valid name>.toml`), sorted, at most 256 directory entries looked
    /// at. Reads the directory listing only.
    pub(crate) fn theme_files(&self) -> Vec<PathBuf> {
        let Some(dir) = self.theme_dir() else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut out: Vec<PathBuf> = entries
            .take(MAX_THEME_FILES)
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| theme_stem(p).is_some())
            .collect();
        out.sort();
        out
    }

    /// Whether a watcher event at `path` can change the themes in force:
    /// the theme directory itself, or a theme file in it.
    pub(crate) fn is_theme_path(&self, path: &Path) -> bool {
        let Some(dir) = self.theme_dir() else {
            return false;
        };
        path == dir || (path.parent() == Some(dir.as_path()) && theme_stem(path).is_some())
    }

    /// Every available theme for the palette and the settings screen:
    /// bundled ones, replaced by name by valid user themes, then the other
    /// user themes (spec 9; `crabitty_theme::catalog`). Invalid user theme
    /// files are left out (selecting one by name shows its errors). Reads
    /// the theme directory: call it after the first frame.
    pub fn list_themes(&self) -> Vec<crabitty_theme::Listed> {
        let user = self.theme_files().into_iter().filter_map(|p| {
            let bytes = read_capped_to(&p, crabitty_theme::MAX_THEME_BYTES as u64)
                .ok()
                .flatten()?;
            let theme = crabitty_theme::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
            // The file name is what `theme = "..."` finds.
            (Some(theme.name.as_str()) == theme_stem(&p)).then_some(theme)
        });
        crabitty_theme::catalog(user)
    }

    /// Writes a theme file `<theme dir>/<name>.toml` (the `import_theme`
    /// action and `+import-theme`): `text` must be a valid theme whose
    /// `name` is `name`. Never replaces an existing file unless `overwrite`
    /// (then atomically, by rename). Creates the theme directory. Returns
    /// the path written.
    pub fn write_theme(&self, name: &str, text: &str, overwrite: bool) -> Result<PathBuf, String> {
        use std::io::Write;
        if !crabitty_theme::is_valid_name(name) {
            return Err(format!(
                "\"{}\" is not a valid theme name (lower-case words joined by `-`)",
                clip(name, 80)
            ));
        }
        let theme = crabitty_theme::parse(text).map_err(|e| format!("not a valid theme: {e}"))?;
        if theme.name != name {
            return Err(format!(
                "the theme is named \"{}\", not \"{name}\"",
                theme.name
            ));
        }
        let dir = self
            .theme_dir()
            .ok_or("no user configuration directory is known")?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join(format!("{name}.toml"));
        let fail = |e: std::io::Error| format!("{}: {e}", path.display());
        if overwrite {
            let tmp = dir.join(format!(".{name}.toml.tmp"));
            let mut f = std::fs::File::create(&tmp).map_err(fail)?;
            f.write_all(text.as_bytes()).map_err(fail)?;
            f.sync_all().map_err(fail)?;
            drop(f);
            std::fs::rename(&tmp, &path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                fail(e)
            })?;
        } else {
            let mut f = std::fs::File::options()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        format!("{} exists; not replaced", path.display())
                    } else {
                        fail(e)
                    }
                })?;
            f.write_all(text.as_bytes()).map_err(fail)?;
        }
        Ok(path)
    }
}

/// The theme name a theme file stands for: `<valid name>.toml`.
fn theme_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".toml")?;
    crabitty_theme::is_valid_name(stem).then_some(stem)
}

/// [`Sources::platform_default`] with the environment and platform passed
/// in, so both platforms are testable everywhere.
pub(crate) fn platform_sources(
    explicit_user: Option<PathBuf>,
    windows: bool,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Sources {
    let dir = crabitty_brand::DIR_NAME;
    let var = |name: &str| env(name).filter(|v| !v.is_empty());
    let absolute = |name: &str| {
        var(name)
            .map(PathBuf::from)
            .filter(|p| is_absolute(p, windows))
    };
    let config_file = |base: PathBuf| base.join(dir).join(FILE_NAME);

    let env_override = var(&format!("{}_CONFIG", crabitty_brand::ENV_PREFIX)).map(PathBuf::from);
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
        prefers_dark: None,
    }
}

/// [`platform_sources`] for the process `host` describes: as root (not
/// Windows) the environment seen is [`crate::account::root_env`]'s (`HOME`
/// is root's home from the account database, no `XDG_*` folder variable,
/// no `<ENV_PREFIX>_CONFIG`), so the system layer is under `/etc/xdg` and
/// the user file under root's home; `explicit_user` (the command line) is
/// kept. The variables that name another place are returned.
pub(crate) fn platform_sources_on(
    explicit_user: Option<PathBuf>,
    windows: bool,
    env: &dyn Fn(&str) -> Option<OsString>,
    host: &dyn crate::account::Host,
) -> (Sources, Vec<crate::account::Ignored>) {
    if windows || host.euid() != Some(0) {
        return (platform_sources(explicit_user, windows, env), Vec::new());
    }
    let home = host.account(0).map(|a| a.home);
    let ignored =
        crate::account::root_ignored(env, home.as_deref(), host.root_runtime().as_deref());
    let root_env = crate::account::root_env(env, home.as_deref());
    (platform_sources(explicit_user, false, &root_env), ignored)
}

/// `Path::is_absolute` for the platform under test, not the host.
pub(crate) fn is_absolute(p: &Path, windows: bool) -> bool {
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
///
/// The layers are the system file, the user file, `local.toml` next to
/// the user file ([`Layer::Local`]), then the overrides.
pub fn load(sources: &Sources) -> Result<Loaded, Rejected> {
    load_layers(sources, None, true)
}

/// Loads one file alone as the user layer (no system file, no
/// `local.toml`, no overrides), for checking a file the editor is about to
/// write.
pub(crate) fn load_file_alone(path: &Path) -> Result<Loaded, Rejected> {
    let sources = Sources {
        system: None,
        user: Some(path.to_path_buf()),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    load_layers(&sources, None, false)
}

/// [`load`] with `theme` in force above every layer, as the `profile`
/// layer of a profile that names a theme (daily-driver spec 8 and 9.2):
/// the theme fills the `[colors]` keys that no file or override sets, so
/// explicit colours still win. Used through
/// [`profile::resolve_in`](crate::profile::resolve_in) and for the
/// palette's theme preview.
pub fn load_with_theme(
    sources: &Sources,
    theme: &crate::model::ThemeSetting,
) -> Result<Loaded, Rejected> {
    load_layers(sources, Some(theme), true)
}

/// The resolved `[colors]` with `theme` in force: [`load_with_theme`] of
/// `sources`, or with no sources (no files known) the theme's colours over
/// the defaults with no system appearance.
pub fn theme_colors(
    sources: Option<&Sources>,
    theme: &crate::model::ThemeSetting,
) -> Result<crate::model::Colors, Rejected> {
    match sources {
        Some(s) => load_with_theme(s, theme).map(|l| l.config.colors),
        None => {
            let mut diags = Vec::new();
            let mut table = toml::Table::new();
            table.insert("theme".into(), theme_value(theme));
            let unset = resolve_theme(&mut table, None, None, Layer::Session, &mut diags);
            finish(table, diags, &unset).map(|l| l.config.colors)
        }
    }
}

fn theme_value(theme: &crate::model::ThemeSetting) -> toml::Value {
    match theme {
        crate::model::ThemeSetting::Name(n) => toml::Value::String(n.clone()),
        crate::model::ThemeSetting::FollowSystem { dark, light } => {
            let mut t = toml::Table::new();
            t.insert("dark".into(), toml::Value::String(dark.clone()));
            t.insert("light".into(), toml::Value::String(light.clone()));
            toml::Value::Table(t)
        }
    }
}

fn load_layers(
    sources: &Sources,
    theme: Option<&crate::model::ThemeSetting>,
    with_local: bool,
) -> Result<Loaded, Rejected> {
    let mut diags = Vec::new();
    let mut merged = toml::Table::new();
    // The layer that set `theme` last, for the theme's diagnostics.
    let mut theme_layer = Layer::Defaults;
    let local = if with_local {
        sources.local_file()
    } else {
        None
    };
    let files = [
        (Layer::System, sources.system.as_deref()),
        (Layer::User, sources.user.as_deref()),
        (Layer::Local, local.as_deref()),
    ];
    for (layer, path) in files {
        let Some(path) = path else { continue };
        match read_capped(path) {
            Ok(None) => {}
            Ok(Some(bytes)) => {
                let mut sink = Sink::new(layer.clone(), Some(path), &mut diags);
                if let Some(table) = parse_bytes(&bytes, &mut sink) {
                    if table.contains_key("theme") {
                        theme_layer = layer;
                    }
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
        // A value may hold something that must not reach a log (an
        // address with a credential, which the validator refuses).
        sink.prefix = format!(
            "in `-o {}`: ",
            clip(&crate::services::mask_userinfo(text), 80)
        );
        if let Some(table) = parse_override(text, &mut sink) {
            if table.contains_key("theme") {
                theme_layer = Layer::CommandLine;
            }
            merge(&mut merged, table);
        }
    }
    if let Some(t) = theme {
        merged.insert("theme".into(), theme_value(t));
        theme_layer = Layer::Session;
    }
    let unset = resolve_theme(
        &mut merged,
        sources.theme_dir().as_deref(),
        sources.prefers_dark,
        theme_layer,
        &mut diags,
    );
    finish(merged, diags, &unset)
}

/// Parses one TOML document as a full layer, for tests and for the
/// settings screen (Phase 3). Themes resolve against the bundled ones only
/// (no theme directory is known), with no system appearance.
pub fn parse_str(text: &str, layer: Layer) -> Result<Loaded, Rejected> {
    let mut diags = Vec::new();
    let mut sink = Sink::new(layer.clone(), None, &mut diags);
    let mut table = parse_text(text, &mut sink).unwrap_or_default();
    let unset = resolve_theme(&mut table, None, None, layer, &mut diags);
    finish(table, diags, &unset)
}

/// The `[colors]` keys whose model type is optional: when neither a config
/// layer nor the theme sets one, it is unset (`None`) rather than the
/// built-in default, so a theme without, say, a cursor colour does not
/// inherit the default theme's.
const OPTIONAL_COLOR_KEYS: [&str; 13] = [
    "cursor",
    "cursor_text",
    "selection_foreground",
    "accent",
    "divider",
    "tab_bar_background",
    "tab_active_background",
    "tab_active_foreground",
    "tab_inactive_foreground",
    "search_match_background",
    "search_match_foreground",
    "search_current_background",
    "search_current_foreground",
];

/// Theme resolution at the TOML table level (daily-driver spec 9.2):
/// picks the theme named by the merged `theme` key (by `prefers_dark` for
/// `{ dark, light }`), finds it in `theme_dir` and then among the bundled
/// themes, and fills every `[colors]` key the merged table lacks. Returns
/// the optional colour keys that remain unset.
///
/// A name that is not a valid theme name (it could not be a file name in
/// the theme directory: `..`, `/`, upper case) and an unknown name are
/// warnings, and the default theme applies. A user theme file that cannot
/// be read or parsed is an error with the theme file's line and column,
/// so the load is rejected and the previous colours stay (spec 9.6).
fn resolve_theme(
    merged: &mut toml::Table,
    theme_dir: Option<&Path>,
    prefers_dark: Option<bool>,
    layer: Layer,
    diags: &mut Vec<Diagnostic>,
) -> Vec<&'static str> {
    let default = crate::model::DEFAULT_THEME;
    let wanted = match merged.get("theme") {
        Some(toml::Value::String(s)) => s.clone(),
        Some(toml::Value::Table(t)) => {
            let key = if prefers_dark == Some(false) {
                "light"
            } else {
                "dark"
            };
            t.get(key)
                .and_then(toml::Value::as_str)
                .unwrap_or(default)
                .to_owned()
        }
        _ => default.to_owned(),
    };
    let mut warn = |file: Option<PathBuf>, line: u32, column: u32, message: String| {
        diags.push(Diagnostic {
            severity: Severity::Warning,
            layer: layer.clone(),
            file,
            line,
            column,
            message,
        });
    };
    let name = if crabitty_theme::is_valid_name(&wanted) {
        wanted
    } else {
        warn(
            None,
            0,
            0,
            format!(
                "`theme`: \"{}\" is not a valid theme name (lower-case letters and digits in \
                 words joined by `-`); using \"{default}\"",
                clip(&wanted, 80)
            ),
        );
        default.to_owned()
    };
    let mut theme = None;
    if let Some(dir) = theme_dir {
        let path = dir.join(format!("{name}.toml"));
        match load_theme_file(&path, &layer, diags) {
            Ok(Some(t)) => theme = Some(t),
            Ok(None) => {}
            // Errors are in `diags`; the load is rejected, so the colours
            // below do not matter.
            Err(()) => return Vec::new(),
        }
    }
    let theme = theme
        .or_else(|| crabitty_theme::find_bundled(&name).and_then(|b| b.theme()))
        .or_else(|| {
            diags.push(Diagnostic {
                severity: Severity::Warning,
                layer: layer.clone(),
                file: None,
                line: 0,
                column: 0,
                message: format!("`theme`: no theme named \"{name}\"; using \"{default}\""),
            });
            crabitty_theme::find_bundled(default).and_then(|b| b.theme())
        })
        .unwrap_or_default();

    let colors = match merged
        .entry("colors")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
    {
        toml::Value::Table(t) => t,
        // The validator only lets a table through.
        _ => return Vec::new(),
    };
    for (key, rgb) in theme.colors.entries() {
        colors
            .entry(key)
            .or_insert_with(|| toml::Value::String(rgb.to_hex()));
    }
    if !theme.colors.palette.is_empty() {
        colors.entry("palette").or_insert_with(|| {
            toml::Value::Array(
                theme
                    .colors
                    .palette
                    .iter()
                    .map(|c| toml::Value::String(c.to_hex()))
                    .collect(),
            )
        });
    }
    OPTIONAL_COLOR_KEYS
        .into_iter()
        .filter(|k| !colors.contains_key(*k))
        .collect()
}

/// Reads and parses a user theme file. `Ok(None)` when it does not exist;
/// `Err(())` after reporting errors.
fn load_theme_file(
    path: &Path,
    layer: &Layer,
    diags: &mut Vec<Diagnostic>,
) -> Result<Option<crabitty_theme::Theme>, ()> {
    let diag = |severity, line, column, message| Diagnostic {
        severity,
        layer: layer.clone(),
        file: Some(path.to_path_buf()),
        line,
        column,
        message,
    };
    let bytes = match read_capped_to(path, crabitty_theme::MAX_THEME_BYTES as u64) {
        Ok(None) => return Ok(None),
        Ok(Some(b)) => b,
        Err(message) => {
            diags.push(diag(Severity::Error, 0, 0, message));
            return Err(());
        }
    };
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let text = match std::str::from_utf8(bytes) {
        Ok(t) => t,
        Err(e) => {
            let prefix = std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or("");
            let (line, column) = line_col(prefix, prefix.len());
            diags.push(diag(
                Severity::Error,
                line,
                column,
                "the theme file is not valid UTF-8".into(),
            ));
            return Err(());
        }
    };
    let severity = |s| match s {
        crabitty_theme::ProblemSeverity::Error => Severity::Error,
        crabitty_theme::ProblemSeverity::Warning => Severity::Warning,
    };
    match crabitty_theme::parse_checked(text) {
        Ok((theme, warnings)) => {
            for w in warnings {
                diags.push(diag(severity(w.severity), w.line, w.column, w.message));
            }
            Ok(Some(theme))
        }
        Err(problems) => {
            for p in problems {
                diags.push(diag(severity(p.severity), p.line, p.column, p.message));
            }
            Err(())
        }
    }
}

/// Resolves the merged layers over the defaults. `unset` lists the
/// optional `[colors]` keys that neither a layer nor the theme set.
fn finish(
    merged: toml::Table,
    mut diags: Vec<Diagnostic>,
    unset: &[&str],
) -> Result<Loaded, Rejected> {
    // Errors first; otherwise layer order, then position (stable sort).
    diags.sort_by_key(|d| d.severity != Severity::Error);
    if diags.iter().any(|d| d.severity == Severity::Error) {
        return Err(Rejected { diagnostics: diags });
    }
    match Config::deserialize(toml::Value::Table(merged)) {
        Ok(mut config) => {
            // Rules across keys, checked on the merged result because the
            // keys may come from different layers.
            if let Some(message) = crate::remote::relay_deadline_error(&config.relay)
                .or_else(|| crate::status_bar::cross_error(&config.status_bar))
            {
                diags.insert(
                    0,
                    Diagnostic {
                        severity: Severity::Error,
                        layer: Layer::Defaults,
                        file: None,
                        line: 0,
                        column: 0,
                        message,
                    },
                );
                return Err(Rejected { diagnostics: diags });
            }
            config.version = SCHEMA_VERSION;
            for key in unset {
                if let Some(slot) = optional_color(&mut config.colors, key) {
                    *slot = None;
                }
            }
            if let Some(message) = text_contrast_warning(&config.colors) {
                diags.push(Diagnostic {
                    severity: Severity::Warning,
                    layer: Layer::Defaults,
                    file: None,
                    line: 0,
                    column: 0,
                    message,
                });
            }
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

/// The contrast of text on the background below which a load warns. It
/// is less than the theme contrast rule asks of text: a soft theme is a
/// choice, and the warning is for text that is a strain to read.
const READABLE_TEXT_CONTRAST: f64 = 3.0;

/// The warning for colours in force (the theme with `[colors]` applied)
/// whose text is hard to read on the background. The palette is not
/// judged here: some bundled themes of other projects have palette
/// colours that miss the rule, and each start with one would warn.
fn text_contrast_warning(colors: &crate::model::Colors) -> Option<String> {
    let rgb = |c: crate::ColorValue| crabitty_theme::Rgb(c.r, c.g, c.b);
    let ratio = crabitty_theme::contrast_ratio(rgb(colors.foreground), rgb(colors.background));
    if ratio >= READABLE_TEXT_CONTRAST {
        return None;
    }
    // Cut, not rounded, to one decimal: a ratio just under the limit is
    // not shown as the limit.
    let shown = (ratio * 10.0).floor() / 10.0;
    Some(format!(
        "The text colour is hard to read on the background colour (contrast {shown:.1} to 1). \
         Change `colors.foreground` or `colors.background`, or choose another theme."
    ))
}

/// The optional colour field named by a `[colors]` key.
fn optional_color<'a>(
    c: &'a mut crate::model::Colors,
    key: &str,
) -> Option<&'a mut Option<crate::ColorValue>> {
    Some(match key {
        "cursor" => &mut c.cursor,
        "cursor_text" => &mut c.cursor_text,
        "selection_foreground" => &mut c.selection_foreground,
        "accent" => &mut c.accent,
        "divider" => &mut c.divider,
        "tab_bar_background" => &mut c.tab_bar_background,
        "tab_active_background" => &mut c.tab_active_background,
        "tab_active_foreground" => &mut c.tab_active_foreground,
        "tab_inactive_foreground" => &mut c.tab_inactive_foreground,
        "search_match_background" => &mut c.search_match_background,
        "search_match_foreground" => &mut c.search_match_foreground,
        "search_current_background" => &mut c.search_current_background,
        "search_current_foreground" => &mut c.search_current_foreground,
        _ => return None,
    })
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
    read_capped_to(path, MAX_FILE_BYTES)
}

/// [`read_capped`] with another cap. As root the file and every folder
/// above it pass the chain check first ([`read_checked`]).
fn read_capped_to(path: &Path, max: u64) -> Result<Option<Vec<u8>>, String> {
    #[cfg(unix)]
    if crabitty_privilege::uid::is_root() {
        return read_checked(path, max, &crabitty_privilege::chain::Policy::root());
    }
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot open the file: {e}")),
    };
    read_open(file, max)
}

/// The read of a root process: the file is opened only after the folders
/// above it, and then the open file itself, passed `policy`'s chain check
/// (`crabitty_privilege::chain::open_file`); a failure names the first
/// component that failed and nothing is read.
#[cfg(unix)]
pub(crate) fn read_checked(
    path: &Path,
    max: u64,
    policy: &crabitty_privilege::chain::Policy,
) -> Result<Option<Vec<u8>>, String> {
    match crabitty_privilege::chain::open_file(path, policy) {
        Ok(Some(file)) => read_open(file, max),
        Ok(None) => Ok(None),
        Err(e) => Err(format!(
            "a program running as root does not read this file, because {e}"
        )),
    }
}

/// Reads an open file with the cap.
fn read_open(file: std::fs::File, max: u64) -> Result<Option<Vec<u8>>, String> {
    let mut bytes = Vec::new();
    match file.take(max + 1).read_to_end(&mut bytes) {
        Ok(_) if bytes.len() as u64 > max => Err(if max == MAX_FILE_BYTES {
            too_large()
        } else {
            format!("the file is larger than {} KiB", max / 1024)
        }),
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
            .join(crabitty_brand::DIR_NAME)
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
        let var = format!("{}_CONFIG", crabitty_brand::ENV_PREFIX);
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

    /// Root with home `/root`, or an ordinary process.
    struct Host(Option<u32>);

    impl crate::account::Host for Host {
        fn euid(&self) -> Option<u32> {
            self.0
        }
        fn account(&self, uid: u32) -> Option<crate::account::Account> {
            (uid == 0).then(|| crate::account::Account {
                uid,
                name: "root".into(),
                home: "/root".into(),
                shell: None,
            })
        }
        fn root_runtime(&self) -> Option<PathBuf> {
            None
        }
    }

    #[test]
    fn as_root_the_sources_ignore_the_environment_but_not_the_command_line() {
        let var = crate::account::config_override_var();
        let e = env(&[
            ("HOME", "/home/dana"),
            ("XDG_CONFIG_HOME", "/home/dana/.config"),
            ("XDG_CONFIG_DIRS", "/home/dana/xdg"),
            (var.as_str(), "/home/dana/evil.toml"),
        ]);
        let (s, ignored) = platform_sources_on(None, false, &e, &Host(Some(0)));
        assert_eq!(s.user, Some(file("/root/.config")));
        assert_eq!(s.system, Some(file(crate::account::ROOT_SYSTEM_CONFIG)));
        let vars: Vec<&str> = ignored.iter().map(|i| i.var.as_str()).collect();
        assert_eq!(
            vars,
            ["HOME", "XDG_CONFIG_HOME", "XDG_CONFIG_DIRS", var.as_str()]
        );
        // `--config` is the person's own choice: kept (and checked when
        // read).
        let (s, _) = platform_sources_on(Some("/etc/mine.toml".into()), false, &e, &Host(Some(0)));
        assert_eq!(s.user, Some(PathBuf::from("/etc/mine.toml")));
        // Not root: the ordinary rules.
        let (s, ignored) = platform_sources_on(None, false, &e, &Host(Some(1000)));
        assert_eq!(s.user, Some(PathBuf::from("/home/dana/evil.toml")));
        assert_eq!(s.system, Some(file("/home/dana/xdg")));
        assert!(ignored.is_empty());
    }

    /// The checked read of a root process, run here with "trusted = me"
    /// on a tree this test owns (a component owned by another account
    /// cannot be made without privilege; the rule itself is tested in the
    /// privilege crate on metadata values).
    #[cfg(unix)]
    #[test]
    fn a_checked_read_names_the_component_that_failed_and_reads_nothing() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let me = crabitty_privilege::uid::effective().unwrap();
        let policy = crabitty_privilege::chain::Policy::executable(me);
        let base = std::env::temp_dir().join(format!("load-checked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        if let Err(e) = crabitty_privilege::chain::check_dir_chain(&base, &policy) {
            eprintln!("skipped: the temporary folder's chain does not pass here: {e}");
            return;
        }
        let f = base.join("config.toml");
        std::fs::write(&f, b"[sessiond]\nplugins = true\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_checked(&f, MAX_FILE_BYTES, &policy).unwrap().unwrap(),
            b"[sessiond]\nplugins = true\n"
        );
        assert_eq!(
            read_checked(&base.join("none.toml"), MAX_FILE_BYTES, &policy),
            Ok(None)
        );
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o777)).unwrap();
        let e = read_checked(&f, MAX_FILE_BYTES, &policy).unwrap_err();
        assert_eq!(
            e,
            format!(
                "a program running as root does not read this file, because {} can be changed by other accounts (mode 777)",
                base.display()
            )
        );
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&base);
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
            prefers_dark: None,
        };
        assert_eq!(s.watch_dirs(), [here]);
    }
}
