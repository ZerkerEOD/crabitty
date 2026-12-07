//! The reference config file: every setting and every default key binding
//! of a system, written out as comments under real table headers, so that
//! a person who opens their config file finds there everything the
//! program tells them to edit there.
//!
//! [`reference_text`] builds it from the shipped example
//! (`crabitty_config::EXAMPLE_CONFIG`, which holds what each key does and
//! its default): an opening block of its own, then the example's tables
//! with every key's line commented out (`edit::commented_out`), then a
//! `[keybinds]` table listing the default keys of the system asked for
//! ([`default_bindings_for`]: on macOS the menu bar's Command keys too) and
//! the actions that have none. The example's own `[keybinds]` list is
//! Linux's, for reading in the source; the reference is built per system.
//!
//! Each setting's comment in the example ends with `(live)`,
//! `(new-surface)` or `(restart)`; the reference replaces that by the words
//! of [`When::short`] for the setting, which say what the settings table
//! says (the row's hint in the settings window says the same), and the
//! opening block's legend explains the words it uses. A test holds the
//! example's tags to the table.
//!
//! A file that does not exist starts as the reference; a file that exists
//! is filled in from it (`edit::fill_in`: what it lacks is added as
//! comments, and no line of it is changed or removed) when the program
//! opens it for the person ([`prepare_config_file`]) and when the settings
//! window saves into it (`instance::apply_edits_to`). Never when the
//! program starts, and never by the daemon.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use crabitty_config::edit::{self, EditError, Filled};

use super::When;
use crate::action::{ArgKind, BUILTIN_ACTIONS};
use crate::keybind::{System, menu_chords};

/// The line of the example where its key bindings start: the example's
/// text before it is the settings part of the reference.
const KEYS_BANNER: &str =
    "# ---------------------------------------------------------------- keys\n";

/// Widest line of the prose the reference writes, `# ` included.
const WIDTH: usize = 78;

/// The name a person knows `system` by.
fn system_name(system: System) -> &'static str {
    match system {
        System::Linux => "Linux",
        System::MacOs => "macOS",
        System::Windows => "Windows",
    }
}

/// The first line of every reference config file. Fill-in adds the
/// reference's opening block to a file that does not hold this line, so
/// it stays the same from one version to the next (a new wording would
/// add the block to every file once more).
pub fn first_line() -> String {
    format!(
        "# Your {} settings. A line that starts with # is a comment: it changes",
        crabitty_brand::PRODUCT_NAME
    )
}

/// `text` as comment lines of at most [`WIDTH`] characters, each started
/// with `prefix`.
fn comment_lines(out: &mut String, prefix: &str, text: &str) {
    let mut line = String::new();
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        if !line.is_empty() && prefix.len() + line.len() + 1 + word.len() > WIDTH {
            let _ = writeln!(out, "{prefix}{line}");
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        let _ = writeln!(out, "{prefix}{line}");
    }
}

/// The opening block: what the file is, how to use it, that the program
/// adds and never changes, where the file is on `system`, how the layers
/// work, and the legend of the words that end each setting's comment
/// (those of `used`).
fn head(system: System, used: &BTreeSet<When>) -> String {
    let product = crabitty_brand::PRODUCT_NAME;
    let dir = crabitty_brand::DIR_NAME;
    let env = format!("{}_CONFIG", crabitty_brand::ENV_PREFIX);
    let mut s = first_line();
    s.push('\n');
    s.push_str("# nothing.\n#\n");
    comment_lines(
        &mut s,
        "# ",
        &format!(
            "Below, every setting is written out as a comment beside its default value, \
             under the [section] it belongs to, with a line on what it does, and every \
             default key binding of {} is listed under [keybinds]. To use a setting, remove \
             the # at the start of its line and change the value: the [section] line above \
             it is already in force. Settings you change in the Settings window are written \
             here too, as lines without a #.",
            system_name(system)
        ),
    );
    s.push_str("#\n");
    comment_lines(
        &mut s,
        "# ",
        &format!(
            "When {product} opens this file for you or saves a setting into it, it adds the \
             settings and key bindings the file does not mention yet, as comments. It never \
             changes or removes a line that is here, so a commented line shows the default \
             of the version that wrote it."
        ),
    );
    s.push_str("#\n# Where this file is (the first of these that is set wins):\n");
    s.push_str("#   --config PATH on the command line\n");
    let _ = writeln!(s, "#   the {env} environment variable");
    match system {
        System::Windows => {
            let _ = writeln!(s, "#   %APPDATA%\\{dir}\\config.toml");
            s.push_str("# A file for the whole computer is read first and this file is layered\n");
            s.push_str("# over it:\n");
            let _ = writeln!(s, "#   %PROGRAMDATA%\\{dir}\\config.toml");
        }
        System::Linux | System::MacOs => {
            let _ = writeln!(
                s,
                "#   $XDG_CONFIG_HOME/{dir}/config.toml (else ~/.config/{dir}/config.toml)"
            );
            s.push_str("# A file for the whole computer is read first and this file is layered\n");
            s.push_str("# over it:\n");
            let _ = writeln!(
                s,
                "#   /etc/xdg/{dir}/config.toml (the first folder of XDG_CONFIG_DIRS)"
            );
        }
    }
    s.push_str("#\n");
    s.push_str("# Settings for this device only go in local.toml next to this file: it is\n");
    s.push_str("# layered over this file, has the same form, and is never synced. Options\n");
    s.push_str("# on the command line come last, each a key and a value written as in this\n");
    s.push_str("# file, for example:\n");
    s.push_str("#   -o font.size=13 -o 'colors.background=\"#101010\"'\n#\n");
    comment_lines(
        &mut s,
        "# ",
        "Tables merge key by key; lists and single values replace. Unknown keys are \
         reported as warnings and left out; a wrong type or a value out of range rejects \
         the whole file, and the settings before it stay in force. The file is read again \
         when it is saved. Paths and arguments are used as written: no `~`, `$VAR` or other \
         expansion.",
    );
    s.push_str("#\n# What each setting does ends with when a change of it takes effect:\n");
    let width = used.iter().map(|w| w.short().len()).max().unwrap_or(0);
    for w in used {
        let short = w.short();
        let legend = w.legend();
        // A legend too long for one line goes on under its words.
        if 4 + width + 2 + legend.len() <= WIDTH {
            let _ = writeln!(s, "#   {short:<width$}  {legend}");
        } else {
            let _ = writeln!(s, "#   {short}");
            comment_lines(&mut s, "#       ", legend);
        }
    }
    s
}

