//! The plugin's settings as the screen uses them, read from the person's
//! config file with the manifest's defaults ([`page`]).

use std::path::{Path, PathBuf};

use crabitty_config::edit::{self, Edit};
use crabitty_config::plugin::PluginValue;
use crabitty_config::{Config, ReloadEvent, Severity, Sources, Watcher};
use crabitty_core::plugins::{
    PluginSetting, PluginSettingKind, PluginSettingsPage, effective_settings,
};

use crate::PLUGIN_ID;
use crate::scan::{paths, text};

/// Most locations.
pub const MAX_FOLDERS: usize = 64;
/// The agents plugin's id.
const AGENTS_ID: &str = "io.zerkersec.agents";
/// The audit log's id.
const AUDIT_ID: &str = "io.zerkersec.audit-log";
/// How often an edit is tried when the file changes under it.
const TRIES: usize = 5;
/// Most words of one command line.
const MAX_WORDS: usize = 64;

/// Where Enter and the open keys put things.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenIn {
    /// A new tab.
    #[default]
    Tab,
    /// A split beside the screen's pane.
    Split,
    /// A new window.
    Window,
    /// In the screen's own pane; the screen comes back afterwards.
    Here,
}

/// The settings (internal spec section 3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The locations: absolute, `~` expanded, no duplicates, at most 64.
    pub folders: Vec<PathBuf>,
    /// Folder levels read below a location (1 to 8).
    pub depth: u8,
    /// Folder names never entered.
    pub skip: Vec<String>,
    /// The editor's command line; empty means "work it out".
    pub editor: Vec<String>,
    /// Extra programs, one command line each.
    pub open_with: Vec<Vec<String>>,
    /// Where things open.
    pub open_in: OpenIn,
    /// Fetch in the background while the screen is open.
    pub fetch: bool,
    /// Least minutes between two fetches of one repository (5 to 1440).
    pub fetch_minutes: u32,
    /// Read pull requests and CI through `gh` when details open.
    pub github: bool,
    /// Whether the agents plugin is switched on in the config.
    pub agents_on: bool,
    /// Whether the audit log is switched on in the config.
    pub history_on: bool,
}

/// Why the list of locations could not be edited; each is shown as one
/// plain sentence with the line to add by hand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    /// The config file is a link or not a regular file.
    NotRegularFile(PathBuf),
    /// `local.toml` sets `folders`, so the edit would have no effect.
    LocalOverrides(PathBuf),
    /// The config file does not load: its first error.
    DoesNotLoad(String),
    /// It kept changing under the edit (5 tries).
    KeptChanging,
    /// The list is full (64) or the path is not usable: why.
    Refused(String),
    /// Reading or writing failed.
    Io(String),
}

/// Key, type and default (TOML text) of every setting: the one table of
/// this program. The plugin's manifest repeats it for the settings card,
/// and a test compares the two.
const TABLE: &[(&str, Kind, &str)] = &[
    ("folders", Kind::List, "[]"),
    ("depth", Kind::Number(1, 8), "4"),
    (
        "skip",
        Kind::List,
        r#"["node_modules", "target", "vendor", "dist", "build", ".cache", ".venv"]"#,
    ),
    ("editor", Kind::Text, r#""""#),
    ("open_with", Kind::List, "[]"),
    (
        "open_in",
        Kind::OneOf(&["tab", "split", "window", "here"]),
        r#""tab""#,
    ),
    ("fetch", Kind::Switch, "false"),
    ("fetch_minutes", Kind::Number(5, 1440), "15"),
    ("github", Kind::Switch, "true"),
    ("branch_mark", Kind::Switch, "true"),
];

#[derive(Clone, Copy)]
enum Kind {
    Switch,
    Number(i64, i64),
    Text,
    OneOf(&'static [&'static str]),
    List,
}

/// The settings as the manifest declares them (keys, types, ranges and
/// defaults; titles and descriptions are the manifest's alone).
#[must_use]
pub fn page() -> PluginSettingsPage {
    PluginSettingsPage {
        plugin: PLUGIN_ID.to_owned(),
        name: "Repositories".to_owned(),
        settings: TABLE
            .iter()
            .map(|(key, kind, default)| PluginSetting {
                key: (*key).to_owned(),
                title: String::new(),
                description: String::new(),
                kind: match *kind {
                    Kind::Switch => PluginSettingKind::Bool,
                    Kind::Number(min, max) => PluginSettingKind::Integer { min, max },
                    Kind::Text => PluginSettingKind::String,
                    Kind::OneOf(values) => PluginSettingKind::Choice(
                        values
                            .iter()
                            .map(|v| ((*v).to_owned(), String::new()))
                            .collect(),
                    ),
                    Kind::List => PluginSettingKind::StringList,
                },
                default: (*default).to_owned(),
            })
            .collect(),
    }
}

