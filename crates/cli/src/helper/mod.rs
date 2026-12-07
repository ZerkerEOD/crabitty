//! The helper program (`crabitty_brand::HELPER_BINARY_NAME`): one short
//! command for everything that is not a window, a session or the daemon.
//!
//! It parses its own words and hands the work to the program that does it:
//!
//! - `plugin ...`: the plugin tool (`PLUGIN_TOOL_BINARY_NAME`), with the
//!   words a person uses; the tool's internal words are refused.
//! - `audit verify|scan-recordings ...`: the bundled audit log plugin's own
//!   program, found among the bundled plugins; without a folder it reads
//!   the window's and the daemon's data folders of that plugin.
//! - `theme import FILE` and `terminfo`: run here, as the launcher's
//!   `+import-theme` and `+terminfo` do.
//! - `config reference [--system NAME]`: prints the reference config file
//!   of a system (every setting and default key, as comments), here.
//!
//! Session words (`ls`, `attach` and the rest) are the launcher's: they are
//! refused with a pointer to it. [`plan`] decides without touching the
//! system, so that every answer can be tested; [`run`] carries it out.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crabitty_core::keybind::System;
use crabitty_core::launch::ImportTheme;

mod help;

pub use help::{
    audit_help, config_help, plugin_command_help, plugin_help, terminfo_help, theme_help, top_help,
};

/// Exit status of a usage error (and of a word this program does not
/// take).
pub const EXIT_USAGE: u8 = 2;

/// The bundled audit log plugin's id: its folder among the bundled plugins
/// and its data folder are named after it.
pub const AUDIT_LOG_ID: &str = "io.zerkersec.audit-log";

/// The audit log plugin's program, as its manifest's `[entry]` names it
/// (`bin/<name>`, with `.exe` on Windows).
pub const AUDIT_LOG_PROGRAM: &str = "audit-log";

/// What the daemon's instance of a plugin adds to the name of its data
/// folder (`<plugins>/<id>/data@sessiond`; the plugin host's
/// `DAEMON_SUFFIX`).
pub const DAEMON_DATA_SUFFIX: &str = "@sessiond";

/// One command of the helper program, as its help lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    /// The word typed.
    pub word: &'static str,
    /// What it is for, in plain words.
    pub what: &'static str,
    /// One example, without the program's name.
    pub example: &'static str,
}

/// Every command, in the order of the help.
pub const COMMANDS: &[Command] = &[
    Command {
        word: "plugin",
        what: "install, update, enable and check plugins",
        example: "plugin list",
    },
    Command {
        word: "audit",
        what: "check the audit log and its recordings, offline",
        example: "audit verify",
    },
    Command {
        word: "theme",
        what: "turn another terminal's colour scheme into a theme",
        example: "theme import Dracula.itermcolors",
    },
    Command {
        word: "terminfo",
        what: "print the terminal description, to install it on another computer",
        example: "terminfo | ssh HOST -- tic -x -",
    },
    Command {
        word: "config",
        what: "print every setting and default key, as a config file holds them",
        example: "config reference",
    },
    Command {
        word: "help",
        what: "show this help, or the help of one command",
        example: "help audit",
    },
];

/// The plugin tool's commands a person uses: `(usage, what)`, the first
/// word of the usage being the command. Its internal commands (compiling
/// for the cache, its clean-up, the sandbox launcher and the helpers the
/// window starts) are not here and are refused.
pub const PLUGIN_COMMANDS: &[(&str, &str)] = &[
    ("list", "installed plugins, state and trust"),
    ("info ID", "manifest, capabilities and grants of a plugin"),
    (
        "install FILE|ID",
        "install from a package file or the registry (asks first)",
    ),
    (
        "update [ID]",
        "update from the registry (asks for new capabilities)",
    ),
    ("remove ID [--purge]", "uninstall (and delete its data)"),
    ("enable ID", "enable (live in running windows)"),
    ("disable ID", "disable (live in running windows)"),
    (
        "grants ID [--revoke CAP]",
        "show or revoke capability grants",
    ),
    (
        "search [--offline] TEXT",
        "search the configured registry (network, on request only)",
    ),
    (
        "outdated [--offline]",
        "list registry updates for installed plugins (network, on request only)",
    ),
    (
        "registry [key KEY]",
        "show the configured registry, or pin its signing key",
    ),
    ("sync", "install exactly what plugins.lock pins"),
    ("dev DIR", "load an unpacked plugin in developer mode"),
    (
        "check DIR|plugin.toml",
        "validate a manifest and show what it would be granted",
    ),
    ("verify FILE SIG --key KEY", "verify a package signature"),
    ("pack DIR OUT", "write a plugin directory as a package"),
    (
        "sign FILE --key SECRET_KEY",
        "sign a package (minisign format, statement in the trusted comment)",
    ),
];