/// The words of the example's comments that say when a change of the
/// setting below takes effect, each with the scope it stands for.
const TAGS: [(&str, crabitty_config::ApplyScope); 3] = [
    ("(live)", crabitty_config::ApplyScope::Live),
    ("(new-surface)", crabitty_config::ApplyScope::NewSurface),
    ("(restart)", crabitty_config::ApplyScope::Restart),
];

/// The tag a line ends with, and where it starts.
fn tag_at_end(line: &str) -> Option<(usize, &'static str)> {
    let t = line.trim_end();
    TAGS.iter()
        .find(|(tag, _)| t.ends_with(tag))
        .map(|(tag, _)| (t.len() - tag.len(), *tag))
}

/// A run of comment lines that describes settings (the lines since a
/// blank line, a table header or a key), with the dotted paths of the
/// settings it describes: the key that follows it and the keys straight
/// after that one, or a commented example table that follows it
/// (`# [profile.work]`). A key with no comment above it and no key
/// straight before it has a run of `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Described {
    /// The first and the last line of the run (indices into the lines).
    lines: Option<(usize, usize)>,
    /// The paths it describes.
    paths: Vec<String>,
}

/// Whether `line` holds only white space.
fn blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// The text after the `#` of a comment line; `None` for any other line.
fn comment_body(line: &str) -> Option<&str> {
    line.trim_start().strip_prefix('#')
}

/// One key at the start of `s` (bare, or a basic or literal string) and
/// the rest.
fn one_key(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    if let Some(rest) = s.strip_prefix('"') {
        // A basic string: a backslash takes the next character with it
        // (the prefix key `"\""` is a double quote).
        let mut key = String::new();
        let mut chars = rest.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => return Some((key, &rest[i + 1..])),
                '\\' => key.push(chars.next()?.1),
                c => key.push(c),
            }
        }
        return None;
    }
    if let Some(rest) = s.strip_prefix('\'') {
        let end = rest.find('\'')?;
        return Some((rest[..end].to_owned(), &rest[end + 1..]));
    }
    let end = s
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(s.len());
    (end > 0).then(|| (s[..end].to_owned(), &s[end..]))
}

/// A dotted key at the start of `s` and the rest.
fn dotted(s: &str) -> Option<(Vec<String>, &str)> {
    let (first, mut rest) = one_key(s)?;
    let mut path = vec![first];
    while let Some(r) = rest.trim_start().strip_prefix('.') {
        let (k, r) = one_key(r)?;
        path.push(k);
        rest = r;
    }
    Some((path, rest))
}

/// A key line (`key = value`): its dotted key and the value's text.
fn key_line(s: &str) -> Option<(Vec<String>, &str)> {
    let (path, rest) = dotted(s)?;
    let rest = rest.trim_start().strip_prefix('=')?;
    (!rest.starts_with('=')).then_some((path, rest))
}

/// A table header on a line of its own (`[a.b]` or `[[a.b]]`, nothing
/// after it but a comment): its path.
fn header(s: &str) -> Option<Vec<String>> {
    let s = s.trim();
    let (inner, rest) = if let Some(r) = s.strip_prefix("[[") {
        let end = r.find("]]")?;
        (&r[..end], &r[end + 2..])
    } else {
        let r = s.strip_prefix('[')?;
        let end = r.find(']')?;
        (&r[..end], &r[end + 1..])
    };
    let rest = rest.trim();
    if !(rest.is_empty() || rest.starts_with('#')) {
        return None;
    }
    let (path, after) = dotted(inner)?;
    after.trim().is_empty().then_some(path)
}

/// Brackets a value's text opens less those it closes, outside strings
/// and before a comment.
fn depth(value: &str) -> i64 {
    let mut d = 0i64;
    let mut chars = value.chars();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some('"') if c == '\\' => {
                chars.next();
            }
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                '"' | '\'' => quote = Some(c),
                '#' => break,
                '[' | '{' => d += 1,
                ']' | '}' => d -= 1,
                _ => {}
            },
        }
    }
    d
}

