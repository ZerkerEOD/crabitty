//! The `layout` commands that need no window and no running instance
//! (window-restore spec 7.1, 7.3, 7.4): `list`, `trust`, `forget` and
//! `apply --check`.
//!
//! ```text
//! layout list ............ the user's own layouts ─┐
//! layout apply X --check . read once ─ hash ─ parse ├─► text or one JSON object
//! layout trust --list .... the trust list ──────────┘
//! layout trust PATH ...... read once ─ hash ─ parse ─ ask on the terminal ─► trust list
//! layout forget .......... ─────────────────────────────────────────────► trust list
//! layout apply X, save ... one sentence: this version cannot do that yet
//! ```
//!
//! These commands read layout files and the list of trusted files, print
//! text and change that list. Nothing here starts a program, opens a
//! window or talks to another process.
//!
//! A layout file, a path and the trust list are hostile text. Whatever
//! comes from them is printed through the config crate's escaping (or
//! JSON-escaped), is bounded by that crate's limits, and is never
//! interpreted.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::{IsTerminal as _, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crabitty_config::layout::{self, Layout, LayoutKind, LayoutSource, shown_path};
use crabitty_config::layout_trust::{self, TrustError, TrustKey, TrustStore};
use crabitty_core::launch::{self, exit_code};

// The tests work on file modes, links and devices.
#[cfg(all(test, unix))]
mod tests;

/// The first word of these commands.
pub const LAYOUT_WORD: &str = "layout";

/// Exit status "refused" (spec 7.4): the file is not trusted and there is
/// no terminal to ask on, the answer was not `yes`, or the hash given is
/// not the file's. The session-control commands give 7 the same meaning.
pub const EXIT_REFUSED: u8 = 7;

/// At most this many `PATH` entries are looked at for a program name.
const MAX_SEARCH_DIRS: usize = 256;
/// At most this many characters of a command-line word are echoed back.
const MAX_SHOWN_WORD_CHARS: usize = 64;
/// The longest answer to the trust question that is read, in bytes.
const MAX_ANSWER_BYTES: usize = 8;
/// The last second of the year 9999; a later time is not shown as a date.
const LAST_SHOWN_SECOND: u64 = 253_402_300_799;

/// The words after `layout` when `args` is a layout command.
#[must_use]
pub fn layout_words(args: &[OsString]) -> Option<&[OsString]> {
    (args.first()?.to_str()? == LAYOUT_WORD).then(|| &args[1..])
}

/// Runs a layout command (`words` are those after `layout`) for this
/// user, on this process's standard streams, and gives its exit status
/// (spec 7.4).
pub fn run_layout_command(words: &[OsString]) -> ExitCode {
    let dirs = crabitty_config::dirs::AppDirs::from_env();
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .filter(|home| home.is_absolute());
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal() && std::io::stderr().is_terminal();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mut host = Host {
        config: dirs.as_ref().map(|d| d.config.clone()),
        state: dirs.as_ref().map(|d| d.state.clone()),
        home,
        search: std::env::var_os("PATH"),
        terminal,
        now,
        answer: &mut stdin.lock(),
        out: &mut std::io::stdout().lock(),
        err: &mut std::io::stderr().lock(),
    };
    ExitCode::from(run(words, &mut host))
}

/// What a layout command takes from the world around it: the folders, the
/// terminal and the clock. [`run_layout_command`] fills it from the
/// process; tests give private folders and a written answer.
struct Host<'a> {
    /// The folder of the user's config file; the user's own layouts are
    /// in its `layouts` folder.
    config: Option<PathBuf>,
    /// The state folder, where the list of trusted files lives.
    state: Option<PathBuf>,
    /// The home folder, absolute.
    home: Option<PathBuf>,
    /// The value of `PATH`, to say where a program name would be found.
    search: Option<OsString>,
    /// Whether standard input and standard error are both terminals.
    terminal: bool,
    /// Now, in seconds since 1970.
    now: u64,
    /// Where the answer to the trust question is read from.
    answer: &'a mut dyn Read,
    /// Standard output.
    out: &'a mut dyn Write,
    /// Standard error.
    err: &'a mut dyn Write,
}