/// The first word of a plugin command's usage.
pub fn plugin_word(usage: &str) -> &str {
    usage.split(' ').next().unwrap_or(usage)
}

/// The words of `config`.
pub const CONFIG_WORDS: &[&str] = &["reference"];

/// The systems `config reference --system` names, as typed.
pub const SYSTEM_WORDS: &[(&str, System)] = &[
    ("linux", System::Linux),
    ("macos", System::MacOs),
    ("windows", System::Windows),
];

/// The two audit commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditAction {
    /// `verify`: check a log's chains offline.
    Verify,
    /// `scan-recordings`: look for text that is not hidden in recordings.
    ScanRecordings,
}

impl AuditAction {
    /// The word typed, which is also the audit program's own word.
    pub fn word(self) -> &'static str {
        match self {
            Self::Verify => "verify",
            Self::ScanRecordings => "scan-recordings",
        }
    }
}

/// The audit words, in the order of the help.
pub const AUDIT_WORDS: &[&str] = &["verify", "scan-recordings"];

/// An audit command: the folders named (none: the default ones) and the
/// options, in the order typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Audit {
    /// Which command.
    pub action: AuditAction,
    /// The folders (or files) named.
    pub folders: Vec<PathBuf>,
    /// The options with their values.
    pub options: Vec<OsString>,
}

/// What the helper program does with a command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Print this on standard output and exit 0 (help, the version).
    Print(String),
    /// Print this on standard error and exit with the status (a usage
    /// error).
    Fail(String, u8),
    /// A word this program does not take: a session word (answered with
    /// a pointer to the launcher) or an unknown one (answered with the
    /// nearest command). Printed on standard error, exit 2.
    Refused(String),
    /// Run the plugin tool with these words.
    Plugin(Vec<OsString>),
    /// Run the audit log's program.
    Audit(Audit),
    /// Import a colour scheme here.
    ImportTheme(ImportTheme),
    /// Print the terminfo source here.
    Terminfo,
}

fn me() -> &'static str {
    crabitty_brand::HELPER_BINARY_NAME
}

/// A word from the command line, printable on a terminal and short.
fn shown(word: &str) -> String {
    let mut s: String = word
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .take(64)
        .collect();
    if word.chars().count() > 64 {
        s.push('…');
    }
    s
}

fn is_help(word: &str) -> bool {
    matches!(word, "help" | "--help" | "-h")
}

/// What the helper program does with `args` (without the program's name).
/// `audit_folders` are the two default folders of `audit` (the window's,
/// then the daemon's), shown in its help; `None` when they cannot be
/// known.
pub fn plan(args: &[OsString], audit_folders: Option<&[PathBuf]>) -> Plan {
    let Some(first) = args.first() else {
        return Plan::Print(top_help());
    };
    let first = first.to_string_lossy();
    let rest = &args[1..];
    match first.as_ref() {
        "--help" | "-h" => Plan::Print(top_help()),
        "help" => help_topic(rest, audit_folders),
        "--version" | "-V" => Plan::Print(format!("{}\n", crate::version_line())),
        "plugin" => plan_plugin(rest),
        "audit" => plan_audit(rest, audit_folders),
        "theme" => plan_theme(rest),
        "terminfo" => plan_terminfo(rest),
        "config" => plan_config(rest),
        w => refuse(w),
    }
}

/// `help [COMMAND]`.
fn help_topic(rest: &[OsString], audit_folders: Option<&[PathBuf]>) -> Plan {
    let Some(topic) = rest.first() else {
        return Plan::Print(top_help());
    };
    match topic.to_string_lossy().as_ref() {
        "help" | "--help" | "-h" => Plan::Print(top_help()),
        "plugin" => Plan::Print(plugin_help()),
        "audit" => Plan::Print(audit_help(audit_folders)),
        "theme" => Plan::Print(theme_help()),
        "terminfo" => Plan::Print(terminfo_help()),
        "config" => Plan::Print(config_help()),
        w => refuse(w),
    }
}