/// The runs of `lines` that describe settings ([`Described`]), in order.
fn described(lines: &[&str]) -> Vec<Described> {
    let mut out: Vec<Described> = Vec::new();
    let mut table: Vec<String> = Vec::new();
    let mut held: Option<(usize, usize)> = None;
    // The last run a key took: the keys straight after it share it.
    let mut group: Option<usize> = None;
    let mut open = 0i64;
    let mut in_example = false;
    for (i, line) in lines.iter().enumerate() {
        if open > 0 {
            let text = comment_body(line).unwrap_or(line);
            open = (open + depth(text)).max(0);
            continue;
        }
        if blank(line) {
            held = None;
            group = None;
            in_example = false;
            continue;
        }
        if in_example {
            continue;
        }
        let (body, commented) = match comment_body(line) {
            Some(b) => (b, true),
            None => (*line, false),
        };
        if let Some(path) = header(body) {
            if commented {
                // A commented example table: described by the run above.
                let full = path.join(".");
                if let Some(h) = held.take() {
                    out.push(Described {
                        lines: Some(h),
                        paths: vec![full],
                    });
                }
                in_example = true;
            } else {
                table = path;
                held = None;
            }
            group = None;
            continue;
        }
        if let Some((key, value)) = key_line(body) {
            let full: Vec<String> = table.iter().cloned().chain(key).collect();
            let full = full.join(".");
            match (held.take(), group) {
                (Some(h), _) => {
                    out.push(Described {
                        lines: Some(h),
                        paths: vec![full],
                    });
                    group = Some(out.len() - 1);
                }
                (None, Some(g)) => out[g].paths.push(full),
                (None, None) => out.push(Described {
                    lines: None,
                    paths: vec![full],
                }),
            }
            open = depth(value).max(0);
            continue;
        }
        if commented {
            held = Some(held.map_or((i, i), |(first, _)| (first, i)));
            group = None;
        } else {
            held = None;
            group = None;
        }
    }
    out
}

/// `text` (the example's settings, commented out) with the tag at the end
/// of each setting's comment replaced by the words of [`When::short`] for
/// that setting, and the cases it used.
fn with_when(text: &str) -> (String, BTreeSet<When>) {
    let lines: Vec<&str> = text.lines().collect();
    let mut replaced: Vec<Option<Vec<String>>> = vec![None; lines.len()];
    let mut used = BTreeSet::new();
    for d in described(&lines) {
        let (Some((_, last)), Some(path)) = (d.lines, d.paths.first()) else {
            continue;
        };
        let Some(when) = When::of_path(path) else {
            continue;
        };
        let Some((at, _)) = tag_at_end(lines[last]) else {
            continue;
        };
        used.insert(when);
        let before = lines[last][..at].trim_end();
        let one = format!("{before} {}", when.short());
        replaced[last] = Some(if one.len() <= WIDTH || before == "#" {
            vec![if before == "#" {
                format!("# {}", when.short())
            } else {
                one
            }]
        } else {
            vec![before.to_owned(), format!("# {}", when.short())]
        });
    }
    let mut out = String::with_capacity(text.len() + text.len() / 16);
    for (i, line) in lines.iter().enumerate() {
        match &replaced[i] {
            Some(new) => {
                for l in new {
                    out.push_str(l);
                    out.push('\n');
                }
            }
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    if !text.ends_with('\n') {
        out.pop();
    }
    (out, used)
}

/// The settings part of the shipped example: after its own opening block
/// (up to the first blank line) and before its key bindings.
fn example_settings() -> &'static str {
    let ex = crabitty_config::EXAMPLE_CONFIG;
    let start = ex.find("\n\n").map_or(0, |i| i + 2);
    let end = ex.find(KEYS_BANNER).unwrap_or(ex.len()).max(start);
    &ex[start..end]
}

/// Whether the setting at the dotted `path` does something on `system`
/// (a key the settings table does not know does: it is no setting of one
/// system).
fn acts_on(path: &str, system: System) -> bool {
    crabitty_config::setting(path).is_none_or(|s| s.systems.has(system.in_config()))
}

/// The settings part of the example for `system`: without the settings
/// that do nothing there (the settings table says which), so that the
/// config file of a system lists what can be set on it. Such a key still
/// loads everywhere: a file brought over from another system keeps its
/// line.
fn settings_of(system: System) -> String {
    edit::without_keys(example_settings(), |path| !acts_on(path, system))
}

/// `s` as a TOML basic string.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// When a changed key binding takes effect.
fn keybinds_when() -> When {
    When::of_path("keybinds").unwrap_or(When::AtOnce)
}

/// How an action without a default key is named in the list of them: its
/// id, with the argument it takes when it needs one to be useful.
fn unbound_name(id: &str, arg: ArgKind) -> String {
    match arg {
        ArgKind::TabIndex => format!("{id} ({id}:3 or {id}:last)"),
        ArgKind::Direction => format!("{id} (with :left, :right, :up or :down)"),
        ArgKind::Theme => format!("{id} ({id}:NAME)"),
        _ => id.to_owned(),
    }
}

/// The `[keybinds]` table of `system`: what it does, every default binding
/// commented out (the registry's in table order, then the menu bar's), and
/// the actions without a default key.
fn keybinds_section(system: System) -> String {
    let mut s = String::from("[keybinds]\n");
    comment_lines(
        &mut s,
        "# ",
        &format!(
            "The default key bindings of {}, commented out: this is what the keys do \
             without this table. Remove the # of a line to keep its binding as it is or to \
             give its key another action, write \"none\" as the action to remove the \
             binding, or add lines of your own. Modifiers: ctrl, shift, alt and super \
             (Command on macOS). An action may take an argument after a colon, such as \
             \"new_tab:work\" or \"goto_tab:3\". Every action is also in the command palette. \
             {}",
            system_name(system),
            keybinds_when().short()
        ),
    );
    let mut unbound = Vec::new();
    for spec in BUILTIN_ACTIONS {
        let chords = spec.chords_on(system);
        for chord in chords {
            let _ = writeln!(s, "# {} = {}", quoted(chord), quoted(spec.id));
        }
        let in_menu = menu_chords(system).iter().any(|(_, id)| *id == spec.id);
        if chords.is_empty() && !in_menu && spec.id != "none" {
            unbound.push(unbound_name(spec.id, spec.arg));
        }
    }
    let menu = menu_chords(system);
    if !menu.is_empty() {
        s.push_str("# The Command keys of the menu bar:\n");
        for (chord, id) in menu {
            let _ = writeln!(s, "# {} = {}", quoted(chord), quoted(id));
        }
    }
    if !unbound.is_empty() {
        s.push_str("\n# Actions without a default key, to bind as you wish:\n");
        comment_lines(&mut s, "#   ", &format!("{}.", unbound.join(", ")));
    }
    s
}

/// The reference config file of `system`: every table of the settings as
/// a real header, each key that does something on `system` commented out
/// beside its default with what it does, the example blocks of the tables that are edited only here
/// (profiles, notification rules, channels and triggers, the status bar's
/// commands, SSH hosts, plugin settings) commented out whole, the terminal
/// client's prefix keys and the default key bindings of `system`. Loaded
/// as it is, it gives the default settings.
pub fn reference_text(system: System) -> String {
    let (settings, mut used) = with_when(&edit::commented_out(&settings_of(system)));
    used.insert(keybinds_when());
    let keys = keybinds_section(system);
    let opening = head(system, &used);
    let mut s = String::with_capacity(opening.len() + settings.len() + keys.len() + 1);
    s.push_str(&opening);
    s.push('\n');
    s.push_str(&settings);
    s.push_str(&keys);
    s
}

/// What [`prepare_config_file`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prepared {
    /// There was no file: it was made (with its folder), holding the
    /// reference of this system.
    Created,
    /// The settings and keys the file did not mention were added to it.
    FilledIn,
    /// Nothing needed adding, or the file does not load or is not TOML
    /// (it is left for the person to mend; the loader's own message says
    /// what is wrong).
    AsItWas,
}

