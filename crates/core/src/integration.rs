//! Shell integration: injecting our scripts without editing the user's
//! files (`docs/specs/daily-driver.md` section 7; owner spec 5.5).
//!
//! The scripts live in `crates/core/shell-integration/` and are compiled
//! into the binary. Before a pane spawns a recognised shell, [`prepare`]
//! writes the ones that must be files, once per content hash, into a
//! private directory (`$XDG_RUNTIME_DIR/<DIR_NAME>/shell-integration/<hash>/`,
//! mode 0700, owner checked; without `XDG_RUNTIME_DIR` the cache directory
//! with the same checks; Windows `%LOCALAPPDATA%\<DIR_NAME>\
//! shell-integration\<hash>\`) and returns how to change the command:
//!
//! | Shell | Injection |
//! |---|---|
//! | bash | `--rcfile <dir>/bash/<DIR_NAME>.bash`; the script reads the files bash would have read (a login shell is started as a non-login shell and the script reads the login files) |
//! | zsh | `ZDOTDIR=<dir>/zsh`, the user's `ZDOTDIR` saved in `<ENV_PREFIX>_ZSH_ZDOTDIR` and restored by our `.zshenv` |
//! | fish | `<dir>` prepended to `XDG_DATA_DIRS` (fish reads `fish/vendor_conf.d`), the old value saved in `<ENV_PREFIX>_XDG_DATA_DIRS` and restored by the script |
//! | PowerShell | `-NoExit -Command <script text>` appended (text, not a file, so every execution policy allows it) |
//! | nushell | `--execute <script text>` appended (turns nushell's own `shell_integration` settings on) |
//! | cmd | `PROMPT` set to emit OSC 133 marks, only when unset |
//!
//! `<DIR_NAME>` and `<ENV_PREFIX>` are `crabitty_brand::DIR_NAME` and
//! `crabitty_brand::ENV_PREFIX`; the scripts are templates in which
//! `@NAME@` and `@PREFIX@` are replaced by them.
//!
//! Everything a shell reports back (OSC 133, OSC 7) is untrusted: see
//! [`validated_cwd`] for the only use of a reported directory.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::profile::ShellKind;

/// Changes to a pane's command line and environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Injection {
    /// Arguments inserted before the user's arguments.
    pub prepend_args: Vec<OsString>,
    /// Arguments appended after them.
    pub append_args: Vec<OsString>,
    /// Variables set (after the user's `shell.env`, so the user can still
    /// override them deliberately).
    pub set_env: Vec<(OsString, OsString)>,
    /// The script directory, if one was written.
    pub dir: Option<PathBuf>,
    /// Replaces the user's arguments (before `prepend_args` and
    /// `append_args` are added) when `Some`. Used for bash started as a
    /// login shell: `-l`/`--login` are removed because the script reads the
    /// login files itself (bash ignores `--rcfile` in a login shell).
    pub replace_args: Option<Vec<OsString>>,
    /// Overrides the Unix login flag (`argv[0]` with a leading `-`) when
    /// `Some`; bash login shells are started as non-login shells, see
    /// [`replace_args`](Self::replace_args).
    pub login: Option<bool>,
}

impl Injection {
    /// No change.
    pub fn none() -> Self {
        Self::default()
    }

    /// Whether this changes nothing.
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }

    /// `args` with this injection applied.
    pub fn apply_args(&self, args: &[OsString]) -> Vec<OsString> {
        let base = self.replace_args.as_deref().unwrap_or(args);
        let mut out = self.prepend_args.clone();
        out.extend(base.iter().cloned());
        out.extend(self.append_args.iter().cloned());
        out
    }
}

/// Why the scripts could not be prepared (the pane starts without them and
/// the reason is logged once).
#[derive(Debug)]
pub enum IntegrationError {
    /// No private directory could be made or verified.
    Directory(std::io::Error),
    /// Writing a script failed.
    Write(std::io::Error),
}

impl std::fmt::Display for IntegrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Directory(e) => write!(f, "shell integration directory: {e}"),
            Self::Write(e) => write!(f, "shell integration script: {e}"),
        }
    }
}

impl std::error::Error for IntegrationError {}

// ---------------------------------------------------------------- scripts

const BASH: &str = include_str!("../shell-integration/bash/integration.bash");
const ZSH: &str = include_str!("../shell-integration/zsh/.zshenv");
const FISH: &str = include_str!("../shell-integration/fish/integration.fish");
const NU: &str = include_str!("../shell-integration/nushell/integration.nu");
const POWERSHELL: &str = include_str!("../shell-integration/powershell/integration.ps1");

/// The `PROMPT` given to cmd when the user has none (`prompt /?`: `$E` is
/// ESC, `$P` the drive and path, `$G` `>`): D for the previous command,
/// A, the usual `$P$G`, B.
pub const CMD_PROMPT: &str = "$e]133;D$e\\$e]133;A$e\\$P$G$e]133;B$e\\";

/// Fills a script template with the brand constants.
pub fn render(template: &str) -> String {
    template
        .replace("@NAME@", crabitty_brand::DIR_NAME)
        .replace("@PREFIX@", crabitty_brand::ENV_PREFIX)
}

/// The scripts written to the private directory: (path relative to the
/// hash directory, `/`-separated; rendered text).
pub fn script_files() -> Vec<(String, String)> {
    let name = crabitty_brand::DIR_NAME;
    vec![
        (format!("bash/{name}.bash"), render(BASH)),
        ("zsh/.zshenv".to_owned(), render(ZSH)),
        (format!("fish/vendor_conf.d/{name}.fish"), render(FISH)),
        (
            format!("terminfo/{}.terminfo", crabitty_brand::TERM_NAME),
            crate::env::TERMINFO_SOURCE.to_owned(),
        ),
    ]
}