/// The old spellings of the launcher, and what they are called here.
const OLD_SPELLINGS: &[(&str, &str)] = &[
    ("+plugin", "plugin"),
    ("+import-theme", "theme import"),
    ("+terminfo", "terminfo"),
];

/// The answer to a first word this program does not take.
fn refuse(word: &str) -> Plan {
    let me = me();
    let bin = crabitty_brand::BINARY_NAME;
    if is_launcher_word(word) {
        return Plan::Refused(format!(
            "{me}: sessions are driven with `{bin}`: try `{bin} {}`",
            shown(word)
        ));
    }
    if let Some((_, new)) = OLD_SPELLINGS.iter().find(|(old, _)| *old == word) {
        return Plan::Refused(format!(
            "{me}: `{}` is how `{bin}` spells it; here it is `{me} {new}`",
            shown(word)
        ));
    }
    if word.starts_with('-') {
        return Plan::Refused(format!(
            "{me}: `{}` is not an option of {me}; `{me} --help` lists the commands",
            shown(word)
        ));
    }
    let near = nearest(word, COMMANDS.iter().map(|c| c.word)).unwrap_or("help");
    Plan::Refused(format!(
        "{me}: `{}` is not a command; the nearest is `{me} {near}`, and `{me} --help` lists them all",
        shown(word)
    ))
}

/// A word the launcher takes first: a session command or an alias, the
/// commands it hands to the session executable, and `layout`.
pub fn is_launcher_word(word: &str) -> bool {
    crabitty_core::launch::session_command_word(word).is_some()
        || crate::PHASE6_WORDS.contains(&word)
        || word == crate::LAYOUT_WORD
}