/// Why the config file could not be brought up to date. It is opened all
/// the same; [`Display`](std::fmt::Display) gives the sentence a person
/// reads, where the errors of "Open Config File" show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrepareError {
    /// Over the size every config file is held to.
    TooLarge,
    /// A link, a folder or another file that is not a plain one: the
    /// program never writes through or over one.
    NotAFile,
    /// Somebody saved it while the lines were being added.
    Changed,
    /// It did not exist and could not be made (the reason, from the
    /// system).
    CannotCreate(String),
    /// It could not be read or written (the reason).
    CannotWrite(String),
}

/// The start of the sentences of [`PrepareError`] for a file that exists.
const NOT_ADDED: &str = "The settings your config file does not mention yet were not added to it";

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(
                f,
                "{NOT_ADDED}: the file is larger than {} MiB.",
                edit::MAX_CONFIG_BYTES / (1024 * 1024)
            ),
            Self::NotAFile => write!(
                f,
                "{NOT_ADDED}: it is a link or not a plain file, and {} never writes to such a \
                 file. `{} config reference` prints them.",
                crabitty_brand::PRODUCT_NAME,
                crabitty_brand::HELPER_BINARY_NAME
            ),
            Self::Changed => write!(
                f,
                "{NOT_ADDED}: it changed while they were being added. Open it again to add \
                 them."
            ),
            Self::CannotCreate(e) => {
                write!(
                    f,
                    "Your config file could not be made: {}.",
                    e.trim_end_matches('.')
                )
            }
            Self::CannotWrite(e) => write!(f, "{NOT_ADDED}: {}.", e.trim_end_matches('.')),
        }
    }
}

impl std::error::Error for PrepareError {}