/// Runs a layout command against `host` and gives its exit status.
fn run(words: &[OsString], host: &mut Host<'_>) -> u8 {
    let command = match parse(words) {
        Ok(command) => command,
        Err(message) => {
            let failure = Failure {
                usage: true,
                ..Failure::new(exit_code::USAGE, message)
            };
            return finish(host, wants_json(words), Err(failure));
        }
    };
    let json = command.json();
    let result = match &command {
        Command::List { .. } => list(host),
        Command::Apply {
            target,
            check: true,
            ..
        } => check(host, target),
        Command::Apply { check: false, .. } => Err(Failure::new(
            exit_code::VERSION,
            format!(
                "this version cannot apply a layout yet. Add --check to see what the layout \
                 would do: {} layout apply NAME --check",
                crabitty_brand::BINARY_NAME
            ),
        )),
        Command::Save => Err(Failure::new(
            exit_code::VERSION,
            "this version cannot save a layout yet.".to_owned(),
        )),
        Command::TrustList { .. } => trust_list(host),
        Command::Trust { path, hash } => trust(host, path, hash.as_ref()),
        Command::Forget(path) => forget(host, path),
        Command::ForgetAll => forget_all(host),
    };
    finish(host, json, result)
}

// ---- the command line ----

/// A layout or a file, as the command line names it (spec 7.1): a word
/// with a slash, or ending in `.toml`, is a path; any other word is the
/// name of one of the user's own layouts.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Name(String),
    Path(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Command {
    List {
        json: bool,
    },
    Apply {
        target: Target,
        check: bool,
        json: bool,
    },
    /// `save`, with its words checked and nothing kept: this build cannot
    /// save.
    Save,
    TrustList {
        json: bool,
    },
    Trust {
        path: PathBuf,
        hash: Option<[u8; 32]>,
    },
    Forget(PathBuf),
    ForgetAll,
}

impl Command {
    fn json(&self) -> bool {
        match self {
            Self::List { json } | Self::Apply { json, .. } | Self::TrustList { json } => *json,
            Self::Save | Self::Trust { .. } | Self::Forget(_) | Self::ForgetAll => false,
        }
    }
}

/// A word of the command line for a message: clipped, in quotes, escaped.
fn shown_word(word: &OsStr) -> String {
    let text = word.to_string_lossy();
    let clipped: String = text.chars().take(MAX_SHOWN_WORD_CHARS).collect();
    layout::quoted(&clipped)
}

/// Whether the words ask for JSON, for a command line that does not
/// parse: the one object is printed then too.
fn wants_json(words: &[OsString]) -> bool {
    words
        .iter()
        .map(|word| word.to_str())
        .take_while(|word| *word != Some("--"))
        .any(|word| word == Some("--json"))
}

/// The words of one command, split into options and other words. After
/// `--` every word is a plain word, so a file whose name starts with a
/// hyphen can be named.
struct Words<'a> {
    command: &'static str,
    rest: std::slice::Iter<'a, OsString>,
    plain_only: bool,
}

enum Word<'a> {
    Option(&'a str),
    Plain(&'a OsStr),
}

impl<'a> Words<'a> {
    fn new(command: &'static str, rest: &'a [OsString]) -> Self {
        Self {
            command,
            rest: rest.iter(),
            plain_only: false,
        }
    }

    fn next(&mut self) -> Option<Word<'a>> {
        loop {
            let word = self.rest.next()?;
            if self.plain_only {
                return Some(Word::Plain(word));
            }
            match word.to_str() {
                Some("--") => self.plain_only = true,
                Some(option) if option.len() > 1 && option.starts_with('-') => {
                    return Some(Word::Option(option));
                }
                _ => return Some(Word::Plain(word)),
            }
        }
    }

    /// The value of an option that takes one.
    fn value(&mut self) -> Option<&'a OsStr> {
        self.rest.next().map(OsString::as_os_str)
    }

    fn unknown_option(&self, option: &str) -> String {
        format!(
            "layout {} has no option {}.",
            self.command,
            shown_word(OsStr::new(option))
        )
    }

    fn one_too_many(&self, word: &OsStr) -> String {
        format!(
            "layout {} takes one name or path; {} is one too many.",
            self.command,
            shown_word(word)
        )
    }
}