/// The PowerShell script text (passed with `-Command`).
pub fn powershell_script() -> String {
    render(POWERSHELL)
}

/// The nushell script text (passed with `--execute`).
pub fn nushell_script() -> String {
    render(NU)
}

/// The name of the hash directory: 16 hex digits of a 64-bit FNV-1a over
/// every file's path and text, so a new build with changed scripts writes
/// a new directory and running shells keep reading the old one.
pub fn content_hash() -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for &b in (bytes.len() as u64).to_le_bytes().iter().chain(bytes) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for (path, text) in script_files() {
        eat(path.as_bytes());
        eat(text.as_bytes());
    }
    format!("{h:016x}")
}

// ---------------------------------------------------------------- variables

/// `<ENV_PREFIX>_<suffix>`.
fn private_var(suffix: &str) -> String {
    format!("{}_{suffix}", crabitty_brand::ENV_PREFIX)
}

/// The private variables the injection may set; every one is removed by
/// the script before the first prompt.
pub fn private_variables() -> Vec<String> {
    ["BASH_LOGIN", "ZSH_ZDOTDIR", "XDG_DATA_DIRS", "JOBS_TOKEN"]
        .iter()
        .map(|s| private_var(s))
        .collect()
}

/// `<ENV_PREFIX>_JOBS_TOKEN`: the pane's secret, moved into an unexported
/// shell variable and removed from the environment by the scripts before
/// anything else runs (PowerShell: after the profiles, which run before
/// the script), so no program started from the shell inherits it. bash,
/// zsh and fish carry it in their job reports (background-tasks spec 7.2,
/// given with `jobs.enabled`); every script, PowerShell included, signs its
/// prompt marks with it ([`MARK_KEY_OPTION`]).
pub fn jobs_token_variable() -> String {
    private_var("JOBS_TOKEN")
}

/// The option the scripts add to each OSC 133 mark they write, followed by
/// the pane's secret: `OSC 133 ; C ; k=<secret>` (after a command end's
/// status: `D ; <status> ; k=<secret>`). Programs that follow the public
/// description of the marks ignore options they do not know; the engine
/// reports a mark with the pane's own secret as signed
/// (`Terminal::set_mark_key`), and the window, the session daemon and the
/// capture tell the shell's marks from any other program's by it
/// ([`crate::capture::MarkNest`]). The secret never leaves this computer.
pub const MARK_KEY_OPTION: &str = "k=";

/// The secret a pane's shell signs its marks with: the value of
/// [`jobs_token_variable`] in the environment changes `env` of its
/// command (the last one wins), when it has the shape of a secret.
pub fn mark_key(env: &[(OsString, Option<OsString>)]) -> Option<Vec<u8>> {
    let name = jobs_token_variable();
    let (_, v) = env.iter().rev().find(|(k, _)| *k == *name)?;
    let v = v.as_ref()?.to_str()?;
    crate::jobs::is_token(v).then(|| v.as_bytes().to_vec())
}

// ---------------------------------------------------------------- arguments

/// Whether a shell started with `args` is one we inject into (spec 7.2,
/// "When it is not injected"): not with a command (`-c`), a script, or an
/// option that skips or replaces the startup files. WSL and other shells:
/// never.
pub fn wants_injection(kind: ShellKind, args: &[String]) -> bool {
    match kind {
        ShellKind::Bash => posix_args_allow(args, &BASH_RULES),
        ShellKind::Zsh => posix_args_allow(args, &ZSH_RULES),
        ShellKind::Fish => posix_args_allow(args, &FISH_RULES),
        ShellKind::Nu => posix_args_allow(args, &NU_RULES),
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            powershell_args_allow(args, kind == ShellKind::Pwsh)
        }
        ShellKind::Cmd => true,
        ShellKind::Wsl | ShellKind::Other => false,
    }
}

/// Option rules of one POSIX-style shell.
struct Rules {
    /// Long options after which nothing is injected.
    long_refuse: &'static [&'static str],
    /// Long options that take the next argument as their value (unless
    /// written `--opt=value`).
    long_value: &'static [&'static str],
    /// Single-letter options after which nothing is injected.
    short_refuse: &'static [u8],
    /// Single-letter options that take a value (the rest of the cluster, or
    /// the next argument).
    short_value: &'static [u8],
    /// `-o NAME` / `+o NAME` values that refuse (zsh `-o norcs`).
    option_refuse: &'static [&'static str],
}

// bash manual, "Invoking Bash": -c runs a command; --rcfile/--init-file,
// --norc and --posix change the startup files; --help/--version exit; -o
// and -O take an option name.
const BASH_RULES: Rules = Rules {
    long_refuse: &[
        "rcfile",
        "init-file",
        "norc",
        "posix",
        "help",
        "version",
        "dump-strings",
        "dump-po-strings",
        "pretty-print",
    ],
    long_value: &[],
    short_refuse: b"cDs",
    short_value: b"oO",
    option_refuse: &["posix"],
};

// zsh manual, "Invocation": -c runs a command; -f (NO_RCS) skips the
// startup files; -o/+o take an option name.
const ZSH_RULES: Rules = Rules {
    long_refuse: &["no-rcs", "norcs", "help", "version"],
    long_value: &["emulate"],
    short_refuse: b"cfs",
    short_value: b"o",
    option_refuse: &["norcs", "no_rcs", "no-rcs"],
};