/// The answer to a second word a group does not take.
fn refuse_in(group: &str, word: &str, words: &[&'static str]) -> Plan {
    let me = me();
    if word.starts_with('-') {
        return Plan::Refused(format!(
            "{me} {group}: `{}` is not an option here; `{me} {group} --help` lists the commands",
            shown(word)
        ));
    }
    let near = nearest(word, words.iter().copied()).unwrap_or("--help");
    Plan::Refused(format!(
        "{me} {group}: `{}` is not a command; the nearest is `{me} {group} {near}`, and `{me} {group} --help` lists them all",
        shown(word)
    ))
}

/// `plugin ...`.
fn plan_plugin(rest: &[OsString]) -> Plan {
    let Some(word) = rest.first() else {
        return Plan::Print(plugin_help());
    };
    let word = word.to_string_lossy();
    if is_help(&word) {
        return Plan::Print(plugin_help());
    }
    let Some((usage, what)) = PLUGIN_COMMANDS
        .iter()
        .find(|&&(u, _)| plugin_word(u) == word.as_ref())
    else {
        let words: Vec<&'static str> = PLUGIN_COMMANDS
            .iter()
            .map(|&(u, _)| plugin_word(u))
            .collect();
        return refuse_in("plugin", &word, &words);
    };
    if crabitty_core::launch::asks_for_help(&rest[1..]) {
        return Plan::Print(plugin_command_help(usage, what));
    }
    Plan::Plugin(rest.to_vec())
}

/// `audit verify|scan-recordings ...`.
fn plan_audit(rest: &[OsString], audit_folders: Option<&[PathBuf]>) -> Plan {
    let Some(word) = rest.first() else {
        return Plan::Print(audit_help(audit_folders));
    };
    let word = word.to_string_lossy();
    if is_help(&word) {
        return Plan::Print(audit_help(audit_folders));
    }
    let action = match word.as_ref() {
        "verify" => AuditAction::Verify,
        "scan-recordings" => AuditAction::ScanRecordings,
        w => return refuse_in("audit", w, AUDIT_WORDS),
    };
    let words = &rest[1..];
    if crabitty_core::launch::asks_for_help(words) {
        return Plan::Print(audit_help(audit_folders));
    }
    let me = me();
    let cmd = action.word();
    let usage = help::audit_usage(action);
    let mut audit = Audit {
        action,
        folders: Vec::new(),
        options: Vec::new(),
    };
    let mut one_log = false;
    let mut only_folders = false;
    let mut it = words.iter();
    while let Some(w) = it.next() {
        let s = w.to_string_lossy();
        if only_folders || !s.starts_with('-') {
            audit.folders.push(PathBuf::from(w));
            continue;
        }
        let takes_value = match (action, s.as_ref()) {
            (_, "--") => {
                only_folders = true;
                continue;
            }
            (AuditAction::Verify, "--pubkey" | "--pubkey-file" | "--anchor") => {
                one_log = true;
                true
            }
            (AuditAction::Verify, "--require-signed") => false,
            (AuditAction::ScanRecordings, "--pattern") => true,
            _ => {
                return Plan::Fail(
                    format!(
                        "{me} audit {cmd}: `{}` is not an option of this command\n{usage}",
                        shown(&s)
                    ),
                    EXIT_USAGE,
                );
            }
        };
        audit.options.push(w.clone());
        if takes_value {
            let Some(v) = it.next() else {
                return Plan::Fail(
                    format!("{me} audit {cmd}: `{s}` needs a value\n{usage}"),
                    EXIT_USAGE,
                );
            };
            audit.options.push(v.clone());
        }
    }
    if one_log && audit.folders.len() != 1 {
        return Plan::Fail(
            format!(
                "{me} audit {cmd}: --pubkey, --pubkey-file and --anchor belong to one log: \
                 name its folder (or its export file) after `{cmd}`\n{usage}"
            ),
            EXIT_USAGE,
        );
    }
    Plan::Audit(audit)
}

/// `theme import FILE [--name NAME] [--force]`.
fn plan_theme(rest: &[OsString]) -> Plan {
    let Some(word) = rest.first() else {
        return Plan::Print(theme_help());
    };
    let word = word.to_string_lossy();
    if is_help(&word) {
        return Plan::Print(theme_help());
    }
    if word != "import" {
        return refuse_in("theme", &word, &["import"]);
    }
    let words = &rest[1..];
    if crabitty_core::launch::asks_for_help(words) {
        return Plan::Print(theme_help());
    }
    let me = me();
    let usage = help::THEME_USAGE.replace("{me}", me);
    let fail = |m: String| Plan::Fail(format!("{me} theme import: {m}\n{usage}"), EXIT_USAGE);
    let (mut file, mut name, mut force) = (None::<PathBuf>, None::<String>, false);
    let mut it = words.iter();
    while let Some(w) = it.next() {
        match w.to_str() {
            Some("--force") => force = true,
            Some("--name") => {
                let Some(v) = it.next() else {
                    return fail("--name needs a value".into());
                };
                match v.to_str() {
                    Some(v) => name = Some(v.to_owned()),
                    None => return fail("the name must be plain text".into()),
                }
            }
            Some(s) if s.starts_with('-') => {
                return fail(format!("`{}` is not an option of this command", shown(s)));
            }
            _ if file.is_none() => file = Some(PathBuf::from(w)),
            _ => {
                return fail(format!(
                    "one file at a time; `{}` is one too many",
                    shown(&w.to_string_lossy())
                ));
            }
        }
    }
    let Some(file) = file else {
        return fail("name the colour scheme file to import".into());
    };
    Plan::ImportTheme(ImportTheme { file, name, force })
}

/// `terminfo`.
fn plan_terminfo(rest: &[OsString]) -> Plan {
    if rest.is_empty() {
        return Plan::Terminfo;
    }
    if crabitty_core::launch::asks_for_help(rest) || rest[0] == "help" {
        return Plan::Print(terminfo_help());
    }
    let me = me();
    Plan::Fail(
        format!("{me} terminfo takes no other words\nusage: {me} terminfo"),
        EXIT_USAGE,
    )
}

/// `config reference [--system linux|macos|windows]`: the reference config
/// file of that system (this one without `--system`), printed here.
fn plan_config(rest: &[OsString]) -> Plan {
    let Some(word) = rest.first() else {
        return Plan::Print(config_help());
    };
    let word = word.to_string_lossy();
    if is_help(&word) {
        return Plan::Print(config_help());
    }
    if word != "reference" {
        return refuse_in("config", &word, CONFIG_WORDS);
    }
    let words = &rest[1..];
    if crabitty_core::launch::asks_for_help(words) {
        return Plan::Print(config_help());
    }
    let me = me();
    let usage = help::CONFIG_USAGE.replace("{me}", me);
    let fail = |m: String| Plan::Fail(format!("{me} config reference: {m}\n{usage}"), EXIT_USAGE);
    let mut system = System::current();
    let mut it = words.iter();
    while let Some(w) = it.next() {
        let w = w.to_string_lossy();
        let value = match w.as_ref() {
            "--system" => match it.next() {
                Some(v) => v.to_string_lossy().into_owned(),
                None => return fail("--system needs a value: linux, macos or windows".into()),
            },
            s => match s.strip_prefix("--system=") {
                Some(v) => v.to_owned(),
                None => {
                    return fail(format!("`{}` is not an option of this command", shown(s)));
                }
            },
        };
        let Some((_, s)) = SYSTEM_WORDS.iter().find(|(name, _)| *name == value) else {
            return fail(format!(
                "`{}` is not a system this command knows: name linux, macos or windows",
                shown(&value)
            ));
        };
        system = *s;
    }
    Plan::Print(crabitty_core::settings::reference::reference_text(system))
}

/// The edit distance between two words (insertions, deletions and
/// substitutions of characters).
pub fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let here = row[j + 1];
            row[j + 1] = if ca == *cb {
                prev
            } else {
                1 + prev.min(here).min(row[j])
            };
            prev = here;
        }
    }
    row[b.len()]
}