fn parse(words: &[OsString]) -> Result<Command, String> {
    let Some((command, rest)) = words.split_first() else {
        return Err("layout needs a command: list, apply, save, trust or forget.".to_owned());
    };
    match command.to_str() {
        Some("list") => parse_list(Words::new("list", rest)),
        Some("apply") => parse_apply(Words::new("apply", rest)),
        Some("save") => parse_save(Words::new("save", rest)),
        Some("trust") => parse_trust(Words::new("trust", rest)),
        Some("forget") => parse_forget(Words::new("forget", rest)),
        _ => Err(format!(
            "layout has no command {}; the commands are list, apply, save, trust and forget.",
            shown_word(command)
        )),
    }
}

fn parse_list(mut words: Words<'_>) -> Result<Command, String> {
    let mut json = false;
    while let Some(word) = words.next() {
        match word {
            Word::Option("--json") => json = true,
            Word::Option(option) => return Err(words.unknown_option(option)),
            Word::Plain(word) => {
                return Err(format!(
                    "layout list takes no name; {} is one too many.",
                    shown_word(word)
                ));
            }
        }
    }
    Ok(Command::List { json })
}

fn parse_target(word: &OsStr) -> Result<Target, String> {
    let bytes = word.as_encoded_bytes();
    let is_path = bytes.contains(&b'/')
        || (cfg!(windows) && bytes.contains(&b'\\'))
        || bytes.ends_with(b".toml");
    if is_path {
        return Ok(Target::Path(PathBuf::from(word)));
    }
    match word.to_str() {
        Some(name) if layout::valid_layout_name(name) => Ok(Target::Name(name.to_owned())),
        _ => Err(not_a_name(word)),
    }
}

fn not_a_name(word: &OsStr) -> String {
    format!(
        "{} is not the name of a layout: a name is 1 to 64 letters, digits, dots, underscores \
         and hyphens. A path has a slash or ends in .toml.",
        shown_word(word)
    )
}

fn parse_apply(mut words: Words<'_>) -> Result<Command, String> {
    let (mut check, mut json, mut target) = (false, false, None);
    while let Some(word) = words.next() {
        match word {
            Word::Option("--check") => check = true,
            Word::Option("--json") => json = true,
            Word::Option(option) => return Err(words.unknown_option(option)),
            Word::Plain(word) if target.is_some() => return Err(words.one_too_many(word)),
            Word::Plain(word) => target = Some(parse_target(word)?),
        }
    }
    let Some(target) = target else {
        return Err(
            "layout apply needs the name of a layout or the path of a layout file.".to_owned(),
        );
    };
    Ok(Command::Apply {
        target,
        check,
        json,
    })
}

fn parse_save(mut words: Words<'_>) -> Result<Command, String> {
    let mut named = false;
    while let Some(word) = words.next() {
        match word {
            Word::Option("--force" | "--with-commands" | "--stdout") => {}
            Word::Option("--window") => {
                if words.value().is_none() {
                    return Err("--window needs the name of a window.".to_owned());
                }
            }
            Word::Option(option) => return Err(words.unknown_option(option)),
            Word::Plain(word) if named => return Err(words.one_too_many(word)),
            Word::Plain(word) => {
                if !word.to_str().is_some_and(layout::valid_layout_name) {
                    return Err(not_a_name(word));
                }
                named = true;
            }
        }
    }
    if !named {
        return Err("layout save needs a name for the layout.".to_owned());
    }
    Ok(Command::Save)
}

/// 64 hexadecimal digits, capitals or not, as the 32 bytes they spell.
fn parse_hash(word: &OsStr) -> Option<[u8; 32]> {
    let digits = word.to_str()?.as_bytes();
    if digits.len() != 64 {
        return None;
    }
    let mut hash = [0u8; 32];
    for (byte, [high, low]) in hash.iter_mut().zip(digits.as_chunks::<2>().0) {
        let high = char::from(*high).to_digit(16)?;
        let low = char::from(*low).to_digit(16)?;
        *byte = u8::try_from(high * 16 + low).ok()?;
    }
    Some(hash)
}