// fish(1): -c/--command runs a command, -N/--no-config skips the
// configuration, -n/--no-execute only parses; -C/--init-command,
// -d/--debug, -o/--debug-output, -f/--features, -p/--profile* take values.
const FISH_RULES: Rules = Rules {
    long_refuse: &[
        "command",
        "no-config",
        "no-execute",
        "help",
        "version",
        "print-rusage-self",
        "print-debug-categories",
    ],
    long_value: &[
        "init-command",
        "debug",
        "debug-output",
        "features",
        "profile",
        "profile-startup",
    ],
    short_refuse: b"cNnhv",
    short_value: b"Cdofp",
    option_refuse: &[],
};

// nu --help: -c/--commands runs commands, -n/--no-config-file skips the
// configuration, -e/--execute is ours; the listed long options take values.
const NU_RULES: Rules = Rules {
    long_refuse: &[
        "commands",
        "no-config-file",
        "execute",
        "help",
        "version",
        "stdin",
        "lsp",
        "ide-goto-def",
        "ide-hover",
        "ide-complete",
        "ide-check",
        "ide-ast",
        "testbin",
        "mcp",
    ],
    long_value: &[
        "config",
        "env-config",
        "include-path",
        "log-level",
        "log-target",
        "log-include",
        "log-exclude",
        "plugin-config",
        "plugins",
        "table-mode",
        "error-style",
        "experimental-options",
        "threads",
    ],
    short_refuse: b"cnehv",
    short_value: b"Imt",
    option_refuse: &[],
};

fn posix_args_allow(args: &[String], rules: &Rules) -> bool {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        i += 1;
        if a == "--" || a == "-" {
            // Everything after is a script or its arguments.
            return i >= args.len() && a == "-";
        }
        if let Some(long) = a.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, _)) => (n, true),
                None => (long, false),
            };
            if rules.long_refuse.contains(&name) {
                return false;
            }
            if rules.long_value.contains(&name) && !inline {
                i += 1;
            }
            continue;
        }
        let cluster = a.strip_prefix('-').or_else(|| a.strip_prefix('+'));
        let Some(cluster) = cluster.filter(|c| !c.is_empty()) else {
            // A script (or `+`): not interactive.
            return false;
        };
        let bytes = cluster.as_bytes();
        for (j, b) in bytes.iter().enumerate() {
            if rules.short_refuse.contains(b) {
                return false;
            }
            if rules.short_value.contains(b) {
                let value = if j + 1 < bytes.len() {
                    Some(&cluster[j + 1..])
                } else {
                    let v = args.get(i).map(String::as_str);
                    i += 1;
                    v
                };
                if *b == b'o'
                    && let Some(v) = value
                    && rules
                        .option_refuse
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(v))
                {
                    return false;
                }
                break;
            }
        }
    }
    true
}

/// PowerShell parameters (about_Pwsh, powershell.exe -?): names may be
/// abbreviated and start with `-`, `--` or `/`. Refused: a command, a file,
/// an encoded command, non-interactive mode, help and version; a bare
/// argument is a file for `pwsh` and a command for `powershell.exe`.
fn powershell_args_allow(args: &[String], _pwsh: bool) -> bool {
    const REFUSE: &[&str] = &[
        "command",
        "commandwithargs",
        "file",
        "encodedcommand",
        "encodedarguments",
        "noninteractive",
        "help",
        "version",
        "?",
    ];
    const VALUE: &[&str] = &[
        "workingdirectory",
        "wd",
        "executionpolicy",
        "ep",
        "configurationname",
        "configurationfile",
        "custompipename",
        "settingsfile",
        "inputformat",
        "outputformat",
        "windowstyle",
        "psconsolefile",
    ];
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        let name = a
            .strip_prefix("--")
            .or_else(|| a.strip_prefix('-'))
            .or_else(|| a.strip_prefix('/'));
        let Some(name) = name.filter(|n| !n.is_empty()) else {
            return false;
        };
        let name = name.split(':').next().unwrap_or(name).to_ascii_lowercase();
        // The documented short forms, then prefixes of three or more
        // letters of the refused names (`-com`, `-noni`; `-nop` and `-noe`
        // are other parameters).
        let refused = matches!(name.as_str(), "c" | "f" | "e" | "ec" | "cwa" | "h" | "v")
            || REFUSE
                .iter()
                .any(|r| *r == name || (name.len() >= 3 && r.starts_with(name.as_str())));
        if refused {
            return false;
        }
        if VALUE.contains(&name.as_str())
            || VALUE
                .iter()
                .any(|v| v.starts_with(name.as_str()) && name.len() >= 3)
        {
            i += 1;
        }
    }
    true
}

/// bash `-l`/`--login` removed from `args` (single-letter clusters keep
/// their other letters); `None` when there was none.
fn without_bash_login(args: &[String]) -> Option<Vec<OsString>> {
    let mut found = false;
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        if a == "--login" {
            found = true;
            continue;
        }
        if let Some(cluster) = a.strip_prefix('-')
            && !cluster.starts_with('-')
            && !cluster.is_empty()
            && cluster.contains('l')
            && !cluster.contains(['o', 'O'])
        {
            found = true;
            let rest: String = cluster.chars().filter(|&c| c != 'l').collect();
            if !rest.is_empty() {
                out.push(OsString::from(format!("-{rest}")));
            }
            continue;
        }
        out.push(OsString::from(a));
    }
    found.then_some(out)
}

// ---------------------------------------------------------------- plan

/// What [`prepare_with`] needs to know about the spawn.
pub struct Context<'a> {
    /// The child's environment before injection (the inherited environment
    /// with the user's `shell.env` applied).
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// The pane was configured as a Unix login shell (`shell.login`).
    pub login: bool,
    /// Windows path and environment rules.
    pub windows: bool,
    /// Where hash directories are made (the `shell-integration` directory);
    /// `None` uses [`default_base_dir`].
    pub base_dir: Option<PathBuf>,
}