/// The word of `choices` nearest to `word` (ignoring case and leading `+`
/// or `-`), the first on a tie; `None` without choices.
pub fn nearest<'a>(word: &str, choices: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let w = word.trim_start_matches(['+', '-']).to_lowercase();
    let mut best: Option<(&str, usize)> = None;
    for c in choices {
        let d = distance(&w, c);
        if best.is_none_or(|(_, bd)| d < bd) {
            best = Some((c, d));
        }
    }
    best.map(|(c, _)| c)
}

/// The audit log's two data folders under the application's data folder
/// `data` (`crabitty_config::dirs::AppDirs::data`): the window's, then the
/// daemon's.
pub fn audit_data_folders(data: &Path) -> [PathBuf; 2] {
    let d = data.join("plugins").join(AUDIT_LOG_ID);
    [d.join("data"), d.join(format!("data{DAEMON_DATA_SUFFIX}"))]
}

/// The places the audit log's program is looked for, in order, for an
/// executable in `bin` on the system `os` (a `std::env::consts::OS` value)
/// of build `version`: `<id>/bin/<program>` in each folder of bundled
/// plugins (`crabitty_config::dirs::bundled_candidates_on`, the folders
/// every program searches), then on macOS the bundle's programs folder
/// (`crabitty_config::dirs::bundled_program_dir`) when that is another.
pub fn audit_program_candidates(bin: &Path, os: &str, version: &str) -> Vec<PathBuf> {
    let file = if os == "windows" {
        format!("{AUDIT_LOG_PROGRAM}.exe")
    } else {
        AUDIT_LOG_PROGRAM.to_owned()
    };
    let mut v: Vec<PathBuf> = crabitty_config::dirs::bundled_candidates_on(bin, os, version)
        .into_iter()
        .map(|d| d.join(AUDIT_LOG_ID).join("bin").join(&file))
        .collect();
    if os == "macos" {
        let p = crabitty_config::dirs::bundled_program_dir(bin, AUDIT_LOG_ID).join(&file);
        if !v.contains(&p) {
            v.push(p);
        }
    }
    v
}

/// The audit log's program for the executable `exe`: the first of
/// [`audit_program_candidates`] that is a file.
pub fn audit_program_near(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent()?;
    audit_program_candidates(bin, std::env::consts::OS, crabitty_config::dirs::VERSION)
        .into_iter()
        .find(|p| p.is_file())
}