fn parse_trust(mut words: Words<'_>) -> Result<Command, String> {
    let (mut list, mut json, mut hash, mut path) = (false, false, None, None);
    while let Some(word) = words.next() {
        match word {
            Word::Option("--list") => list = true,
            Word::Option("--json") => json = true,
            Word::Option("--hash") => {
                let needs = "--hash needs the SHA-256 of the file: 64 hexadecimal digits";
                let Some(value) = words.value() else {
                    return Err(format!("{needs}."));
                };
                let Some(given) = parse_hash(value) else {
                    return Err(format!("{needs}; {} is not that.", shown_word(value)));
                };
                hash = Some(given);
            }
            Word::Option(option) => return Err(words.unknown_option(option)),
            Word::Plain(word) if path.is_some() => return Err(words.one_too_many(word)),
            Word::Plain(word) => path = Some(PathBuf::from(word)),
        }
    }
    if list {
        if path.is_some() || hash.is_some() {
            return Err("layout trust --list takes no path and no --hash.".to_owned());
        }
        return Ok(Command::TrustList { json });
    }
    if json {
        return Err("--json goes with layout trust --list only.".to_owned());
    }
    match path {
        Some(path) if !path.as_os_str().is_empty() => Ok(Command::Trust { path, hash }),
        _ => Err("layout trust needs the path of a layout file, or --list.".to_owned()),
    }
}

fn parse_forget(mut words: Words<'_>) -> Result<Command, String> {
    let (mut all, mut path) = (false, None);
    while let Some(word) = words.next() {
        match word {
            Word::Option("--all") => all = true,
            Word::Option(option) => return Err(words.unknown_option(option)),
            Word::Plain(word) if path.is_some() => return Err(words.one_too_many(word)),
            Word::Plain(word) => path = Some(PathBuf::from(word)),
        }
    }
    match (all, path) {
        (true, None) => Ok(Command::ForgetAll),
        (false, Some(path)) if !path.as_os_str().is_empty() => Ok(Command::Forget(path)),
        (true, Some(_)) => Err("layout forget takes a path or --all, not both.".to_owned()),
        _ => Err("layout forget needs the path of a layout file, or --all.".to_owned()),
    }
}

// ---- answers ----

/// What a command that worked prints: text, or with `--json` the members
/// of the one object after `"ok"` and `"error"` (each with its comma in
/// front).
struct Answer {
    plain: String,
    json: String,
}

impl Answer {
    fn plain(plain: String) -> Self {
        Self {
            plain,
            json: String::new(),
        }
    }
}

/// Why a command stopped, and with which exit status.
struct Failure {
    code: u8,
    /// Lines printed as they are before the message: a layout file's
    /// errors, each `file:line:column: what is wrong`.
    details: Vec<String>,
    /// One or two sentences, printed after the program's name.
    message: String,
    /// Whether the usage of the layout commands follows.
    usage: bool,
}

impl Failure {
    fn new(code: u8, message: String) -> Self {
        Self {
            code,
            details: Vec::new(),
            message,
            usage: false,
        }
    }
}

/// The usage lines of the layout commands, from the command table.
fn usage() -> String {
    launch::session_command_help(&[OsString::from(LAYOUT_WORD), OsString::from("--help")])
        .unwrap_or_default()
}

/// Prints the outcome and gives the exit status. Text goes to standard
/// output, a failure to standard error; with `--json` standard output
/// gets exactly one object, also for a failure.
fn finish(host: &mut Host<'_>, json: bool, result: Result<Answer, Failure>) -> u8 {
    let (code, text) = match result {
        Ok(answer) => {
            let text = if json {
                format!("{{\"ok\":true,\"error\":null{}}}\n", answer.json)
            } else {
                answer.plain
            };
            (exit_code::SUCCESS, text)
        }
        Err(failure) => {
            let mut said = String::new();
            for line in &failure.details {
                said.push_str(line);
                said.push('\n');
            }
            let _ = writeln!(said, "{}: {}", crabitty_brand::BINARY_NAME, failure.message);
            if failure.usage {
                said.push_str(&usage());
            }
            let _ = host.err.write_all(said.as_bytes());
            let _ = host.err.flush();
            let error = failure.details.first().unwrap_or(&failure.message);
            let text = if json {
                format!("{{\"ok\":false,\"error\":{}}}\n", json_string(error))
            } else {
                String::new()
            };
            (failure.code, text)
        }
    };
    let written = host
        .out
        .write_all(text.as_bytes())
        .and_then(|()| host.out.flush());
    match written {
        Ok(()) => code,
        // Nobody read the answer; a failure keeps its own status.
        Err(_) if code == exit_code::SUCCESS => exit_code::FAILURE,
        Err(_) => code,
    }
}