/// The injection for `kind` started with `args` (the user's arguments, used
/// to detect PowerShell's `-Command`/`-File` and bash's `--rcfile`, which
/// turn injection off). Uses this process's environment; a pane spawn uses
/// [`crate::env::pane_command`], which also passes the user's `shell.env`
/// and login setting.
pub fn prepare(kind: ShellKind, args: &[String]) -> Result<Injection, IntegrationError> {
    let env = |k: &str| std::env::var_os(k);
    prepare_with(
        kind,
        args,
        &Context {
            env: &env,
            login: false,
            windows: cfg!(windows),
            base_dir: None,
        },
    )
}

/// [`prepare`] with everything it reads passed in.
pub fn prepare_with(
    kind: ShellKind,
    args: &[String],
    ctx: &Context<'_>,
) -> Result<Injection, IntegrationError> {
    if !wants_injection(kind, args) {
        return Ok(Injection::none());
    }
    let dir = if matches!(kind, ShellKind::Bash | ShellKind::Zsh | ShellKind::Fish) {
        let base = match &ctx.base_dir {
            Some(b) => b.clone(),
            None => base_dir_from(ctx.windows, ctx.env).ok_or_else(|| {
                IntegrationError::Directory(std::io::Error::other(
                    "neither XDG_RUNTIME_DIR nor a cache directory is set",
                ))
            })?,
        };
        Some(materialise(&base)?)
    } else {
        None
    };
    let mut inj = plan(kind, args, ctx, dir.as_deref());
    // PowerShell reports no jobs, so the spawner gives it no job secret:
    // its own secret, to sign its marks with ([`MARK_KEY_OPTION`]).
    if matches!(kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell)
        && !inj.is_none()
        && let Some(t) = crate::jobs::JobsToken::generate()
    {
        inj.set_env
            .push((jobs_token_variable().into(), t.as_str().into()));
    }
    Ok(inj)
}

/// The injection for a shell, given the hash directory the scripts are in
/// (`None` for the shells that need no file). Pure.
pub fn plan(kind: ShellKind, args: &[String], ctx: &Context<'_>, dir: Option<&Path>) -> Injection {
    if !wants_injection(kind, args) {
        return Injection::none();
    }
    let os = |s: &str| OsString::from(s);
    let path_arg = |p: PathBuf| -> OsString {
        if ctx.windows {
            // Git Bash (MSYS2) accepts `C:/...`; backslashes would be escapes
            // in some of its contexts.
            OsString::from(p.to_string_lossy().replace('\\', "/"))
        } else {
            p.into_os_string()
        }
    };
    let mut inj = Injection::none();
    match kind {
        ShellKind::Bash => {
            let Some(dir) = dir else { return inj };
            let file = dir
                .join("bash")
                .join(format!("{}.bash", crabitty_brand::DIR_NAME));
            inj.prepend_args = vec![os("--rcfile"), path_arg(file)];
            let stripped = without_bash_login(args);
            if ctx.login || stripped.is_some() {
                inj.set_env
                    .push((private_var("BASH_LOGIN").into(), os("1")));
                inj.login = Some(false);
                inj.replace_args = stripped;
            }
            inj.dir = Some(dir.to_path_buf());
        }
        ShellKind::Zsh => {
            let Some(dir) = dir else { return inj };
            if let Some(user) = (ctx.env)("ZDOTDIR") {
                inj.set_env.push((private_var("ZSH_ZDOTDIR").into(), user));
            }
            inj.set_env
                .push((os("ZDOTDIR"), dir.join("zsh").into_os_string()));
            inj.dir = Some(dir.to_path_buf());
        }
        ShellKind::Fish => {
            let Some(dir) = dir else { return inj };
            let sep = if ctx.windows { ";" } else { ":" };
            let old = (ctx.env)("XDG_DATA_DIRS");
            let mut value = dir.as_os_str().to_owned();
            match &old {
                Some(v) if !v.is_empty() => {
                    value.push(sep);
                    value.push(v);
                }
                // XDG Base Directory spec: unset or empty means
                // /usr/local/share/:/usr/share/.
                _ if !ctx.windows => value.push(":/usr/local/share/:/usr/share/"),
                _ => {}
            }
            if let Some(v) = old {
                inj.set_env.push((private_var("XDG_DATA_DIRS").into(), v));
            }
            inj.set_env.push((os("XDG_DATA_DIRS"), value));
            inj.dir = Some(dir.to_path_buf());
        }
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            inj.append_args = vec![os("-NoExit"), os("-Command"), os(&powershell_script())];
        }
        ShellKind::Nu => {
            inj.append_args = vec![os("--execute"), os(&nushell_script())];
        }
        ShellKind::Cmd => {
            if (ctx.env)("PROMPT").is_none() {
                inj.set_env.push((os("PROMPT"), os(CMD_PROMPT)));
            }
        }
        ShellKind::Wsl | ShellKind::Other => {}
    }
    inj
}

// ---------------------------------------------------------------- directory

/// The `shell-integration` directory for this platform (the hash
/// directories are made inside it): `$XDG_RUNTIME_DIR/<DIR_NAME>/
/// shell-integration`, else `<cache dir>/<DIR_NAME>/shell-integration`;
/// Windows `%LOCALAPPDATA%\<DIR_NAME>\shell-integration`. Relative values
/// are ignored. Never `/tmp` (spec 23).
pub fn default_base_dir() -> Option<PathBuf> {
    base_dir_from(cfg!(windows), &|k| std::env::var_os(k))
}