/// Makes the config file at `path` ready for a person to open: when it
/// does not exist, it is made (and its folder) holding the reference of
/// this system ([`reference_text`]); when it exists, what it lacks of the
/// reference is added to it as comments (`edit::fill_in_file`), replacing
/// it atomically and only when nobody saved it in between. A file over the
/// size cap, a link or another file that is not a plain one, and a file
/// that cannot be written are left alone and the error says why; a file
/// that does not load is left alone without an error. Every window and
/// settings window calls this before it opens the file.
pub fn prepare_config_file(path: &Path) -> Result<Prepared, PrepareError> {
    let existed = match std::fs::symlink_metadata(path) {
        Ok(m) => {
            if m.is_file() && m.len() > edit::MAX_CONFIG_BYTES {
                return Err(PrepareError::TooLarge);
            }
            true
        }
        Err(_) => false,
    };
    match edit::fill_in_file(path, &reference_text(System::current())) {
        Ok(Filled::Created) => Ok(Prepared::Created),
        Ok(Filled::FilledIn) => Ok(Prepared::FilledIn),
        Ok(Filled::Unchanged) | Err(EditError::Unparsable(_)) => Ok(Prepared::AsItWas),
        Err(EditError::NotRegularFile(_)) => Err(PrepareError::NotAFile),
        Err(EditError::Changed) => Err(PrepareError::Changed),
        Err(e) if existed => Err(PrepareError::CannotWrite(e.to_string())),
        Err(e) => Err(PrepareError::CannotCreate(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crabitty_config::edit::fill_in;
    use crabitty_config::{ActionRef, Config, Layer, parse_str};

    use super::*;
    use crate::keybind::{Chord, default_bindings_for};

    const SYSTEMS: [System; 3] = [System::Linux, System::MacOs, System::Windows];

    /// The six lines the settings window wrote for a person who changed
    /// the theme and the window's look.
    const SIX_LINES: &str = "theme = \"crab-crimson\"\n\n[window]\nstyle = \"glass\"\nblur = false\nbackdrop = \"auto\"\n";

    fn loaded(text: &str) -> crabitty_config::Loaded {
        parse_str(text, Layer::User).unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
    }

    /// The real `[table]` header lines of `text`.
    fn headers(text: &str) -> Vec<&str> {
        text.lines().filter(|l| l.starts_with('[')).collect()
    }

    /// The text of the `[keybinds]` table of `text`, up to the end.
    fn keybinds(text: &str) -> &str {
        let at = text.find("\n[keybinds]\n").expect("a [keybinds] table");
        &text[at + 1..]
    }

    /// The bindings a `[keybinds]` table lists commented out, in order.
    fn listed_bindings(section: &str) -> Vec<(Chord, ActionRef)> {
        section
            .lines()
            .filter_map(|l| l.strip_prefix("# \""))
            .filter(|rest| rest.contains("\" = \""))
            .map(|rest| {
                let line = format!("\"{rest}");
                let t: toml::Table = toml::from_str(&line).expect(&line);
                let (k, v) = t.into_iter().next().expect("one key");
                (
                    Chord::parse(&k).expect(&k),
                    ActionRef::parse(v.as_str().expect("an action")).expect(&line),
                )
            })
            .collect()
    }

    /// Broken, this shows the file a person gets setting something (a line
    /// left in force), failing to load, not saying in its first line what
    /// a comment is, or holding a line that is neither a comment nor a
    /// table header.
    #[test]
    fn the_reference_loads_as_the_defaults() {
        for system in SYSTEMS {
            let text = reference_text(system);
            assert!(text.starts_with(&first_line()), "{system:?}");
            for line in text.lines() {
                let t = line.trim_start();
                assert!(
                    t.is_empty() || t.starts_with('#') || t.starts_with('['),
                    "{system:?}: {line:?}"
                );
            }
            let l = loaded(&text);
            assert!(l.warnings.is_empty(), "{system:?}: {:#?}", l.warnings);
            assert_eq!(l.config, Config::default(), "{system:?}");
            // Nothing to add to it: a file made from it is left as it is.
            assert_eq!(fill_in(&text, &text), text, "{system:?}");
        }
    }

    /// Broken, this shows a table written as a comment (so that a key
    /// uncommented under it lands in the table above), a table missing
    /// from the reference, or a table that does not load as the defaults
    /// when it holds nothing.
    #[test]
    fn every_table_is_a_real_header_that_loads_empty_as_the_defaults() {
        let example: BTreeSet<&str> = headers(crabitty_config::EXAMPLE_CONFIG)
            .into_iter()
            .collect();
        assert!(example.contains("[client.prefix_keys]"));
        for system in SYSTEMS {
            let text = reference_text(system);
            let ours = headers(&text);
            assert_eq!(ours.iter().copied().collect::<BTreeSet<_>>(), example);
            assert_eq!(ours.len(), example.len(), "{system:?}: a table twice");
            for h in ours {
                assert!(!h.starts_with("[["), "{h}");
                let l = loaded(h);
                assert!(l.warnings.is_empty(), "{h}: {:#?}", l.warnings);
                assert_eq!(l.config, Config::default(), "{h}");
            }
        }
    }

    /// The settings that do nothing on `system`, as the settings table has
    /// them: each with its line in the example.
    fn only_elsewhere(system: System) -> Vec<(&'static str, &'static str)> {
        [
            ("window.backdrop", "backdrop = \"auto\""),
            ("window.option_as_meta", "option_as_meta = \"none\""),
            ("shell.login", "login = false"),
        ]
        .into_iter()
        .filter(|(path, _)| !acts_on(path, system))
        .collect()
    }

    /// Broken, this shows a Mac's or Windows' setting in the config file
    /// of Linux ("Why do I see mac options on a linux system?"), a setting of this system missing from its
    /// file, the words that describe a left-out setting still there, or the
    /// list here out of step with the settings table.
    #[test]
    fn a_system_lists_only_the_settings_that_act_on_it() {
        use crabitty_config::{SETTINGS, System as S};
        let limited: BTreeSet<&str> = SETTINGS
            .iter()
            .filter(|s| !s.systems.is_all())
            .map(|s| s.path)
            .collect();
        let known: BTreeSet<&str> = ["window.backdrop", "window.option_as_meta", "shell.login"]
            .into_iter()
            .collect();
        assert_eq!(
            limited, known,
            "a setting of some systems this test does not know"
        );
        let linux = reference_text(System::Linux);
        let mac = reference_text(System::MacOs);
        let windows = reference_text(System::Windows);
        let backdrop = "# backdrop = \"auto\"\n";
        let meta = "# option_as_meta = \"none\"\n";
        let login = "# login = false\n";
        assert!(!linux.contains(backdrop) && !linux.contains("Windows 11 backdrop"));
        assert!(!linux.contains(meta) && !linux.contains("which Option keys"));
        assert!(linux.contains(login));
        assert!(!mac.contains(backdrop) && mac.contains(meta) && mac.contains(login));
        assert!(windows.contains(backdrop) && !windows.contains(meta));
        assert!(!windows.contains(login) && !windows.contains("start as a login shell"));
        // The lines around a left-out setting are whole.
        assert!(
            linux.contains("# blur = false\n# \"solid\" or \"glass\"."),
            "{linux}"
        );
        assert!(linux.contains("# toasts = true\n\n[shell]\n"), "{linux}");
        assert!(
            windows.contains("# args = []\n# Working directory;"),
            "{windows}"
        );
        for system in SYSTEMS {
            assert_eq!(
                system.in_config() == S::current(),
                system == System::current()
            );
        }
    }

    /// Broken, this shows a line a person uncomments failing to load, or
    /// holding another value than the default it shows.
    #[test]
    fn every_key_uncommented_is_its_default() {
        let real: BTreeSet<&str> = crabitty_config::EXAMPLE_CONFIG
            .lines()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && !t.starts_with('#') && !t.starts_with('[')
            })
            .collect();
        for system in SYSTEMS {
            let text = reference_text(system);
            let real: BTreeSet<&str> = real
                .iter()
                .copied()
                .filter(|l| !only_elsewhere(system).iter().any(|(_, line)| line == l))
                .collect();
            let mut found = BTreeSet::new();
            let uncommented: String = text
                .lines()
                .map(|l| match l.strip_prefix("# ") {
                    Some(rest) if real.contains(rest) => {
                        found.insert(rest);
                        format!("{rest}\n")
                    }
                    _ => format!("{l}\n"),
                })
                .collect();
            assert_eq!(found, real, "{system:?}: a key of the example is missing");
            let l = loaded(&uncommented);
            assert!(l.warnings.is_empty(), "{system:?}: {:#?}", l.warnings);
            assert_eq!(l.config, Config::default(), "{system:?}");
        }
    }

    /// Broken, this shows the config file of one system without a default
    /// key of that system (the Mac's Command keys, F1 elsewhere), with one
    /// of another system's, a binding that means something else once
    /// uncommented, or an action of the palette nowhere named.
    #[test]
    fn the_keys_are_every_default_key_of_the_system() {
        for system in SYSTEMS {
            let text = reference_text(system);
            let section = keybinds(&text);
            assert_eq!(
                listed_bindings(section),
                default_bindings_for(system),
                "{system:?}"
            );
            assert!(section.contains(system_name(system)), "{system:?}");
            let words: BTreeSet<&str> = section
                .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
                .filter(|w| !w.is_empty())
                .collect();
            for id in crabitty_config::BUILTIN_ACTION_IDS {
                if *id != "none" {
                    assert!(words.contains(id), "{system:?}: {id} is not named");
                }
            }
            // Uncommented, the lines load to exactly those bindings.
            let start = text.len() - section.len();
            let uncommented: String = section
                .lines()
                .map(|l| match l.strip_prefix("# \"") {
                    Some(rest) if rest.contains("\" = \"") => format!("\"{rest}\n"),
                    _ => format!("{l}\n"),
                })
                .collect();
            let l = loaded(&format!("{}{uncommented}", &text[..start]));
            assert!(l.warnings.is_empty(), "{system:?}: {:#?}", l.warnings);
            let got: BTreeSet<(String, String)> = l
                .config
                .keybinds
                .iter()
                .map(|(k, a)| (Chord::parse(k).expect(k).to_string(), a.as_str().to_owned()))
                .collect();
            let want: BTreeSet<(String, String)> = default_bindings_for(system)
                .into_iter()
                .map(|(c, a)| (c.to_string(), a.as_str().to_owned()))
                .collect();
            assert_eq!(got, want, "{system:?}");
            assert_eq!(l.config.keybinds.len(), want.len(), "{system:?}");
        }
        let mac = reference_text(System::MacOs);
        assert!(keybinds(&mac).contains("# \"super+t\" = \"new_tab\"\n"));
        assert!(!keybinds(&mac).contains("# \"f1\" = "));
        let linux = reference_text(System::Linux);
        assert!(!keybinds(&linux).contains("super+t"));
        assert!(keybinds(&linux).contains("# \"f1\" = \"open_help\"\n"));
    }

    /// Broken, this shows the opening lines naming the wrong place for the
    /// file on a system, or no longer saying that the program adds lines
    /// and never changes the person's.
    #[test]
    fn the_opening_block_fits_the_system() {
        let win = reference_text(System::Windows);
        let linux = reference_text(System::Linux);
        let mac = reference_text(System::MacOs);
        let head = |t: &str| t[..t.find("\n\n").expect("a blank line")].to_owned();
        assert!(head(&win).contains("%APPDATA%"));
        assert!(!head(&win).contains("XDG_CONFIG_HOME"));
        for t in [&linux, &mac] {
            assert!(head(t).contains("XDG_CONFIG_HOME"));
            assert!(!head(t).contains("%APPDATA%"));
        }
        for t in [&win, &linux, &mac] {
            let h = head(t);
            assert!(h.contains("never"), "{h}");
            assert!(h.lines().all(|l| l.starts_with('#')), "{h}");
            // Nothing in it reads as a key a person could uncomment.
            for line in h.lines() {
                let rest = line.trim_start_matches(['#', ' ']);
                let key = rest.trim_start_matches(|c: char| {
                    c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'
                });
                assert!(
                    key.len() == rest.len() || !key.trim_start().starts_with('='),
                    "{line}"
                );
            }
        }
    }

    /// The run of comment lines that starts at each line equal to one of
    /// `headers`, uncommented while its lines are TOML (a header, or a key
    /// and a value).
    fn uncomment_runs(text: &str, headers: &[&str]) -> String {
        let mut out = String::with_capacity(text.len());
        let mut in_run = false;
        for line in text.lines() {
            if headers.contains(&line) {
                in_run = true;
            }
            let toml = line
                .strip_prefix("# ")
                .filter(|rest| rest.starts_with('[') || rest.contains(" = "));
            match toml {
                Some(rest) if in_run => out.push_str(rest),
                _ => {
                    in_run = false;
                    out.push_str(line);
                }
            }
            out.push('\n');
        }
        out
    }

    /// Broken, this shows an example the settings window sends a person
    /// to the file for (a profile, notification rules, channels and
    /// triggers, the status bar's commands, an SSH host, plugin settings)
    /// failing to load, or warned about, when they remove its #.
    #[test]
    fn the_examples_load_when_uncommented() {
        let text = reference_text(System::current());
        let blocks = [
            "# [profile.work]",
            "# [[status_bar.command]]",
            "# [sessiond.status_command.builds]",
            "# [session.host.\"prod1\"]",
            "# [[notify.rule]]",
            "# [plugin.\"com.example.failures\"]",
        ];
        for b in blocks {
            assert!(text.lines().any(|l| l == b), "{b}");
        }
        let l = loaded(&uncomment_runs(&text, &blocks));
        assert!(l.warnings.is_empty(), "{:#?}", l.warnings);
        let c = l.config;
        assert!(c.profile.contains_key("work"));
        assert_eq!(c.status_bar.command.len(), 3);
        assert!(c.sessiond.status_command.contains_key("builds"));
        assert!(c.session.host.contains_key("prod1"));
        assert_eq!(c.notify.rule.entries().len(), 1);
        assert_eq!(c.notify.channel.entries().len(), 1);
        assert_eq!(c.notify.trigger.entries().len(), 1);
        assert!(c.plugin.contains_key("com.example.failures"));
    }

    /// Broken, this shows a six-line file losing or changing a
    /// line, getting a key it sets again, not getting every table and key
    /// binding, loading differently, or growing at each fill-in.
    #[test]
    fn the_six_line_file_filled_in() {
        for system in SYSTEMS {
            let reference = reference_text(system);
            let out = fill_in(SIX_LINES, &reference);
            assert!(out.starts_with(&first_line()), "{system:?}");
            assert!(
                out.contains(
                    "\ntheme = \"crab-crimson\"\n\n# Schema version of this file. Missing means \
                     1.\n# (application and daemon restart)\n# version = 1\n"
                ),
                "{system:?}:\n{out}"
            );
            assert!(
                out.contains(
                    "\n[window]\nstyle = \"glass\"\nblur = false\nbackdrop = \"auto\"\n# Initial \
                     size in cells: columns 2 to 4096, rows 1 to 4096. (new windows)\n\
                     # columns = 80\n# rows = 24\n"
                ),
                "{system:?}:\n{out}"
            );
            // The keys the file sets are not added again as comments.
            for line in [
                "# style = \"solid\"",
                "# blur = false",
                "# backdrop = \"auto\"",
                "# theme = \"crab-crimson\"",
            ] {
                assert!(!out.contains(&format!("\n{line}\n")), "{system:?}: {line}");
            }
            let mut ours = headers(&out);
            ours.sort_unstable();
            let mut want = headers(&reference);
            want.sort_unstable();
            assert_eq!(ours, want, "{system:?}");
            assert_eq!(
                listed_bindings(keybinds(&out)),
                default_bindings_for(system),
                "{system:?}"
            );
            assert_eq!(loaded(&out).config, loaded(SIX_LINES).config, "{system:?}");
            assert_eq!(fill_in(&out, &reference), out, "{system:?}");
            // About as long as the reference.
            let n = out.lines().count();
            let r = reference.lines().count();
            assert!(
                n > r.saturating_sub(20) && n < r + 20,
                "{n} lines, reference {r}"
            );
        }
    }

    /// A folder of this test's own under the system's temporary folder.
    fn scratch(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("reference-{name}-{}-{nanos}", std::process::id()))
    }

    /// Broken, this shows "Open Config File" not making a missing file (or
    /// making it hold something else than the reference), not filling in a
    /// file that exists, filling it in twice, writing a file over the size
    /// cap or through a link, or a reason a person reads that is not a
    /// sentence.
    #[test]
    fn prepare_makes_fills_and_says_why_not() {
        let dir = scratch("prepare");
        let path = dir.join("nested").join("config.toml");
        assert_eq!(prepare_config_file(&path), Ok(Prepared::Created));
        let made = std::fs::read_to_string(&path).unwrap();
        assert_eq!(made, reference_text(System::current()));
        assert_eq!(prepare_config_file(&path), Ok(Prepared::AsItWas));
        std::fs::write(&path, SIX_LINES).unwrap();
        assert_eq!(prepare_config_file(&path), Ok(Prepared::FilledIn));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            fill_in(SIX_LINES, &reference_text(System::current()))
        );
        assert_eq!(prepare_config_file(&path), Ok(Prepared::AsItWas));
        // Too large: left as it is, and said why.
        let big = "#".repeat((edit::MAX_CONFIG_BYTES + 1) as usize);
        std::fs::write(&path, &big).unwrap();
        assert_eq!(prepare_config_file(&path), Err(PrepareError::TooLarge));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), big);
        #[cfg(unix)]
        {
            std::fs::write(&path, SIX_LINES).unwrap();
            let link = dir.join("link.toml");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert_eq!(prepare_config_file(&link), Err(PrepareError::NotAFile));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), SIX_LINES);
        }
        for e in [
            PrepareError::TooLarge,
            PrepareError::NotAFile,
            PrepareError::Changed,
            PrepareError::CannotCreate("Permission denied (os error 13)".into()),
            PrepareError::CannotWrite("Read-only file system".into()),
        ] {
            let s = e.to_string();
            assert!(s.ends_with('.') && !s.ends_with(".."), "{s}");
            assert!(s.starts_with(|c: char| c.is_uppercase()), "{s}");
            assert!(!s.contains(" - ") && !s.contains('\u{2014}'), "{s}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every key line of the example's settings (real or commented), with
    /// its dotted path.
    fn example_keys() -> Vec<String> {
        let lines: Vec<&str> = example_settings().lines().collect();
        described(&lines)
            .into_iter()
            .flat_map(|d| d.paths)
            .collect()
    }

    /// Broken, this shows a key of the example without words on when a
    /// change takes effect, with words the reference does not know, or
    /// with words that disagree with the settings table (the person's
    /// config file would say "live" of what waits for new windows or a
    /// restart), or a group of keys under one comment that take effect at
    /// different times.
    #[test]
    fn every_key_of_the_example_says_when_as_the_table_does() {
        use crabitty_config::SETTINGS;
        let lines: Vec<&str> = example_settings().lines().collect();
        let runs = described(&lines);
        let mut tag_lines = BTreeSet::new();
        let mut wrong = Vec::new();
        for d in &runs {
            let Some((_, last)) = d.lines else {
                wrong.push(format!("{:?}: no comment above", d.paths));
                continue;
            };
            let Some((_, tag)) = tag_at_end(lines[last]) else {
                wrong.push(format!(
                    "{:?}: no tag at the end of {:?}",
                    d.paths, lines[last]
                ));
                continue;
            };
            tag_lines.insert(last);
            let scope = TAGS.iter().find(|(t, _)| *t == tag).map(|(_, s)| *s);
            let mut whens = BTreeSet::new();
            for p in &d.paths {
                let mut q = p.as_str();
                let row = loop {
                    if let Some(r) = crabitty_config::setting(q) {
                        break Some(r);
                    }
                    match q.rfind('.') {
                        Some(i) => q = &q[..i],
                        None => break None,
                    }
                };
                let Some(row) = row else {
                    wrong.push(format!("{p}: not a setting"));
                    continue;
                };
                if Some(row.scope) != scope {
                    wrong.push(format!("{p}: {tag} but the table says {:?}", row.scope));
                }
                whens.insert(When::of(row.scope, row.reader));
            }
            if whens.len() > 1 {
                wrong.push(format!("{:?}: one comment, {whens:?}", d.paths));
            }
        }
        // A tag anywhere else is one the reference would leave as it is.
        for (i, l) in lines.iter().enumerate() {
            if !tag_lines.contains(&i) && TAGS.iter().any(|(t, _)| l.contains(t)) {
                wrong.push(format!("a tag that belongs to no key: {l:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        // Every setting but the tables written as examples (profiles and
        // plugins) and the key bindings is a key of the example.
        let keys: BTreeSet<String> = example_keys().into_iter().collect();
        for s in SETTINGS {
            if !["profile", "plugin", "keybinds"].contains(&s.path) {
                let under = format!("{}.", s.path);
                assert!(
                    keys.iter().any(|k| k == s.path || k.starts_with(&under)),
                    "{} is no key of the example",
                    s.path
                );
            }
        }
    }

    /// Broken, this shows the config file of a system saying when a change
    /// takes effect in the example's coarse words, or in words the opening
    /// block does not explain, or a setting's words differing from what
    /// its row in the settings window says.
    #[test]
    fn the_reference_says_when_in_the_words_of_the_rows() {
        for system in SYSTEMS {
            let text = reference_text(system);
            for (tag, _) in TAGS {
                assert!(!text.contains(tag), "{system:?}: {tag} is left");
            }
            let opening = &text[..text.find("\n\n").expect("a blank line")];
            for w in When::ALL {
                if text[opening.len()..].contains(w.short()) {
                    assert!(opening.contains(w.short()), "{system:?}: {w:?}");
                    assert!(
                        opening.replace("\n#       ", " ").contains(w.legend()),
                        "{system:?}: {w:?}"
                    );
                }
            }
        }
        let linux = reference_text(System::Linux);
        // The daemon's restart, new sessions and the next connection.
        assert!(
            linux.contains("(at once; daemon: restart)\n# host_label = \"\"\n"),
            "{linux}"
        );
        assert!(
            linux.contains("(new sessions)\n# size_policy = \"smallest\"\n"),
            "{linux}"
        );
        assert!(
            linux.contains("(next connection)\n# lost_after = \"15s\"\n"),
            "{linux}"
        );
        assert!(
            linux.contains("(new windows)\n# default_persistent = true\n"),
            "{linux}"
        );
        assert!(
            linux.contains("(daemon restart)\n# sessions = 64 "),
            "{linux}"
        );
    }
}