/// `text` as a JSON string. A quote, a backslash, every control and every
/// character the config crate never shows raw (text direction, invisible,
/// line separators) is written as an escape, so the output is one line of
/// harmless characters and still reads back as exactly `text`.
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() || layout::is_never_raw(c) => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A path as a JSON string; bytes that are not text read as U+FFFD.
fn json_path(path: &Path) -> String {
    json_string(&path.to_string_lossy())
}

/// One line of a message from the config crate, with any character that
/// is never shown raw written as `\u{…}`. Those messages hold none; this
/// keeps it so whatever a later message carries.
fn plain_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() || layout::is_never_raw(c) {
            let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out
}

fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// A time of the trust list as `YYYY-MM-DD HH:MM UTC`.
fn shown_time(seconds: u64) -> String {
    if seconds > LAST_SHOWN_SECOND {
        return "at an unknown time".to_owned();
    }
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Days since 1970 to a date of the Gregorian calendar, counted in
    // 400-year cycles that start on a first of March.
    let shifted = days + 719_468;
    let (cycle, day_of_cycle) = (shifted / 146_097, shifted % 146_097);
    let year_of_cycle = (day_of_cycle - day_of_cycle / 1_460 + day_of_cycle / 36_524
        - day_of_cycle / 146_096)
        / 365;
    let day_of_year =
        day_of_cycle - (365 * year_of_cycle + year_of_cycle / 4 - year_of_cycle / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    };
    let year = year_of_cycle + cycle * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rest / 3_600,
        rest % 3_600 / 60
    )
}

// ---- folders and files ----

/// The folders every command needs.
struct Folders {
    config: PathBuf,
    state: PathBuf,
    home: PathBuf,
}

fn folders(host: &Host<'_>) -> Result<Folders, Failure> {
    match (&host.config, &host.state, &host.home) {
        (Some(config), Some(state), Some(home)) => Ok(Folders {
            config: config.clone(),
            state: state.clone(),
            home: home.clone(),
        }),
        _ => Err(Failure::new(
            exit_code::FAILURE,
            "cannot find your settings folder, because no home folder is set.".to_owned(),
        )),
    }
}

/// Where the program `name` (a name without a slash) is found on the
/// search path: the first absolute folder that holds a file of that name
/// which may be run. Only looked at; nothing is opened or started.
fn find_on_path(search: Option<&OsStr>, name: &str) -> Option<PathBuf> {
    let runnable = |path: &Path| {
        std::fs::metadata(path).is_ok_and(|meta| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                meta.is_file() && meta.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                meta.is_file()
            }
        })
    };
    if name.is_empty() || name.contains('\0') {
        return None;
    }
    for dir in std::env::split_paths(search?).take(MAX_SEARCH_DIRS) {
        if !dir.is_absolute() {
            continue;
        }
        let found = dir.join(name);
        if runnable(&found) {
            return Some(found);
        }
        if cfg!(windows) {
            let found = dir.join(format!("{name}.exe"));
            if runnable(&found) {
                return Some(found);
            }
        }
    }
    None
}

/// The path under which `path` is one of the user's own layouts, when it
/// is one: a `NAME.toml` directly inside the layouts folder, whether the
/// path names it there (as the name of a layout does, through a link too)
/// or `canonical`, the file it leads to, is there.
fn own_layout(path: &Path, canonical: &Path, config: &Path) -> Option<PathBuf> {
    let own = std::fs::canonicalize(layout::user_layouts_dir(config)).ok()?;
    let named = std::path::absolute(path).ok().and_then(|absolute| {
        let folder = std::fs::canonicalize(absolute.parent()?).ok()?;
        Some(folder.join(absolute.file_name()?))
    });
    [Some(canonical.to_path_buf()), named]
        .into_iter()
        .flatten()
        .find(|file| {
            file.parent() == Some(own.as_path())
                && file
                    .file_name()
                    .and_then(OsStr::to_str)
                    .and_then(|name| name.strip_suffix(".toml"))
                    .is_some_and(layout::valid_layout_name)
        })
}

/// A layout file that was read and is good.
struct Loaded {
    kind: LayoutKind,
    /// The file: for a path, the canonical path, which trust is about.
    file: PathBuf,
    /// SHA-256 of the bytes that were parsed.
    hash: [u8; 32],
    /// What trust is about; `None` for one of the user's own layouts.
    key: Option<TrustKey>,
    layout: Layout,
}