fn base_dir_from(windows: bool, env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let name = crabitty_brand::DIR_NAME;
    if windows {
        let local = env("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)?;
        if !local.is_absolute() && !local.to_string_lossy().contains(':') {
            return None;
        }
        return Some(local.join(name).join("shell-integration"));
    }
    let abs = |k: &str| {
        env(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    if let Some(run) = abs("XDG_RUNTIME_DIR") {
        return Some(run.join(name).join("shell-integration"));
    }
    let cache = abs("XDG_CACHE_HOME").or_else(|| abs("HOME").map(|h| h.join(".cache")))?;
    Some(cache.join(name).join("shell-integration"))
}

/// Writes the scripts into `<base>/<hash>/` and returns that directory.
///
/// Unix checks (spec 7.2): `base` and the hash directory and every
/// directory under it are created with mode 0700; after creation each is
/// opened and checked with `fstat` (a directory, not a symlink, owned by
/// us, no group or other access); `base`'s parent must be ours and not
/// writable by others. A failed check means the scripts are not used.
/// Files are written to a temporary name and renamed into place; an
/// existing file whose content differs (or that is not a regular file) is
/// replaced.
pub fn materialise(base: &Path) -> Result<PathBuf, IntegrationError> {
    let dir = base.join(content_hash());
    make_private_dir(base)?;
    make_private_dir(&dir)?;
    for (rel, text) in script_files() {
        let mut path = dir.clone();
        let parts: Vec<&str> = rel.split('/').collect();
        let (file, subdirs) = parts.split_last().expect("non-empty path");
        for d in subdirs {
            path.push(d);
            make_private_dir(&path)?;
        }
        path.push(file);
        write_if_changed(&path, text.as_bytes()).map_err(IntegrationError::Write)?;
    }
    #[cfg(unix)]
    check_ownership(base, &dir).map_err(IntegrationError::Directory)?;
    Ok(dir)
}

fn make_private_dir(path: &Path) -> Result<(), IntegrationError> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(path).map_err(IntegrationError::Directory)?;
    let meta = std::fs::symlink_metadata(path).map_err(IntegrationError::Directory)?;
    if !meta.is_dir() {
        return Err(IntegrationError::Directory(std::io::Error::other(format!(
            "{} is not a directory",
            path.display()
        ))));
    }
    Ok(())
}

/// The directory checks of [`materialise`]. Our own uid is learnt from a
/// file we create (its owner is our effective uid), which needs no
/// `unsafe` and no extra dependency.
#[cfg(unix)]
fn check_ownership(base: &Path, dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let probe = dir.join(format!(".probe{}", std::process::id()));
    let _ = std::fs::remove_file(&probe);
    let uid = {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        let uid = f.metadata()?.uid();
        drop(f);
        let _ = std::fs::remove_file(&probe);
        uid
    };
    let bad = |p: &Path, why: &str| {
        std::io::Error::other(format!(
            "{}: {why}; shell integration not used",
            p.display()
        ))
    };
    // fstat on an open handle of each directory, compared with lstat of the
    // path so a symlink swapped in is noticed.
    let check = |p: &Path, mask: u32| -> std::io::Result<()> {
        let l = std::fs::symlink_metadata(p)?;
        if !l.is_dir() {
            return Err(bad(p, "not a directory"));
        }
        let f = std::fs::File::open(p)?;
        let m = f.metadata()?;
        if m.ino() != l.ino() || m.dev() != l.dev() {
            return Err(bad(p, "changed while checked"));
        }
        if m.uid() != uid {
            return Err(bad(p, "not owned by this user"));
        }
        if m.mode() & mask != 0 {
            return Err(bad(p, "accessible by other users"));
        }
        Ok(())
    };
    if let Some(parent) = base.parent() {
        check(parent, 0o022)?;
    }
    check(base, 0o077)?;
    check(dir, 0o077)?;
    for (rel, _) in script_files() {
        let mut p = dir.to_path_buf();
        let parts: Vec<&str> = rel.split('/').collect();
        for d in &parts[..parts.len() - 1] {
            p.push(d);
            check(&p, 0o077)?;
        }
    }
    Ok(())
}

/// Largest script read back for comparison.
const MAX_SCRIPT_BYTES: u64 = 1 << 20;

fn write_if_changed(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.is_file()
        && meta.len() == bytes.len() as u64
        && let Ok(f) = std::fs::File::open(path)
    {
        let mut have = Vec::with_capacity(bytes.len());
        f.take(MAX_SCRIPT_BYTES).read_to_end(&mut have)?;
        if have == bytes {
            return Ok(());
        }
    }
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("script path has no directory"))?;
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp{}", std::process::id()));
    let tmp = dir.join(tmp_name);
    let _ = std::fs::remove_file(&tmp);
    let result = (|| {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

// ---------------------------------------------------------------- reports

/// The directory an OSC 7 report names, if it may be used as the working
/// directory of a new tab or split (spec 3.6 and 7.3): the host part is
/// empty, `localhost` or `hostname` (compared case-insensitively), the path
/// is absolute, and it is an existing directory. A Windows report
/// `/C:/Users/u` is turned into `C:/Users/u`. The path is only ever used
/// as a spawn directory: never executed, opened as a file or interpolated.
pub fn validated_cwd(
    wd: &crabitty_vt_core::term::WorkingDirectory,
    hostname: &str,
) -> Option<PathBuf> {
    validated_cwd_with(wd, hostname, cfg!(windows), &|p| p.is_dir())
}

/// [`validated_cwd`] with the platform and the directory test passed in.
pub fn validated_cwd_with(
    wd: &crabitty_vt_core::term::WorkingDirectory,
    hostname: &str,
    windows: bool,
    is_dir: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(host) = wd.host.as_deref()
        && !host.eq_ignore_ascii_case("localhost")
        && !(!hostname.is_empty() && host.eq_ignore_ascii_case(hostname))
    {
        return None;
    }
    let path = wd.path.as_str();
    if path.chars().any(char::is_control) || path.split(['/', '\\']).any(|c| c == "..") {
        return None;
    }
    let path = if windows {
        let b = path.as_bytes();
        // `/C:/...` (RFC 8089 appendix E.2).
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            PathBuf::from(&path[1..])
        } else {
            return None;
        }
    } else if path.starts_with('/') {
        PathBuf::from(path)
    } else {
        return None;
    };
    is_dir(&path).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn brand_names_are_identifier_safe() {
        for n in [crabitty_brand::DIR_NAME, crabitty_brand::ENV_PREFIX] {
            assert!(
                n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                "{n}"
            );
        }
        for (_, text) in script_files() {
            assert!(!text.contains("@NAME@") && !text.contains("@PREFIX@"));
        }
        assert!(!powershell_script().contains('"'), "no double quotes");
    }

    #[test]
    fn hash_is_stable_and_hex() {
        let h = content_hash();
        assert_eq!(h.len(), 16);
        assert!(h.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(h, content_hash());
    }

    #[test]
    fn injection_refusals_table() {
        use ShellKind::*;
        let cases: &[(ShellKind, &[&str], bool)] = &[
            (Bash, &[], true),
            (Bash, &["-i"], true),
            (Bash, &["-l"], true),
            (Bash, &["--login"], true),
            (Bash, &["-c", "echo"], false),
            (Bash, &["-ic", "echo"], false),
            (Bash, &["--rcfile", "x"], false),
            (Bash, &["--init-file", "x"], false),
            (Bash, &["--norc"], false),
            (Bash, &["--posix"], false),
            (Bash, &["-o", "posix"], false),
            (Bash, &["-o", "vi"], true),
            (Bash, &["script.sh"], false),
            (Bash, &["-s"], false),
            (Bash, &["--version"], false),
            (Zsh, &[], true),
            (Zsh, &["-l"], true),
            (Zsh, &["-f"], false),
            (Zsh, &["--no-rcs"], false),
            (Zsh, &["-o", "norcs"], false),
            (Zsh, &["-c", "x"], false),
            (Zsh, &["x.zsh"], false),
            (Fish, &[], true),
            (Fish, &["-l"], true),
            (Fish, &["--features", "no-mark-prompt"], true),
            (Fish, &["-C", "echo hi"], true),
            (Fish, &["--no-config"], false),
            (Fish, &["-N"], false),
            (Fish, &["-c", "x"], false),
            (Fish, &["--command=x"], false),
            (Fish, &["x.fish"], false),
            (Nu, &[], true),
            (Nu, &["--config", "c.nu"], true),
            (Nu, &["-c", "ls"], false),
            (Nu, &["-n"], false),
            (Nu, &["--no-config-file"], false),
            (Nu, &["-e", "ls"], false),
            (Nu, &["x.nu"], false),
            (Pwsh, &[], true),
            (Pwsh, &["-NoLogo"], true),
            (Pwsh, &["-NoProfile"], true),
            (Pwsh, &["-nop"], true),
            (Pwsh, &["-NoExit"], true),
            (Pwsh, &["-WorkingDirectory", "C:\\x"], true),
            (Pwsh, &["-wd", "C:\\x"], true),
            (Pwsh, &["-ExecutionPolicy", "Bypass"], true),
            (Pwsh, &["-Command", "x"], false),
            (Pwsh, &["-c", "x"], false),
            (Pwsh, &["-com", "x"], false),
            (Pwsh, &["/Command", "x"], false),
            (Pwsh, &["-File", "x.ps1"], false),
            (Pwsh, &["-f", "x.ps1"], false),
            (Pwsh, &["-EncodedCommand", "AA"], false),
            (Pwsh, &["-e", "AA"], false),
            (Pwsh, &["-ec", "AA"], false),
            (Pwsh, &["-NonInteractive"], false),
            (Pwsh, &["-noni"], false),
            (Pwsh, &["x.ps1"], false),
            (WindowsPowerShell, &["-NoLogo"], true),
            (WindowsPowerShell, &["-Command", "x"], false),
            (WindowsPowerShell, &["dir"], false),
            (Cmd, &[], true),
            (Wsl, &[], false),
            (Other, &[], false),
        ];
        for (kind, args, want) in cases {
            assert_eq!(wants_injection(*kind, &s(args)), *want, "{kind:?} {args:?}");
        }
    }

    fn ctx_env<'a>(env: &'a dyn Fn(&str) -> Option<OsString>, windows: bool) -> Context<'a> {
        Context {
            env,
            login: false,
            windows,
            base_dir: None,
        }
    }

    fn get<'a>(inj: &'a Injection, k: &str) -> Option<&'a OsString> {
        inj.set_env.iter().find(|(n, _)| n == k).map(|(_, v)| v)
    }

    #[test]
    fn plans_per_shell() {
        let dir = Path::new("/run/user/1/x/shell-integration/h");
        let none = |_: &str| None;
        let p = private_var;

        // bash
        let inj = plan(ShellKind::Bash, &[], &ctx_env(&none, false), Some(dir));
        assert_eq!(inj.prepend_args[0], "--rcfile");
        assert_eq!(
            PathBuf::from(&inj.prepend_args[1]),
            dir.join("bash")
                .join(format!("{}.bash", crabitty_brand::DIR_NAME))
        );
        assert_eq!(inj.login, None);
        assert!(inj.set_env.is_empty());
        let inj = plan(
            ShellKind::Bash,
            &s(&["-il", "--login", "-o", "vi"]),
            &ctx_env(&none, false),
            Some(dir),
        );
        assert_eq!(inj.login, Some(false));
        assert_eq!(get(&inj, &p("BASH_LOGIN")), Some(&"1".into()));
        assert_eq!(
            inj.apply_args(&[]),
            [
                "--rcfile",
                &*inj.prepend_args[1].to_string_lossy(),
                "-i",
                "-o",
                "vi"
            ]
        );
        let mut c = ctx_env(&none, false);
        c.login = true;
        let inj = plan(ShellKind::Bash, &[], &c, Some(dir));
        assert_eq!(inj.login, Some(false));
        assert_eq!(inj.replace_args, None);
        assert_eq!(get(&inj, &p("BASH_LOGIN")), Some(&"1".into()));

        // zsh: the user's ZDOTDIR is saved only when set.
        let inj = plan(ShellKind::Zsh, &[], &ctx_env(&none, false), Some(dir));
        assert_eq!(
            get(&inj, "ZDOTDIR"),
            Some(&dir.join("zsh").into_os_string())
        );
        assert_eq!(get(&inj, &p("ZSH_ZDOTDIR")), None);
        let user = |k: &str| (k == "ZDOTDIR").then(|| OsString::from("/home/u/.config/zsh"));
        let inj = plan(ShellKind::Zsh, &[], &ctx_env(&user, false), Some(dir));
        assert_eq!(
            get(&inj, &p("ZSH_ZDOTDIR")),
            Some(&"/home/u/.config/zsh".into())
        );
        assert!(
            plan(
                ShellKind::Zsh,
                &s(&["-f"]),
                &ctx_env(&none, false),
                Some(dir)
            )
            .is_none()
        );

        // fish
        let inj = plan(ShellKind::Fish, &[], &ctx_env(&none, false), Some(dir));
        assert_eq!(
            get(&inj, "XDG_DATA_DIRS").unwrap().to_string_lossy(),
            format!("{}:/usr/local/share/:/usr/share/", dir.display())
        );
        assert_eq!(get(&inj, &p("XDG_DATA_DIRS")), None);
        let x = |k: &str| (k == "XDG_DATA_DIRS").then(|| OsString::from("/a:/b"));
        let inj = plan(ShellKind::Fish, &[], &ctx_env(&x, false), Some(dir));
        assert_eq!(
            get(&inj, "XDG_DATA_DIRS").unwrap().to_string_lossy(),
            format!("{}:/a:/b", dir.display())
        );
        assert_eq!(get(&inj, &p("XDG_DATA_DIRS")), Some(&"/a:/b".into()));

        // PowerShell, nushell, cmd
        let inj = plan(ShellKind::Pwsh, &[], &ctx_env(&none, true), None);
        assert_eq!(
            inj.append_args[..2],
            [OsString::from("-NoExit"), "-Command".into()]
        );
        assert!(inj.dir.is_none());
        let inj = plan(ShellKind::Nu, &[], &ctx_env(&none, false), None);
        assert_eq!(inj.append_args[0], "--execute");
        assert!(
            inj.append_args[1]
                .to_string_lossy()
                .contains("osc133 = true")
        );
        let inj = plan(ShellKind::Cmd, &[], &ctx_env(&none, true), None);
        assert_eq!(get(&inj, "PROMPT"), Some(&CMD_PROMPT.into()));
        let set = |k: &str| (k == "PROMPT").then(|| OsString::from("$P$G"));
        assert!(plan(ShellKind::Cmd, &[], &ctx_env(&set, true), None).is_none());
        assert!(plan(ShellKind::Wsl, &[], &ctx_env(&none, true), None).is_none());

        // Git Bash: forward slashes.
        let win = Path::new(r"C:\Users\u\AppData\Local\x\shell-integration\h");
        let inj = plan(ShellKind::Bash, &[], &ctx_env(&none, true), Some(win));
        assert!(!inj.prepend_args[1].to_string_lossy().contains('\\'));
    }

    #[test]
    fn powershell_is_given_a_secret_of_its_own_and_cmd_none() {
        // Broken, this shows PowerShell started without the secret it signs
        // its marks with (its marks could not be told from a program's), a
        // secret of the wrong shape, or one handed to cmd, which cannot
        // keep it out of its children's environment.
        let none = |_: &str| None;
        let ctx = ctx_env(&none, true);
        let name = jobs_token_variable();
        let secret = |inj: &Injection| {
            inj.set_env
                .iter()
                .find(|(k, _)| *k == *name)
                .map(|(_, v)| v.to_string_lossy().into_owned())
        };
        for kind in [ShellKind::Pwsh, ShellKind::WindowsPowerShell] {
            let a = prepare_with(kind, &[], &ctx).unwrap();
            let b = prepare_with(kind, &[], &ctx).unwrap();
            let (a, b) = (secret(&a).expect("a secret"), secret(&b).expect("a secret"));
            assert!(crate::jobs::is_token(&a), "{a}");
            assert_ne!(a, b, "one per pane");
            let off = prepare_with(kind, &s(&["-Command", "x"]), &ctx).unwrap();
            assert!(off.is_none(), "nothing for a command");
        }
        let c = prepare_with(ShellKind::Cmd, &[], &ctx).unwrap();
        assert_eq!(secret(&c), None);
    }

    #[test]
    fn the_spawn_finds_the_secret_in_the_command_environment() {
        // Broken, this shows a pane whose shell signs its marks with a
        // secret the terminal does not know (every mark would read as a
        // program's), or a malformed value taken as a secret.
        let name = OsString::from(jobs_token_variable());
        let t = "0123456789abcdef0123456789abcdef";
        let u = "fedcba9876543210fedcba9876543210";
        let env = |v: &[(&OsString, Option<&str>)]| -> Vec<(OsString, Option<OsString>)> {
            v.iter()
                .map(|(k, x)| ((*k).clone(), x.map(OsString::from)))
                .collect()
        };
        let other = OsString::from("PATH");
        assert_eq!(
            mark_key(&env(&[(&other, Some(t)), (&name, Some(t))])),
            Some(t.as_bytes().to_vec())
        );
        assert_eq!(
            mark_key(&env(&[(&name, Some(u)), (&name, Some(t))])),
            Some(t.as_bytes().to_vec()),
            "the last change wins"
        );
        assert_eq!(mark_key(&env(&[(&name, Some(t)), (&name, None)])), None);
        assert_eq!(mark_key(&env(&[(&name, Some("x\x07"))])), None);
        let upper = t.to_uppercase();
        assert_eq!(mark_key(&env(&[(&name, Some(upper.as_str()))])), None);
        assert_eq!(mark_key(&env(&[(&other, Some(t))])), None);
    }

    #[test]
    fn cmd_prompt_is_the_spec_value() {
        assert_eq!(CMD_PROMPT, r"$e]133;D$e\$e]133;A$e\$P$G$e]133;B$e\");
    }

    #[test]
    fn base_dirs() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let n = crabitty_brand::DIR_NAME;
        assert_eq!(
            base_dir_from(true, &env(&[("LOCALAPPDATA", r"C:\Users\u\AppData\Local")])),
            Some(
                PathBuf::from(r"C:\Users\u\AppData\Local")
                    .join(n)
                    .join("shell-integration")
            )
        );
        assert_eq!(base_dir_from(true, &env(&[])), None);
        // The Unix branch only runs on Unix (`default_base_dir` passes
        // `cfg!(windows)`); on Windows `/run/user/1` has no drive and is not
        // an absolute path, so these rows are Unix-only.
        if cfg!(windows) {
            return;
        }
        assert_eq!(
            base_dir_from(
                false,
                &env(&[("XDG_RUNTIME_DIR", "/run/user/1"), ("HOME", "/h")])
            ),
            Some(PathBuf::from(format!("/run/user/1/{n}/shell-integration")))
        );
        assert_eq!(
            base_dir_from(false, &env(&[("XDG_RUNTIME_DIR", "rel"), ("HOME", "/h")])),
            Some(PathBuf::from(format!("/h/.cache/{n}/shell-integration")))
        );
        assert_eq!(
            base_dir_from(false, &env(&[("XDG_CACHE_HOME", "/c")])),
            Some(PathBuf::from(format!("/c/{n}/shell-integration")))
        );
        assert_eq!(base_dir_from(false, &env(&[])), None);
    }

    #[test]
    fn osc7_directories_are_checked() {
        use crabitty_vt_core::term::WorkingDirectory;
        let wd = |host: Option<&str>, path: &str| WorkingDirectory {
            host: host.map(str::to_owned),
            path: path.to_owned(),
        };
        let yes = |_: &Path| true;
        let no = |_: &Path| false;
        let v = |w: &WorkingDirectory, win: bool, d: &dyn Fn(&Path) -> bool| {
            validated_cwd_with(w, "box", win, d)
        };
        assert_eq!(v(&wd(None, "/home/u"), false, &yes), Some("/home/u".into()));
        assert_eq!(
            v(&wd(Some("localhost"), "/x"), false, &yes),
            Some("/x".into())
        );
        assert_eq!(v(&wd(Some("BOX"), "/x"), false, &yes), Some("/x".into()));
        assert_eq!(v(&wd(Some("other"), "/x"), false, &yes), None);
        assert_eq!(v(&wd(None, "/x"), false, &no), None);
        assert_eq!(v(&wd(None, "relative"), false, &yes), None);
        assert_eq!(v(&wd(None, "/a/../etc"), false, &yes), None);
        assert_eq!(v(&wd(None, "/a\u{7}"), false, &yes), None);
        assert_eq!(
            v(&wd(None, "/C:/Users/u"), true, &yes),
            Some("C:/Users/u".into())
        );
        assert_eq!(v(&wd(None, "/home/u"), true, &yes), None);
        assert_eq!(
            validated_cwd_with(&wd(Some("box"), "/x"), "", false, &yes),
            None,
            "an unknown own host name accepts only empty and localhost"
        );
    }

    #[cfg(unix)]
    #[test]
    fn materialise_writes_private_files_and_rejects_open_directories() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("core-integ-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let base = root.join("shell-integration");
        let dir = materialise(&base).unwrap();
        assert_eq!(dir, base.join(content_hash()));
        for (rel, text) in script_files() {
            let p = dir.join(&rel);
            assert_eq!(std::fs::read_to_string(&p).unwrap(), text, "{rel}");
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{rel} mode {mode:o}");
        }
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // A tampered file is rewritten.
        let bash = dir.join(&script_files()[0].0);
        std::fs::write(&bash, b"echo pwned").unwrap();
        materialise(&base).unwrap();
        assert_eq!(std::fs::read_to_string(&bash).unwrap(), script_files()[0].1);
        // A planted symlink is replaced, not followed.
        let target = root.join("target");
        std::fs::write(&target, b"keep").unwrap();
        std::fs::remove_file(&bash).unwrap();
        std::os::unix::fs::symlink(&target, &bash).unwrap();
        materialise(&base).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert!(std::fs::symlink_metadata(&bash).unwrap().is_file());
        // A directory others can enter is refused.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            materialise(&base),
            Err(IntegrationError::Directory(_))
        ));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        // A parent others can write is refused.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(materialise(&base).is_err());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        // A symlink in place of the hash directory is refused.
        std::fs::remove_dir_all(&dir).unwrap();
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        assert!(materialise(&base).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