/// A command line split at spaces, without a shell. A part in double
/// quotes stays whole, so that a path with a space can be written.
#[must_use]
pub fn split_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let (mut quoted, mut any) = (false, false);
    for c in line.chars().filter(|c| *c == '\t' || !c.is_control()) {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            ' ' | '\t' if !quoted => {
                if any {
                    out.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => {
                word.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(word);
    }
    out.truncate(MAX_WORDS);
    // A line that names no program is no command line.
    if out.first().is_none_or(String::is_empty) {
        out.clear();
    }
    out
}

impl Default for Settings {
    /// The manifest's defaults, with both other plugins on.
    fn default() -> Self {
        Self::of(&Config::default(), None).0
    }
}

impl Settings {
    /// Loads from the person's config (`Sources::platform_default`) with
    /// the manifest's defaults. Never fails: a config that does not load
    /// gives the defaults and one note.
    pub fn load() -> (Self, Vec<String>) {
        Self::load_from(&Sources::platform_default(None), paths::home().as_deref())
    }

    /// [`load`](Self::load) from given files, for an account with the
    /// home folder `home`.
    #[must_use]
    pub fn load_from(sources: &Sources, home: Option<&Path>) -> (Self, Vec<String>) {
        match crabitty_config::load(sources) {
            Ok(l) => Self::of(&l.config, home),
            Err(r) => {
                let (s, mut notes) = Self::of(&Config::default(), home);
                notes.insert(
                    0,
                    format!(
                        "The configuration file does not load, so the defaults are used: {}",
                        first_error(&r)
                    ),
                );
                (s, notes)
            }
        }
    }

    /// The settings a configuration holds, and a sentence for each value
    /// that could not be used.
    #[must_use]
    pub fn of(config: &Config, home: Option<&Path>) -> (Self, Vec<String>) {
        let (values, problems) = effective_settings(&page(), config.plugin.get(PLUGIN_ID));
        let mut notes: Vec<String> = problems
            .iter()
            .map(|p| {
                let key = p.split(':').next().unwrap_or_default();
                format!("The setting {key} has a value that does not fit, so its default is used.")
            })
            .collect();
        let get = |key: &str| values.iter().find(|(k, _)| k == key).map(|(_, v)| v);
        let switch = |key: &str| matches!(get(key), Some(PluginValue::Bool(true)));
        let number = |key: &str| match get(key) {
            Some(PluginValue::Integer(i)) => u32::try_from(*i).unwrap_or(1),
            _ => 1,
        };
        let string = |key: &str| match get(key) {
            Some(PluginValue::String(s)) => s.as_str(),
            _ => "",
        };
        let list = |key: &str| match get(key) {
            Some(PluginValue::StringList(l)) => l.as_slice(),
            _ => &[],
        };

        let mut folders: Vec<PathBuf> = Vec::new();
        let mut too_many = false;
        for written in list("folders") {
            let Some(path) = paths::expand(written, home) else {
                notes.push(format!(
                    "The location \"{}\" was left out: a location is a whole path, or begins with ~/.",
                    text::clean(written, text::SUBJECT)
                ));
                continue;
            };
            if folders.iter().any(|f| paths::key(f) == paths::key(&path)) {
                continue;
            }
            if folders.len() == MAX_FOLDERS {
                too_many = true;
                break;
            }
            folders.push(path);
        }
        if too_many {
            notes.push(format!("Only the first {MAX_FOLDERS} locations are read."));
        }
        let plugins = &config.plugins;
        let on = |id: &str| plugins.enabled && !plugins.disabled.iter().any(|d| d == id);
        let settings = Self {
            folders,
            depth: u8::try_from(number("depth")).unwrap_or(1),
            skip: list("skip")
                .iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
            editor: split_line(string("editor")),
            open_with: list("open_with")
                .iter()
                .map(|l| split_line(l))
                .filter(|l| !l.is_empty())
                .collect(),
            open_in: match string("open_in") {
                "split" => OpenIn::Split,
                "window" => OpenIn::Window,
                "here" => OpenIn::Here,
                _ => OpenIn::Tab,
            },
            fetch: switch("fetch"),
            fetch_minutes: number("fetch_minutes"),
            github: switch("github"),
            agents_on: on(AGENTS_ID),
            history_on: on(AUDIT_ID),
        };
        (settings, notes)
    }
}

fn first_error(r: &crabitty_config::Rejected) -> String {
    r.diagnostics
        .iter()
        .find(|d| d.severity == Severity::Error)
        .or(r.diagnostics.first())
        .map(|d| text::clean(d.to_string().trim(), 2 * text::SUBJECT))
        .unwrap_or_default()
}

/// Adds a location to `folders` in the person's config file: read, change
/// one entry, write with the stamp, again when the file changed.
pub fn add_folder(folder: &Path) -> Result<(), EditError> {
    add_folder_in(
        &Sources::platform_default(None),
        paths::home().as_deref(),
        folder,
    )
}

/// Removes a location the same way.
pub fn remove_folder(folder: &Path) -> Result<(), EditError> {
    remove_folder_in(
        &Sources::platform_default(None),
        paths::home().as_deref(),
        folder,
    )
}

/// [`add_folder`] in given files. A folder that is a location already
/// changes nothing.
///
/// # Errors
/// [`EditError`] says why nothing was written.
pub fn add_folder_in(
    sources: &Sources,
    home: Option<&Path>,
    folder: &Path,
) -> Result<(), EditError> {
    let refuse = |why: &str| Err(EditError::Refused(why.to_owned()));
    if !folder.is_absolute() {
        return refuse("A location is a whole path.");
    }
    let folder = paths::tidy(folder);
    let Some(written) = folder.to_str() else {
        return refuse("The path of this folder is not text, so the configuration cannot hold it.");
    };
    if written.len() > text::PATH || written.chars().any(char::is_control) {
        return refuse(
            "The path of this folder is too long or holds characters that cannot be shown.",
        );
    }
    if !std::fs::metadata(&folder).is_ok_and(|m| m.is_dir()) {
        return refuse("There is no folder at this path.");
    }
    edit_folders(sources, |list| {
        let is_it = |l: &String| {
            paths::expand(l, home).is_some_and(|p| {
                // Or the same folder written another way.
                paths::key(&p) == paths::key(&folder)
                    || paths::real_key(&p) == paths::real_key(&folder)
            })
        };
        if list.iter().any(is_it) {
            return Ok(false);
        }
        if list.len() >= MAX_FOLDERS {
            return Err(EditError::Refused(format!(
                "There are {MAX_FOLDERS} locations already, which is the most there can be."
            )));
        }
        list.push(written.to_owned());
        Ok(true)
    })
}

/// [`remove_folder`] in given files. A folder that is no location changes
/// nothing.
///
/// # Errors
/// [`EditError`] says why nothing was written.
pub fn remove_folder_in(
    sources: &Sources,
    home: Option<&Path>,
    folder: &Path,
) -> Result<(), EditError> {
    let gone = paths::key(&paths::tidy(folder));
    edit_folders(sources, |list| {
        let before = list.len();
        list.retain(|l| paths::expand(l, home).is_none_or(|p| paths::key(&p) != gone));
        Ok(list.len() != before)
    })
}

/// What a file sets `folders` to.
enum Set {
    /// It does not.
    No,
    /// To this list.
    To(Vec<String>),
    /// To something that is not a list of texts.
    Other,
}

fn folders_of(text: &str) -> Result<Set, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let table: toml::Table =
        toml::from_str(text).map_err(|e| text::clean(e.message(), text::SUBJECT))?;
    let value = table
        .get("plugin")
        .and_then(|p| p.get(PLUGIN_ID))
        .and_then(|p| p.get("folders"));
    Ok(match value {
        None => Set::No,
        Some(toml::Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .map_or(Set::Other, Set::To),
        Some(_) => Set::Other,
    })
}

fn from_edit(e: edit::EditError) -> EditError {
    match e {
        edit::EditError::NotRegularFile(p) => EditError::NotRegularFile(p),
        edit::EditError::Io(e) => EditError::Io(text::clean(&e.to_string(), text::SUBJECT)),
        e => EditError::DoesNotLoad(text::clean(&e.to_string(), 2 * text::SUBJECT)),
    }
}

/// Reads the list, lets `change` change it (false: nothing to write) and
/// writes the file, again from the start when somebody else wrote it
/// meanwhile. The window's own saves go another way: they would write the
/// list they read, and lose a folder added in between.
fn edit_folders(
    sources: &Sources,
    mut change: impl FnMut(&mut Vec<String>) -> Result<bool, EditError>,
) -> Result<(), EditError> {
    let Some(user) = sources.user.clone() else {
        return Err(EditError::Io(
            "This account has no configuration folder.".to_owned(),
        ));
    };
    for _ in 0..TRIES {
        // Before the file is read: a link is never written through.
        match std::fs::symlink_metadata(&user) {
            Ok(m) if !m.is_file() => return Err(EditError::NotRegularFile(user)),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(EditError::Io(text::clean(&e.to_string(), text::SUBJECT)));
            }
            _ => {}
        }
        let file = edit::read_config_file(&user).map_err(from_edit)?;
        let loaded =
            crabitty_config::load(sources).map_err(|r| EditError::DoesNotLoad(first_error(&r)))?;
        if let Some(local) = sources.local_file() {
            let text = edit::read_config_file(&local).map_err(from_edit)?.text;
            if !matches!(folders_of(&text), Ok(Set::No)) {
                return Err(EditError::LocalOverrides(local));
            }
        }
        let mut list = match folders_of(&file.text).map_err(EditError::DoesNotLoad)? {
            Set::To(l) => l,
            // The list in force comes from the system's file; the
            // person's own then replaces it, so it starts from it.
            Set::No => match loaded
                .config
                .plugin
                .get(PLUGIN_ID)
                .and_then(|t| t.get("folders"))
            {
                Some(PluginValue::StringList(l)) => l.clone(),
                _ => Vec::new(),
            },
            Set::Other => {
                return Err(EditError::Refused(
                    "The configuration file sets the locations to something that is not a list of paths."
                        .to_owned(),
                ));
            }
        };
        if !change(&mut list)? {
            return Ok(());
        }
        let value = toml::Value::Array(list.into_iter().map(toml::Value::String).collect());
        let edits = [Edit::set_in(&["plugin", PLUGIN_ID, "folders"], value)];
        match edit::write_user_file(&user, file.stamp, &edits) {
            Ok(_) => return Ok(()),
            Err(edit::EditError::Changed) => {}
            Err(e) => return Err(from_edit(e)),
        }
    }
    Err(EditError::KeptChanging)
}

/// Calls `changed` (from another thread) whenever the config file changed
/// and loads again. Keep the returned value alive.
pub fn watch(changed: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
    watch_in(Sources::platform_default(None), changed)
}

/// [`watch`] for given files.
#[must_use]
pub fn watch_in(sources: Sources, changed: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
    let current = crabitty_config::load(&sources).map_or_else(|_| Config::default(), |l| l.config);
    let watcher = Watcher::spawn(
        sources,
        current,
        Box::new(move |event| {
            if matches!(event, ReloadEvent::Applied { .. }) {
                changed();
            }
        }),
    )
    .ok()?;
    Some(Box::new(watcher))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::files::testing::Temp;

    fn sources(t: &Temp) -> Sources {
        Sources {
            user: Some(t.path().join("config").join("config.toml")),
            ..Sources::default()
        }
    }

    fn read(t: &Temp) -> String {
        std::fs::read_to_string(t.path().join("config").join("config.toml")).expect("the file")
    }

    fn quoted(p: &Path) -> String {
        PluginValue::String(p.to_str().expect("text").to_owned()).to_toml_text()
    }

    // Broken, a setting nobody touched would not have the value the
    // settings card shows, or one could not be set at all.
    #[test]
    fn defaults_and_ranges() {
        for s in &page().settings {
            assert!(s.default_value().is_some(), "{}", s.key);
        }
        let skip = [
            "node_modules",
            "target",
            "vendor",
            "dist",
            "build",
            ".cache",
            ".venv",
        ];
        assert_eq!(
            Settings::default(),
            Settings {
                folders: vec![],
                depth: 4,
                skip: skip.map(str::to_owned).to_vec(),
                editor: vec![],
                open_with: vec![],
                open_in: OpenIn::Tab,
                fetch: false,
                fetch_minutes: 15,
                github: true,
                agents_on: true,
                history_on: true,
            }
        );
    }

    // Broken, what the person wrote would not reach the screen, or a value
    // that does not fit would be used or pass without a word.
    #[test]
    fn values_from_the_file() {
        let t = Temp::new("settings");
        let home = t.dir("home");
        let other = t.dir("other");
        t.file(
            "config/config.toml",
            &format!(
                "[plugins]\ndisabled = [\"io.zerkersec.agents\"]\n\
                 [plugin.\"{PLUGIN_ID}\"]\n\
                 folders = [\"~/code\", {0}, \"~/code/../code/\", \"relative\"]\n\
                 depth = 9\nskip = [\"x\", \" \"]\neditor = \"nvim -p\"\n\
                 open_with = [\"lazygit\", \"  \", \"\\\"a b\\\" c\"]\n\
                 open_in = \"here\"\nfetch = true\nfetch_minutes = 60\ngithub = false\n",
                quoted(&other)
            ),
        );
        let (s, notes) = Settings::load_from(&sources(&t), Some(&home));
        assert_eq!(s.folders, [home.join("code"), other]);
        assert_eq!(s.depth, 4, "9 does not fit");
        assert_eq!(s.skip, ["x"]);
        assert_eq!(s.editor, ["nvim", "-p"]);
        assert_eq!(
            s.open_with,
            [vec!["lazygit".to_owned()], vec!["a b".into(), "c".into()]]
        );
        assert_eq!(
            (s.open_in, s.fetch, s.fetch_minutes),
            (OpenIn::Here, true, 60)
        );
        assert!(!s.github && !s.agents_on && s.history_on);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("depth") && notes[1].contains("relative"));

        t.file("config/config.toml", "[plugins]\nenabled = false\n");
        let (s, _) = Settings::load_from(&sources(&t), None);
        assert!(!s.agents_on && !s.history_on);
        t.file("config/config.toml", "nonsense = = 1\n");
        let (s, notes) = Settings::load_from(&sources(&t), None);
        assert_eq!((s, notes.len()), (Settings::default(), 1));
    }

    // Broken, hundreds of locations would be read, or the 65th would be
    // dropped without a word.
    #[test]
    fn at_most_64_locations() {
        let t = Temp::new("settings64");
        let list: Vec<String> = (0..70)
            .map(|i| quoted(&t.path().join(format!("f{i}"))))
            .collect();
        t.file(
            "config/config.toml",
            &format!(
                "[plugin.\"{PLUGIN_ID}\"]\nfolders = [{}]\n",
                list.join(", ")
            ),
        );
        let (s, notes) = Settings::load_from(&sources(&t), None);
        assert_eq!((s.folders.len(), notes.len()), (64, 1));
        let new = t.dir("new");
        let e = add_folder_in(&sources(&t), None, &new);
        assert!(matches!(e, Err(EditError::Refused(_))), "{e:?}");
    }

    // Broken, adding a location would lose the person's comments, other
    // settings or the locations they have.
    #[test]
    fn locations_are_added_and_removed_in_place() {
        let t = Temp::new("edit");
        let (one, two) = (t.dir("one"), t.dir("two"));
        let s = sources(&t);
        // No file yet, nor its folder.
        add_folder_in(&s, None, &one).expect("added");
        add_folder_in(&s, None, &one).expect("already there");
        let (got, _) = Settings::load_from(&s, None);
        assert_eq!(got.folders, std::slice::from_ref(&one));

        t.file(
            "config/config.toml",
            &format!(
                "# mine\n[plugin.\"{PLUGIN_ID}\"]\ndepth = 2 # few\nfolders = [\"~/home\", {}]\n",
                quoted(&one)
            ),
        );
        add_folder_in(&s, Some(t.path()), &two).expect("added");
        let text = read(&t);
        assert!(text.contains("# mine") && text.contains("depth = 2 # few"));
        assert!(text.contains("~/home"), "as the person wrote it");
        let (got, _) = Settings::load_from(&s, Some(t.path()));
        assert_eq!(
            got.folders,
            [t.path().join("home"), one.clone(), two.clone()]
        );
        remove_folder_in(&s, Some(t.path()), &t.path().join("home")).expect("removed");
        remove_folder_in(&s, Some(t.path()), &one).expect("removed");
        remove_folder_in(&s, Some(t.path()), &one).expect("nothing to do");
        let (got, _) = Settings::load_from(&s, None);
        assert_eq!(got.folders, [two]);

        for bad in [
            PathBuf::from("rel"),
            t.path().join("none"),
            t.file("f", "x"),
        ] {
            let e = add_folder_in(&s, None, &bad);
            assert!(matches!(e, Err(EditError::Refused(_))), "{bad:?}");
        }
    }

    // Broken, the screen would say "added" and nothing would change, or
    // write over a file the person must mend first.
    #[test]
    fn the_edit_that_would_have_no_effect_is_refused() {
        let t = Temp::new("edit2");
        let one = t.dir("one");
        let s = sources(&t);
        let local = t.file(
            "config/local.toml",
            &format!("[plugin.\"{PLUGIN_ID}\"]\nfolders = []\n"),
        );
        assert_eq!(
            add_folder_in(&s, None, &one),
            Err(EditError::LocalOverrides(local))
        );
        // Another key there does not matter.
        t.file(
            "config/local.toml",
            &format!("[plugin.\"{PLUGIN_ID}\"]\ndepth = 3\n"),
        );
        add_folder_in(&s, None, &one).expect("added");

        let broken = "[plugin\n";
        t.file("config/config.toml", broken);
        let e = add_folder_in(&s, None, &one);
        assert!(matches!(e, Err(EditError::DoesNotLoad(_))), "{e:?}");
        assert_eq!(read(&t), broken);
        let odd = format!("[plugin.\"{PLUGIN_ID}\"]\nfolders = \"x\"\n");
        t.file("config/config.toml", &odd);
        let e = remove_folder_in(&s, None, &one);
        assert!(matches!(e, Err(EditError::Refused(_))), "{e:?}");
        assert_eq!(read(&t), odd);
    }

    // Broken, a settings file kept in a repository of its own and linked
    // from here would be replaced by a plain file.
    #[cfg(unix)]
    #[test]
    fn a_linked_file_is_left_alone() {
        let t = Temp::new("edit3");
        let one = t.dir("one");
        let real = t.file("dots/config.toml", "# mine\n");
        t.dir("config");
        let link = t.path().join("config/config.toml");
        std::os::unix::fs::symlink(&real, &link).expect("a link");
        assert_eq!(
            add_folder_in(&sources(&t), None, &one),
            Err(EditError::NotRegularFile(link.clone()))
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("there")
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).expect("there"), "# mine\n");
    }

    // Broken, a folder added by another program between our reading and
    // our writing would be lost.
    #[test]
    fn a_folder_added_in_between_stays() {
        let t = Temp::new("edit4");
        let (one, two) = (t.dir("one"), t.dir("two"));
        let s = sources(&t);
        let mut other_wrote = false;
        let written = two.to_str().expect("text").to_owned();
        edit_folders(&s, |list| {
            if !other_wrote {
                other_wrote = true;
                add_folder_in(&s, None, &one)?;
            }
            list.push(written.clone());
            Ok(true)
        })
        .expect("written at the second try");
        let (got, _) = Settings::load_from(&s, None);
        assert_eq!(got.folders, [one.clone(), two]);

        // A file that never stays still is given up on, and said.
        let mut n = 0;
        let user = s.user.clone().expect("a file");
        let e = edit_folders(&s, |list| {
            n += 1;
            std::fs::write(&user, format!("# {n}\n")).expect("written");
            list.clear();
            list.push(written.clone());
            Ok(true)
        });
        assert_eq!((e, n), (Err(EditError::KeptChanging), TRIES));
    }

    // Broken, a change in the settings card would reach the screen only
    // after it was started again.
    #[test]
    fn a_change_of_the_file_is_told() {
        let t = Temp::new("watch");
        t.file("config/config.toml", "");
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let keep = watch_in(
            sources(&t),
            Box::new(move || {
                let _ = tx.lock().expect("not poisoned").send(());
            }),
        );
        if keep.is_none() {
            println!("skipping: this system gives no watcher here");
            return;
        }
        add_folder_in(&sources(&t), None, &t.dir("one")).expect("added");
        rx.recv_timeout(std::time::Duration::from_secs(20))
            .expect("told of the change");
    }

    // Broken, a program with a space in its path could not be named, or a
    // shell's words would mean something.
    #[test]
    fn command_lines_are_split_without_a_shell() {
        assert_eq!(split_line("  code   -n  "), ["code", "-n"]);
        assert_eq!(
            split_line(r#""C:\Program Files\x.exe" -a"#),
            [r"C:\Program Files\x.exe", "-a"]
        );
        assert_eq!(split_line("a $(b); c"), ["a", "$(b);", "c"]);
        assert_eq!(split_line(r#"a "" b"#), ["a", "", "b"]);
        for none in ["", "   ", "\"\"", "\"\" x"] {
            assert!(split_line(none).is_empty(), "{none:?}");
        }
    }
}