/// Finds the file, reads it once, hashes the bytes and parses the same
/// bytes.
fn load(folders: &Folders, target: &Target) -> Result<Loaded, Failure> {
    let missing = |kind: std::io::ErrorKind| {
        matches!(
            kind,
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        )
    };
    let own_dir = layout::user_layouts_dir(&folders.config);
    // `named`: how messages about the file's content name it.
    let (kind, file, named, folder) = match target {
        Target::Name(name) => {
            let file = own_dir.join(format!("{name}.toml"));
            (LayoutKind::User, file.clone(), file, own_dir.clone())
        }
        Target::Path(path) => {
            let canonical = std::fs::canonicalize(path).map_err(|e| {
                if missing(e.kind()) {
                    Failure::new(
                        exit_code::NO_SESSION,
                        format!("there is no layout file at {}.", shown_path(path)),
                    )
                } else {
                    Failure::new(
                        exit_code::FAILURE,
                        format!(
                            "cannot find the layout file {}: {}.",
                            shown_path(path),
                            e.kind()
                        ),
                    )
                }
            })?;
            let folder = canonical
                .parent()
                .map_or_else(|| canonical.clone(), Path::to_path_buf);
            match own_layout(path, &canonical, &folders.config) {
                Some(own) => (LayoutKind::User, own, path.clone(), own_dir.clone()),
                None => (LayoutKind::Project, canonical, path.clone(), folder),
            }
        }
    };
    // What the file is decides the exit status; reading it is the config
    // crate's, which opens nothing but a regular file.
    let unreadable = match std::fs::metadata(&file) {
        Ok(meta) if meta.is_file() => exit_code::FAILURE,
        Ok(_) => exit_code::USAGE,
        Err(e) if missing(e.kind()) => {
            let message = match target {
                Target::Name(name) => format!(
                    "you have no layout named {name}. To see your layouts: {} layout list",
                    crabitty_brand::BINARY_NAME
                ),
                Target::Path(path) => format!("there is no layout file at {}.", shown_path(path)),
            };
            return Err(Failure::new(exit_code::NO_SESSION, message));
        }
        Err(_) => exit_code::FAILURE,
    };
    let unused = |code: u8, message: &str, details: Vec<String>| Failure {
        details,
        ..Failure::new(code, message.to_owned())
    };
    let source = LayoutSource {
        kind,
        file: &named,
        folder: &folder,
        home: &folders.home,
    };
    let bytes = layout::read_layout_file(&file).map_err(|mut e| {
        e.file.clone_from(&named);
        unused(
            unreadable,
            "the layout file could not be read.",
            vec![plain_line(&e.to_string())],
        )
    })?;
    let hash = layout_trust::sha256(&bytes);
    let key = (kind == LayoutKind::Project).then(|| TrustKey::new(&file, &bytes));
    let parsed = layout::parse_layout(&bytes, &source).map_err(|errors| {
        let details = errors.iter().map(|e| plain_line(&e.to_string())).collect();
        unused(
            exit_code::USAGE,
            "the layout file has errors and was not used.",
            details,
        )
    })?;
    Ok(Loaded {
        kind,
        file,
        hash,
        key,
        layout: parsed.layout,
    })
}

/// A failure of the trust list, with the way out when the list on disk is
/// refused.
fn store_failure(error: &TrustError) -> Failure {
    let mut message = format!("{}.", plain_line(&error.to_string()));
    if matches!(error, TrustError::Refused(_)) {
        let _ = write!(
            message,
            " To remove the list, after which every file must be trusted again: {} layout forget --all",
            crabitty_brand::BINARY_NAME
        );
    }
    Failure::new(exit_code::FAILURE, message)
}

// ---- the commands ----