/// The audit program's words for `audit`: its command, the folders (the
/// default ones that `exists` when none was named), then the options.
/// `Err` is the answer when there is nothing to read: the defaults are
/// not known, or none of them exists (for `scan-recordings` that is
/// "nothing found", exit 0; for `verify` a read error, exit 2).
pub fn audit_argv(
    audit: &Audit,
    defaults: Option<&[PathBuf]>,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<Vec<OsString>, Plan> {
    let me = me();
    let cmd = audit.action.word();
    let folders = if audit.folders.is_empty() {
        let Some(defaults) = defaults else {
            return Err(Plan::Fail(
                format!(
                    "{me} audit {cmd}: the audit log's data folders are not known here \
                     (no home folder): name a folder"
                ),
                EXIT_USAGE,
            ));
        };
        let found: Vec<PathBuf> = defaults.iter().filter(|p| exists(p)).cloned().collect();
        if found.is_empty() {
            let listed = defaults
                .iter()
                .map(|p| shown(&p.display().to_string()))
                .collect::<Vec<_>>()
                .join(" and ");
            return Err(match audit.action {
                AuditAction::ScanRecordings => Plan::Print(format!(
                    "No recordings were found: the audit log has no data folder yet ({listed}).\n"
                )),
                AuditAction::Verify => Plan::Fail(
                    format!(
                        "{me} audit verify: no audit log was found: \
                         the audit log has no data folder yet ({listed})"
                    ),
                    EXIT_USAGE,
                ),
            });
        }
        found
    } else {
        audit.folders.clone()
    };
    let mut argv: Vec<OsString> = vec![cmd.into()];
    argv.extend(folders.into_iter().map(PathBuf::into_os_string));
    argv.extend(audit.options.iter().cloned());
    Ok(argv)
}

/// The paths this executable is known by: what the system says, then the
/// same with links resolved when that is another place (a link on `PATH`
/// to an installed copy).
fn own_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(real) = std::fs::canonicalize(&exe)
            && real != exe
        {
            v.push(exe);
            v.push(real);
        } else {
            v.push(exe);
        }
    }
    v
}

/// The default audit folders of this account, when they can be known.
pub fn default_audit_folders() -> Option<[PathBuf; 2]> {
    crabitty_config::dirs::AppDirs::from_env().map(|d| audit_data_folders(&d.data))
}

/// Carries out `plan` and returns the exit status.
pub fn run(plan: Plan, defaults: Option<&[PathBuf]>) -> ExitCode {
    let me = me();
    match plan {
        Plan::Print(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Plan::Fail(text, code) => {
            eprintln!("{text}");
            ExitCode::from(code)
        }
        Plan::Refused(text) => {
            eprintln!("{text}");
            ExitCode::from(EXIT_USAGE)
        }
        Plan::Terminfo => crate::print_terminfo(),
        Plan::ImportTheme(t) => crate::import_theme_as(&t, &format!("{me} theme import")),
        Plan::Plugin(words) => {
            let tool = own_paths().iter().find_map(|p| crate::plugin_tool_near(p));
            let Some(tool) = tool else {
                eprintln!(
                    "{me} plugin: the plugin tool ({}) was not found beside {me} or in <prefix>/lib/{}",
                    crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
                    crabitty_brand::DIR_NAME
                );
                return ExitCode::FAILURE;
            };
            exec(&tool, &words, 1)
        }
        Plan::Audit(audit) => {
            let argv = match audit_argv(&audit, defaults, &|p: &Path| p.is_dir()) {
                Ok(a) => a,
                Err(answer) => return run(answer, defaults),
            };
            let program = own_paths().iter().find_map(|p| audit_program_near(p));
            let Some(program) = program else {
                eprintln!(
                    "{me} audit: the audit log's program was not found among the bundled plugins \
                     beside {me} or in <prefix>/lib/{}/plugins",
                    crabitty_brand::DIR_NAME
                );
                return ExitCode::from(EXIT_USAGE);
            };
            exec(&program, &argv, EXIT_USAGE)
        }
    }
}

/// Replaces this process with `program` (Unix), or runs it and returns its
/// status (Windows); `fail` is the status when it cannot be started.
fn exec(program: &Path, args: &[OsString], fail: u8) -> ExitCode {
    let mut c = std::process::Command::new(program);
    c.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let e = c.exec();
        eprintln!("{}: cannot start {}: {e}", me(), program.display());
        ExitCode::from(fail)
    }
    #[cfg(not(unix))]
    {
        match c.status() {
            Ok(s) => ExitCode::from(s.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1)),
            Err(e) => {
                eprintln!("{}: cannot start {}: {e}", me(), program.display());
                ExitCode::from(fail)
            }
        }
    }
}

#[cfg(test)]
mod tests;