fn list(host: &mut Host<'_>) -> Result<Answer, Failure> {
    let folders = folders(host)?;
    let dir = layout::user_layouts_dir(&folders.config);
    let layouts = layout::list_user_layouts(&folders.config, &folders.home).map_err(|e| {
        Failure::new(
            exit_code::FAILURE,
            format!(
                "cannot read the folder of your layouts, {}: {}.",
                shown_path(&dir),
                e.kind()
            ),
        )
    })?;
    let mut plain = String::new();
    let mut json = String::from(",\"layouts\":[");
    if layouts.is_empty() {
        let _ = writeln!(
            plain,
            "You have no layouts. A layout is a file NAME.toml in the folder {}.",
            shown_path(&dir)
        );
    }
    let width = layouts.iter().map(|l| l.name.len()).max().unwrap_or(0);
    for (n, listed) in layouts.iter().enumerate() {
        if n > 0 {
            json.push(',');
        }
        let _ = write!(
            json,
            "{{\"name\":{},\"path\":{}",
            json_string(&listed.name),
            json_path(&listed.path)
        );
        match &listed.summary {
            Ok(summary) => {
                let _ = writeln!(
                    plain,
                    "{:width$}  {}, {}, {}",
                    listed.name,
                    count(summary.windows, "window", "windows"),
                    count(summary.panes, "pane", "panes"),
                    count(summary.programs, "program", "programs"),
                );
                let _ = write!(
                    json,
                    ",\"windows\":{},\"panes\":{},\"programs\":{},\"error\":null}}",
                    summary.windows, summary.panes, summary.programs
                );
            }
            Err(error) => {
                let error = plain_line(&error.to_string());
                let _ = writeln!(plain, "{:width$}  has an error: {error}", listed.name);
                let _ = write!(
                    json,
                    ",\"windows\":null,\"panes\":null,\"programs\":null,\"error\":{}}}",
                    json_string(&error)
                );
            }
        }
    }
    json.push(']');
    Ok(Answer { plain, json })
}

/// `apply --check`: what the layout would do, and nothing done. The text
/// is the config crate's; for a file that needs trust it is the text of
/// the trust question, byte for byte.
fn check(host: &mut Host<'_>, target: &Target) -> Result<Answer, Failure> {
    let folders = folders(host)?;
    let loaded = load(&folders, target)?;
    let search = host.search.as_deref();
    let plain = layout::check_summary(
        loaded.kind,
        &loaded.file,
        &loaded.hash,
        &loaded.layout,
        &|name| find_on_path(search, name),
    );
    // Whether applying would go ahead without a question: always for the
    // user's own layout; for another file when this content is trusted at
    // this path. `null` when the trust list cannot be read.
    let trusted = match &loaded.key {
        None => "true",
        Some(key) => match TrustStore::new(&folders.state).is_trusted(key) {
            Ok(true) => "true",
            Ok(false) => "false",
            Err(_) => "null",
        },
    };
    let mut json = format!(
        ",\"file\":{},\"sha256\":\"{}\",\"own\":{},\"trusted\":{trusted},\"windows\":[",
        json_path(&loaded.file),
        layout_trust::hex(&loaded.hash),
        loaded.kind == LayoutKind::User,
    );
    for (n, window) in loaded.layout.windows.iter().enumerate() {
        if n > 0 {
            json.push(',');
        }
        let (name, kind) = match &window.session {
            Some(session) => (json_string(session), "session"),
            None => ("null".to_owned(), "plain"),
        };
        let _ = write!(
            json,
            "{{\"name\":{name},\"kind\":\"{kind}\",\"placed\":[],\"not_placed\":[],\"note\":null}}"
        );
    }
    let _ = write!(json, "],\"programs\":{}", loaded.layout.summary().programs);
    Ok(Answer { plain, json })
}

/// Reads the answer to the trust question: one line of a few bytes. Says
/// whether it was the three letters `yes` and Enter, and whether the line
/// ended (so the next message starts on a line of its own).
fn answered_yes(answer: &mut dyn Read) -> (bool, bool) {
    let mut line = Vec::with_capacity(MAX_ANSWER_BYTES);
    let mut byte = [0u8; 1];
    while line.len() < MAX_ANSWER_BYTES && !line.ends_with(b"\n") {
        match answer.read(&mut byte) {
            Ok(1) => line.push(byte[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            _ => break,
        }
    }
    (
        line == b"yes\n" || line == b"yes\r\n",
        line.ends_with(b"\n"),
    )
}

fn trust(host: &mut Host<'_>, path: &Path, hash: Option<&[u8; 32]>) -> Result<Answer, Failure> {
    let folders = folders(host)?;
    let loaded = load(&folders, &Target::Path(path.to_path_buf()))?;
    let shown = shown_path(&loaded.file);
    let Some(key) = &loaded.key else {
        return Ok(Answer::plain(format!(
            "{shown} is one of your own layouts and needs no trust.\n"
        )));
    };
    if hash.is_some_and(|given| *given != key.file_hash) {
        return Err(Failure::new(
            EXIT_REFUSED,
            format!(
                "the SHA-256 of {shown} is {}, which is not the one given with --hash; nothing \
                 was recorded.",
                layout_trust::hex(&key.file_hash)
            ),
        ));
    }
    let store = TrustStore::new(&folders.state);
    if store.is_trusted(key).map_err(|e| store_failure(&e))? {
        return Ok(Answer::plain(format!(
            "{shown} is already trusted with this content.\n"
        )));
    }
    if hash.is_none() {
        if !host.terminal {
            return Err(Failure::new(
                EXIT_REFUSED,
                format!(
                    "{shown} is not trusted, and there is no terminal to ask you on. Run this in \
                     a terminal: {} layout trust {shown}",
                    crabitty_brand::BINARY_NAME
                ),
            ));
        }
        let search = host.search.as_deref();
        let prompt = layout::trust_prompt(&loaded.file, &loaded.hash, &loaded.layout, &|name| {
            find_on_path(search, name)
        });
        let asked = host
            .err
            .write_all(prompt.as_bytes())
            .and_then(|()| host.err.flush());
        let (yes, line_ended) = match asked {
            Ok(()) => answered_yes(host.answer),
            Err(_) => (false, true),
        };
        if !yes {
            if !line_ended {
                let _ = host.err.write_all(b"\n");
            }
            return Err(Failure::new(
                EXIT_REFUSED,
                format!("{shown} was not trusted, because the answer was not yes."),
            ));
        }
    }
    store.trust(key, host.now).map_err(|e| store_failure(&e))?;
    Ok(Answer::plain(format!(
        "{shown} is now trusted. If the file changes, it must be trusted again.\n"
    )))
}

fn trust_list(host: &mut Host<'_>) -> Result<Answer, Failure> {
    let folders = folders(host)?;
    let records = TrustStore::new(&folders.state)
        .list()
        .map_err(|e| store_failure(&e))?;
    let mut plain = String::new();
    let mut json = String::from(",\"trusted\":[");
    if records.is_empty() {
        plain.push_str("No layout file is trusted.\n");
    }
    for (n, record) in records.iter().enumerate() {
        let _ = writeln!(
            plain,
            "{}  {}  {}",
            shown_time(record.time),
            layout_trust::hex(&record.file_hash),
            shown_path(Path::new(&record.path))
        );
        if n > 0 {
            json.push(',');
        }
        let _ = write!(
            json,
            "{{\"path\":{},\"sha256\":\"{}\",\"time\":{}}}",
            json_string(&record.path),
            layout_trust::hex(&record.file_hash),
            record.time
        );
    }
    json.push(']');
    Ok(Answer { plain, json })
}

/// The path a trust record of `path` would be about: the canonical path,
/// or, when the file is gone, its name in the canonical folder it was in.
fn path_to_forget(path: &Path) -> Result<PathBuf, Failure> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Ok(canonical);
    }
    let absolute = std::path::absolute(path).map_err(|e| {
        Failure::new(
            exit_code::FAILURE,
            format!(
                "cannot tell which file {} is: {}.",
                shown_path(path),
                e.kind()
            ),
        )
    })?;
    let in_folder = absolute
        .parent()
        .zip(absolute.file_name())
        .and_then(|(folder, name)| {
            std::fs::canonicalize(folder)
                .ok()
                .map(|folder| folder.join(name))
        });
    Ok(in_folder.unwrap_or(absolute))
}

fn forget(host: &mut Host<'_>, path: &Path) -> Result<Answer, Failure> {
    let folders = folders(host)?;
    let file = path_to_forget(path)?;
    let shown = shown_path(&file);
    let forgotten = TrustStore::new(&folders.state)
        .forget(&file)
        .map_err(|e| store_failure(&e))?;
    Ok(Answer::plain(if forgotten {
        format!("{shown} is no longer trusted.\n")
    } else {
        format!("{shown} was not trusted; nothing was changed.\n")
    }))
}

fn forget_all(host: &mut Host<'_>) -> Result<Answer, Failure> {
    let folders = folders(host)?;
    let forgotten = TrustStore::new(&folders.state)
        .forget_all()
        .map_err(|e| store_failure(&e))?;
    Ok(Answer::plain(
        if forgotten {
            "No layout file is trusted any more.\n"
        } else {
            "No layout file was trusted; nothing was changed.\n"
        }
        .to_owned(),
    ))
}
