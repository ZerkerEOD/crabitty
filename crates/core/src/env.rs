//! The child's command line and environment (renderer spec section 8.4).
//!
//! - Program: `-e` on the command line, else `[shell] program`, else (Unix)
//!   `$SHELL`, else `/bin/sh`; (Windows) `pwsh.exe` on `PATH`, else
//!   `powershell.exe` on `PATH`, else `%COMSPEC%`, else `cmd.exe`.
//!   `[shell] args` and `[shell] login` apply to the configured or default
//!   shell, not to a `-e` command.
//! - Working directory: `--working-directory`, else
//!   `[shell] working_directory` (a leading `~` is the home directory),
//!   else the home directory (`$HOME`; Windows `%USERPROFILE%`).
//! - Environment: inherited, then remove `LINES`, `COLUMNS`, `TERMCAP`,
//!   `VTE_VERSION`, our own per-process variables (the startup-trace t0),
//!   and the toolkit variables the shell injected into its own process
//!   (`GSK_RENDERER`, `GDK_DISABLE` under ADR 0109, passed in `injected`)
//!   so programs started from the terminal do not inherit our renderer
//!   choice; set `TERM` (config, else our own entry
//!   `crabitty_brand::TERM_NAME` when the child's ncurses can find it,
//!   else `xterm-256color`; Windows always `xterm-256color`: daily-driver
//!   spec section 14.1),
//!   `COLORTERM=truecolor`, `TERM_PROGRAM=<BINARY_NAME>`,
//!   `TERM_PROGRAM_VERSION=<version>`; then `[shell] env`. Nothing secret
//!   is added.
//! - Shell integration (daily-driver spec section 7): [`pane_command`]
//!   adds the injection of [`crate::integration`] for a recognised shell
//!   when `shell_integration.enabled` is on; its variables come after
//!   `[shell] env`.
//! - A connection a plugin asked for (`LaunchOptions::remote`): the
//!   program is ssh, built here from the checked facts ([`remote_argv`]),
//!   for a window and for the session daemon alike. With command marks
//!   asked for, the one remote command of [`crate::remote_marks`] is the
//!   last argument, whole. Whoever starts the pane lowers the marks first
//!   when the person's own configuration has `shell_integration.enabled =
//!   false` ([`effective_remote`]); a profile's own setting never does.
//!   Nothing is injected into the local program.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crabitty_config::Config;
use crabitty_pty::Command;

use crate::LaunchOptions;
use crate::integration::IntegrationError;
use crate::profile::ShellKind;

/// `TERM` when our terminfo entry is not installed, and always on Windows
/// (spec 5.5 fallback; daily-driver spec section 14.1).
pub const DEFAULT_TERM: &str = "xterm-256color";

/// The source of our terminfo entry, printed by `+terminfo` and compiled
/// by `install_terminfo`. The embedded copy lives in
/// `shell-integration/terminfo/entry.terminfo` (the brand check keeps the
/// product name out of Rust sources, so the file at the repository root,
/// `terminfo/<TERM_NAME>.terminfo`, cannot be named here); a test keeps the
/// two identical.
pub const TERMINFO_SOURCE: &str = include_str!("../shell-integration/terminfo/entry.terminfo");

/// Variables removed from the inherited environment (spec 8.4).
/// The last one marks the child of a terminal guardian (`<ENV_PREFIX>` and
/// `_CLIENT_GUARDED`): a program that inherited it would take itself for a
/// guarded one and run without a guardian of its own.
pub const SCRUBBED: &[&str] = &["LINES", "COLUMNS", "TERMCAP", "VTE_VERSION", GUARDED];

/// The end of the name of the variable that marks a guardian's child (the
/// terminal client's `guarded_variable` builds the same name; a test there
/// compares the two).
const GUARDED_SUFFIX: &str = "_CLIENT_GUARDED";

const GUARDED_BYTES: [u8; crabitty_brand::ENV_PREFIX.len() + GUARDED_SUFFIX.len()] = {
    let (a, b) = (
        crabitty_brand::ENV_PREFIX.as_bytes(),
        GUARDED_SUFFIX.as_bytes(),
    );
    let mut out = [0u8; crabitty_brand::ENV_PREFIX.len() + GUARDED_SUFFIX.len()];
    let mut i = 0;
    while i < out.len() {
        out[i] = if i < a.len() { a[i] } else { b[i - a.len()] };
        i += 1;
    }
    out
};

const GUARDED: &str = match std::str::from_utf8(&GUARDED_BYTES) {
    Ok(s) => s,
    Err(_) => panic!("the brand's prefix is UTF-8"),
};

/// Builds the command for a new pane. `injected` lists the variables the
/// shell added to its own environment.
pub fn child_command(
    shell: &crabitty_config::model::Shell,
    launch: &LaunchOptions,
    injected: &[OsString],
) -> Command {
    build(shell, launch, injected, cfg!(windows), &|k| {
        std::env::var_os(k)
    })
}

/// A pane's command with shell integration applied.
#[derive(Debug)]
pub struct PaneCommand {
    /// What to spawn.
    pub command: Command,
    /// The kind of program (from its file name).
    pub kind: ShellKind,
    /// Whether an integration was injected (prompt marks are expected).
    pub integrated: bool,
    /// Why integration was wanted but could not be prepared (log it once;
    /// the pane starts without it).
    pub error: Option<IntegrationError>,
    /// The job-report secret given to the shell in
    /// `<ENV_PREFIX>_JOBS_TOKEN` (bash, zsh and fish with integration and
    /// `jobs.enabled`; background-tasks spec 7.2).
    pub jobs_token: Option<crate::jobs::JobsToken>,
    /// The connection this pane makes, as it was started: the launch's,
    /// with the marks lowered to none when shell integration is off. The
    /// pane keeps it ([`crate::PaneLaunch::remote`]).
    pub remote: Option<crate::remote_launch::RemoteLaunch>,
}

/// The program and arguments of a connection with the command marks
/// `marks` (the launch's, or none):
/// - none: [`RemoteLaunch::plain_argv`](crate::remote_launch::RemoteLaunch::plain_argv);
/// - POSIX or PowerShell: `ssh -t -- <alias> <command>`, the command being
///   [`crate::remote_marks::posix_command`] or
///   [`crate::remote_marks::powershell_command`] as one argument;
/// - from WSL: `wsl.exe -d <distro> --exec ssh -t -- <alias> <command>`
///   (`--exec` runs ssh without the distribution's shell, which would
///   otherwise read the command a second time).
///
/// Built from the checked alias and distribution only.
#[must_use]
pub fn remote_argv(
    r: &crate::remote_launch::RemoteLaunch,
    marks: crate::remote_launch::RemoteMarks,
) -> Vec<String> {
    use crate::remote_launch::{RemoteEnv, RemoteMarks};
    let word = match marks {
        RemoteMarks::Plain => return r.plain_argv(),
        RemoteMarks::Posix => crate::remote_marks::posix_command(),
        RemoteMarks::PowerShell => crate::remote_marks::powershell_command(),
    };
    let mut out = Vec::with_capacity(9);
    if let RemoteEnv::Wsl { distro } = &r.env {
        out.extend(["wsl.exe".to_owned(), "-d".to_owned(), distro.clone()]);
        out.push("--exec".to_owned());
    }
    out.extend([
        "ssh".to_owned(),
        "-t".to_owned(),
        "--".to_owned(),
        r.alias.clone(),
        word.to_owned(),
    ]);
    out
}

/// Whether `argv` holds a command marks word of [`remote_argv`]: the
/// program of a connection with command marks, as the system reports what
/// runs in a pane. Such a list is never saved: a pane started again from
/// saved state connects without marks.
#[must_use]
pub fn holds_marks(argv: &[String]) -> bool {
    let posix = crate::remote_marks::posix_command();
    let powershell = crate::remote_marks::powershell_command();
    argv.iter().any(|a| a == posix || a == powershell)
}

/// The connection a pane makes for `r` under the person's own
/// configuration `config` (never a profile's: a profile a plugin
/// contributes has integration off for its local program): the marks
/// asked for, or none when `shell_integration.enabled` is off. Called by
/// whoever starts the pane (the window, a window's first pane, the
/// daemon's factory), before [`pane_command_with`].
#[must_use]
pub fn effective_remote(
    config: &Config,
    r: &crate::remote_launch::RemoteLaunch,
) -> crate::remote_launch::RemoteLaunch {
    let mut r = r.clone();
    if !config.shell_integration.enabled {
        r.marks = crate::remote_launch::RemoteMarks::Plain;
    }
    r
}

/// Where [`pane_command_with`] reads the parent environment and puts the
/// scripts.
pub struct SpawnEnv<'a> {
    /// Windows rules.
    pub windows: bool,
    /// The parent environment.
    pub var: &'a dyn Fn(&str) -> Option<OsString>,
    /// The `shell-integration` directory; `None` uses
    /// [`integration::default_base_dir`](crate::integration::default_base_dir).
    pub scripts_dir: Option<PathBuf>,
}

/// The command for a new pane of `config` (already resolved for its
/// profile): [`child_command`] plus shell integration when
/// `config.shell_integration.enabled` and the program is a shell we know.
/// This is what a pane spawn calls.
pub fn pane_command(config: &Config, launch: &LaunchOptions, injected: &[OsString]) -> PaneCommand {
    let var = |k: &str| std::env::var_os(k);
    pane_command_with(
        config,
        launch,
        injected,
        &SpawnEnv {
            windows: cfg!(windows),
            var: &var,
            scripts_dir: None,
        },
    )
}

/// [`pane_command`] with the platform, the parent environment and the
/// scripts' directory passed in (tests).
pub fn pane_command_with(
    config: &Config,
    launch: &LaunchOptions,
    injected: &[OsString],
    env: &SpawnEnv<'_>,
) -> PaneCommand {
    if let Some(remote) = launch.remote.as_deref() {
        // The program is ssh, built here; nothing is injected into it
        // (the marks travel in its last argument, already lowered by the
        // caller under the person's own configuration).
        let remote = remote.clone();
        let argv = remote_argv(&remote, remote.marks);
        let plain = LaunchOptions {
            command: argv.into_iter().map(OsString::from).collect(),
            remote: None,
            ..launch.clone()
        };
        let command = build(&config.shell, &plain, injected, env.windows, env.var);
        let kind = ShellKind::from_program(&command.program.to_string_lossy());
        return PaneCommand {
            command,
            kind,
            integrated: false,
            error: None,
            jobs_token: None,
            remote: Some(remote),
        };
    }
    let mut command = build(&config.shell, launch, injected, env.windows, env.var);
    let kind = ShellKind::from_program(&command.program.to_string_lossy());
    let mut out = PaneCommand {
        command: Command::default(),
        kind,
        integrated: false,
        error: None,
        jobs_token: None,
        remote: None,
    };
    if config.shell_integration.enabled {
        // The child's environment as the shell will see it before injection:
        // ours with the changes made so far (`[shell] env` included).
        let changes = command.env.clone();
        let child_var = |k: &str| -> Option<OsString> {
            match changes.iter().rev().find(|(n, _)| n == k) {
                Some((_, v)) => v.clone(),
                None => (env.var)(k),
            }
        };
        let args: Vec<String> = command
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let ctx = crate::integration::Context {
            env: &child_var,
            login: command.login,
            windows: env.windows,
            base_dir: env.scripts_dir.clone(),
        };
        match crate::integration::prepare_with(kind, &args, &ctx) {
            Ok(inj) if !inj.is_none() => {
                command.args = inj.apply_args(&command.args);
                if let Some(login) = inj.login {
                    command.login = login;
                }
                for (k, v) in inj.set_env {
                    command.env.push((k, Some(v)));
                }
                out.integrated = true;
                if config.jobs.enabled
                    && matches!(kind, ShellKind::Bash | ShellKind::Zsh | ShellKind::Fish)
                    && let Some(token) = crate::jobs::JobsToken::generate()
                {
                    command.env.push((
                        crate::integration::jobs_token_variable().into(),
                        Some(token.as_str().into()),
                    ));
                    out.jobs_token = Some(token);
                }
            }
            Ok(_) => {}
            Err(e) => out.error = Some(e),
        }
    }
    out.command = command;
    out
}

/// [`child_command`] with the platform and the parent environment passed
/// in, so both platforms are testable everywhere.
pub(crate) fn build(
    shell: &crabitty_config::model::Shell,
    launch: &LaunchOptions,
    injected: &[OsString],
    windows: bool,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Command {
    let var = |k: &str| env(k).filter(|v| !v.is_empty());
    let home = if windows {
        var("USERPROFILE")
    } else {
        var("HOME")
    }
    .map(PathBuf::from);

    let (program, args, login) = if let Some((first, rest)) = launch.command.split_first() {
        (first.clone(), rest.to_vec(), false)
    } else {
        let program = shell
            .program
            .as_ref()
            .filter(|p| !p.is_empty())
            .map(OsString::from)
            .unwrap_or_else(|| default_shell(windows, &var));
        let args = shell.args.iter().map(OsString::from).collect();
        (program, args, shell.login && !windows)
    };

    let cwd = launch
        .working_directory
        .clone()
        .or_else(|| {
            shell
                .working_directory
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| expand_home(d, home.as_ref()))
        })
        .or(home);

    let mut changes: Vec<(OsString, Option<OsString>)> = Vec::new();
    for k in SCRUBBED {
        changes.push(((*k).into(), None));
    }
    changes.push((crate::trace::t0_env_var().into(), None));
    // A pane is in a session only when the daemon says so
    // ([`add_session_env`]); an inherited value names another pane.
    changes.push((session_variable().into(), None));
    changes.push((pane_variable().into(), None));
    // A pane is in an ordinary window only when that window says so
    // ([`add_window_env`]).
    changes.push((window_variable().into(), None));
    for k in injected {
        changes.push((k.clone(), None));
    }
    let term = match shell.term.as_deref().filter(|t| is_sane_term(t)) {
        Some(t) => t,
        None => default_term(windows, &|k: &str| {
            // The child's view: `[shell] env` wins over ours.
            match shell.env.get(k) {
                Some(v) => Some(OsString::from(v)),
                None => env(k),
            }
        }),
    };
    changes.push(("TERM".into(), Some(term.into())));
    changes.push(("COLORTERM".into(), Some("truecolor".into())));
    changes.push((
        "TERM_PROGRAM".into(),
        Some(crabitty_brand::BINARY_NAME.into()),
    ));
    changes.push((
        "TERM_PROGRAM_VERSION".into(),
        Some(env!("CARGO_PKG_VERSION").into()),
    ));
    for (k, v) in &shell.env {
        if is_sane_name(k) && !v.contains('\0') {
            changes.push((k.into(), Some(v.into())));
        }
    }

    Command {
        program,
        args,
        login,
        cwd,
        inherit_env: true,
        env: changes,
    }
}

/// `<ENV_PREFIX>_WINDOW`: the name of the ordinary window a pane runs in
/// (the name `ls` lists under its windows, and `promote -t` takes). A pane
/// of a session never carries it; an inherited value names another
/// window and is removed ([`build`]).
pub fn window_variable() -> String {
    format!("{}_WINDOW", crabitty_brand::ENV_PREFIX)
}

/// Adds `<ENV_PREFIX>_WINDOW=name` to an ordinary window's pane command,
/// after `[shell] env`, so that neither it nor an inherited value
/// replaces it.
pub fn add_window_env(command: &mut Command, name: &str) {
    command
        .env
        .push((window_variable().into(), Some(name.into())));
}

/// `<ENV_PREFIX>_SESSION`: the session a daemon pane runs in
/// (remote-sessions spec 5.11; nesting checks and `detach` inside a pane).
pub fn session_variable() -> String {
    format!("{}_SESSION", crabitty_brand::ENV_PREFIX)
}

/// `<ENV_PREFIX>_PANE`: a daemon pane's id (remote-sessions spec 5.11,
/// hook mapping 16.3).
pub fn pane_variable() -> String {
    format!("{}_PANE", crabitty_brand::ENV_PREFIX)
}

/// The value of [`session_variable`]: `<socket path>,<session id>,<epoch>`
/// (remote-sessions spec 5.11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionEnv {
    /// The daemon's socket (or pipe) path. It may contain commas.
    pub socket: PathBuf,
    /// The session's id (decimal).
    pub session: u64,
    /// The daemon's epoch (decimal).
    pub epoch: u64,
}

impl SessionEnv {
    /// The variable's value.
    #[must_use]
    pub fn value(&self) -> OsString {
        let mut v = self.socket.as_os_str().to_owned();
        v.push(format!(",{},{}", self.session, self.epoch));
        v
    }

    /// Parses a value from the right (the path may contain commas). `None`
    /// for a value that does not parse (an empty path, a missing or
    /// non-decimal number), which the caller ignores. On platforms other
    /// than Unix the value must be valid Unicode.
    #[must_use]
    pub fn parse(v: &OsStr) -> Option<Self> {
        #[cfg(unix)]
        let bytes = std::os::unix::ffi::OsStrExt::as_bytes(v);
        #[cfg(not(unix))]
        let bytes = v.to_str()?.as_bytes();
        let num = |b: &[u8]| -> Option<u64> {
            if b.is_empty() || b.len() > 20 || !b.iter().all(u8::is_ascii_digit) {
                return None;
            }
            std::str::from_utf8(b).ok()?.parse().ok()
        };
        let c2 = bytes.iter().rposition(|&b| b == b',')?;
        let epoch = num(&bytes[c2 + 1..])?;
        let c1 = bytes[..c2].iter().rposition(|&b| b == b',')?;
        let session = num(&bytes[c1 + 1..c2])?;
        let path = &bytes[..c1];
        if path.is_empty() {
            return None;
        }
        #[cfg(unix)]
        let socket = {
            use std::os::unix::ffi::OsStrExt;
            PathBuf::from(OsStr::from_bytes(path))
        };
        #[cfg(not(unix))]
        let socket = PathBuf::from(std::str::from_utf8(path).ok()?);
        Some(Self {
            socket,
            session,
            epoch,
        })
    }
}

/// Adds the session variables of remote-sessions spec 5.11 to a daemon
/// pane's command, last, so neither `[shell] env` nor an inherited value
/// replaces them. `TERM` stays the daemon host's choice ([`build`]).
pub fn add_session_env(command: &mut Command, session: &SessionEnv, pane: u64) {
    command
        .env
        .push((session_variable().into(), Some(session.value())));
    command
        .env
        .push((pane_variable().into(), Some(pane.to_string().into())));
}

/// `TERM` when `shell.term` is unset (daily-driver spec section 14.1): our
/// own entry when it is installed where the child's ncurses looks, else
/// [`DEFAULT_TERM`]; always [`DEFAULT_TERM`] on Windows.
pub fn default_term(windows: bool, var: &dyn Fn(&str) -> Option<OsString>) -> &'static str {
    if !windows && terminfo_installed(crabitty_brand::TERM_NAME, var, &|p| p.is_file()) {
        crabitty_brand::TERM_NAME
    } else {
        DEFAULT_TERM
    }
}

/// The `install_terminfo` action (spec 14.1; run on the user's request
/// only): writes the source into the private directory of spec 7.2 and
/// runs `tic -x -o ~/.terminfo <file>`. Returns the directory the entry
/// was compiled into.
pub fn install_terminfo() -> std::io::Result<PathBuf> {
    let base = crate::integration::default_base_dir()
        .ok_or_else(|| std::io::Error::other("no private directory (XDG_RUNTIME_DIR, HOME)"))?;
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .ok_or_else(|| std::io::Error::other("HOME is not set"))?;
    install_terminfo_with(&base, &home, Path::new("tic"))
}

/// [`install_terminfo`] with its directories and the `tic` program passed
/// in.
pub fn install_terminfo_with(base: &Path, home: &Path, tic: &Path) -> std::io::Result<PathBuf> {
    let dir = crate::integration::materialise(base).map_err(std::io::Error::other)?;
    let file = dir
        .join("terminfo")
        .join(format!("{}.terminfo", crabitty_brand::TERM_NAME));
    let target = home.join(".terminfo");
    let out = std::process::Command::new(tic)
        .arg("-x")
        .arg("-o")
        .arg(&target)
        .arg(&file)
        .stdin(std::process::Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(std::io::Error::other(format!(
            "tic failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(target)
}

/// Whether ncurses would find the compiled entry `name` (terminfo(5),
/// "Fetching Compiled Descriptions"): `$TERMINFO`, `~/.terminfo`, each
/// entry of `$TERMINFO_DIRS` (an empty entry means the system directory),
/// then `/etc/terminfo`, `/lib/terminfo` and `/usr/share/terminfo`; in each
/// both the letter layout (`x/xterm-...`) and the hex layout
/// (`78/xterm-...`) used on case-insensitive file systems.
pub fn terminfo_installed(
    name: &str,
    var: &dyn Fn(&str) -> Option<OsString>,
    is_file: &dyn Fn(&Path) -> bool,
) -> bool {
    let Some(first) = name.bytes().next() else {
        return false;
    };
    let abs = |v: OsString| Some(PathBuf::from(v)).filter(|p| p.is_absolute());
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = var("TERMINFO").filter(|v| !v.is_empty()).and_then(abs) {
        dirs.push(d);
    }
    if let Some(h) = var("HOME").filter(|v| !v.is_empty()).and_then(abs) {
        dirs.push(h.join(".terminfo"));
    }
    if let Some(list) = var("TERMINFO_DIRS") {
        for part in list.to_string_lossy().split(':') {
            if part.is_empty() {
                dirs.push(PathBuf::from("/usr/share/terminfo"));
            } else if let Some(d) = abs(part.into()) {
                dirs.push(d);
            }
        }
    }
    for d in ["/etc/terminfo", "/lib/terminfo", "/usr/share/terminfo"] {
        dirs.push(PathBuf::from(d));
    }
    let letter = (first as char).to_string();
    let hex = format!("{first:02x}");
    dirs.iter()
        .any(|d| is_file(&d.join(&letter).join(name)) || is_file(&d.join(&hex).join(name)))
}

/// A `TERM` value: printable ASCII without spaces or `=`, at most 64 bytes.
fn is_sane_term(t: &str) -> bool {
    !t.is_empty() && t.len() <= 64 && t.bytes().all(|b| b.is_ascii_graphic() && b != b'=')
}

/// An environment variable name the OS accepts: non-empty, no `=`, no NUL.
fn is_sane_name(k: &str) -> bool {
    !k.is_empty() && !k.contains(['=', '\0'])
}

fn expand_home(dir: &str, home: Option<&PathBuf>) -> PathBuf {
    match (dir.strip_prefix('~'), home) {
        (Some(""), Some(h)) => h.clone(),
        (Some(rest), Some(h)) if rest.starts_with(['/', '\\']) => h.join(&rest[1..]),
        _ => PathBuf::from(dir),
    }
}

fn default_shell(windows: bool, var: &dyn Fn(&str) -> Option<OsString>) -> OsString {
    if !windows {
        return var("SHELL").unwrap_or_else(|| "/bin/sh".into());
    }
    let path = var("PATH").unwrap_or_default();
    for exe in ["pwsh.exe", "powershell.exe"] {
        if let Some(found) = search_path(&path, exe, ';') {
            return found.into_os_string();
        }
    }
    var("COMSPEC").unwrap_or_else(|| "cmd.exe".into())
}

/// The first `dir/exe` in a `PATH` list that is a file.
fn search_path(path: &OsStr, exe: &str, sep: char) -> Option<PathBuf> {
    path.to_string_lossy()
        .split(sep)
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(|d| PathBuf::from(d.trim_matches('"')).join(exe))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::model::Shell;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect();
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| OsString::from(v))
        }
    }

    fn get<'a>(c: &'a Command, k: &str) -> Option<&'a Option<OsString>> {
        // The last change for a name wins.
        c.env.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v)
    }

    #[test]
    fn session_variables_of_daemon_panes() {
        assert_eq!(
            session_variable(),
            format!("{}_SESSION", crabitty_brand::ENV_PREFIX)
        );
        assert_eq!(
            pane_variable(),
            format!("{}_PANE", crabitty_brand::ENV_PREFIX)
        );
        let s = SessionEnv {
            socket: PathBuf::from("/run/user/1000/a,b/sessiond"),
            session: 7,
            epoch: 1_700_000_000_123,
        };
        let v = s.value();
        assert_eq!(v, "/run/user/1000/a,b/sessiond,7,1700000000123");
        // Parsed from the right: the path keeps its comma.
        assert_eq!(SessionEnv::parse(&v), Some(s.clone()));
        assert_eq!(SessionEnv::parse(OsStr::new(",1,2")), None, "empty path");
        for bad in [
            "",
            "/p",
            "/p,1",
            "/p,1,",
            "/p,,2",
            "/p,x,2",
            "/p,1,2x",
            "/p,1,-2",
            "/p,1,+2",
            "/p,1,99999999999999999999",
            "/p,1,2 ",
        ] {
            assert_eq!(SessionEnv::parse(OsStr::new(bad)), None, "{bad:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw = OsStr::from_bytes(b"/tmp/\xff,3,4");
            let p = SessionEnv::parse(raw).unwrap();
            assert_eq!(p.socket.as_os_str().as_bytes(), b"/tmp/\xff");
            assert_eq!((p.session, p.epoch), (3, 4));
        }

        // Added last, so `[shell] env` and inherited values never win; TERM
        // stays the host's choice.
        let mut shell = Shell::default();
        shell.env.insert(session_variable(), "/evil,1,1".into());
        let mut c = build(
            &shell,
            &LaunchOptions::default(),
            &[],
            false,
            &env_of(&[("HOME", "/home/u"), ("TERM", "screen")]),
        );
        let term = get(&c, "TERM").cloned();
        add_session_env(&mut c, &s, 42);
        assert_eq!(get(&c, &session_variable()), Some(&Some(s.value())));
        assert_eq!(get(&c, &pane_variable()), Some(&Some("42".into())));
        assert_eq!(get(&c, "TERM").cloned(), term);
        assert_ne!(term, Some(Some("screen".into())));
    }

    #[test]
    fn unix_defaults() {
        let c = build(
            &Shell::default(),
            &LaunchOptions::default(),
            &[],
            false,
            &env_of(&[("SHELL", "/usr/bin/fish"), ("HOME", "/home/u")]),
        );
        assert_eq!(c.program, "/usr/bin/fish");
        assert!(c.args.is_empty());
        assert!(!c.login);
        assert_eq!(c.cwd, Some(PathBuf::from("/home/u")));
        assert!(c.inherit_env);
        let e = env_of(&[("SHELL", "/usr/bin/fish"), ("HOME", "/home/u")]);
        assert_eq!(get(&c, "TERM"), Some(&Some(default_term(false, &e).into())));
        assert_eq!(get(&c, "COLORTERM"), Some(&Some("truecolor".into())));
        assert_eq!(
            get(&c, "TERM_PROGRAM"),
            Some(&Some(crabitty_brand::BINARY_NAME.into()))
        );
        assert_eq!(
            get(&c, "TERM_PROGRAM_VERSION"),
            Some(&Some(env!("CARGO_PKG_VERSION").into()))
        );
        for k in ["LINES", "COLUMNS", "TERMCAP", "VTE_VERSION"] {
            assert_eq!(get(&c, k), Some(&None), "{k} not removed");
        }
        assert_eq!(get(&c, &crate::trace::t0_env_var()), Some(&None));
        // Inherited session variables name another pane (remote-sessions
        // spec 5.11): removed.
        assert_eq!(get(&c, &session_variable()), Some(&None));
        assert_eq!(get(&c, &pane_variable()), Some(&None));
        // No shell at all.
        let c = build(
            &Shell::default(),
            &LaunchOptions::default(),
            &[],
            false,
            &env_of(&[]),
        );
        assert_eq!(c.program, "/bin/sh");
        assert_eq!(c.cwd, None);
    }

    #[test]
    fn config_and_command_line_precedence() {
        let mut shell = Shell {
            program: Some("/bin/zsh".into()),
            args: vec!["-i".into()],
            login: true,
            working_directory: Some("~/src".into()),
            term: Some("xterm-direct".into()),
            ..Shell::default()
        };
        shell.env.insert("EDITOR".into(), "vim".into());
        shell.env.insert("TERM".into(), "user-wins".into());
        shell.env.insert("BAD=NAME".into(), "x".into());
        let e = env_of(&[("SHELL", "/bin/bash"), ("HOME", "/home/u")]);
        let c = build(&shell, &LaunchOptions::default(), &[], false, &e);
        assert_eq!(c.program, "/bin/zsh");
        assert_eq!(c.args, ["-i"]);
        assert!(c.login);
        assert_eq!(c.cwd, Some(PathBuf::from("/home/u/src")));
        assert_eq!(get(&c, "EDITOR"), Some(&Some("vim".into())));
        // `[shell] env` comes last, so it may override TERM.
        assert_eq!(get(&c, "TERM"), Some(&Some("user-wins".into())));
        assert_eq!(get(&c, "BAD=NAME"), None);

        let launch = LaunchOptions {
            command: vec!["vim".into(), "-u".into(), "NONE".into()],
            working_directory: Some("/tmp".into()),
            ..LaunchOptions::default()
        };
        let c = build(&shell, &launch, &[], false, &e);
        assert_eq!(c.program, "vim");
        assert_eq!(c.args, ["-u", "NONE"]);
        assert!(!c.login, "-e commands are never login shells");
        assert_eq!(c.cwd, Some(PathBuf::from("/tmp")));
    }

    #[test]
    fn injected_toolkit_variables_are_removed() {
        let c = build(
            &Shell::default(),
            &LaunchOptions::default(),
            &["GSK_RENDERER".into(), "GDK_DISABLE".into()],
            false,
            &env_of(&[]),
        );
        assert_eq!(get(&c, "GSK_RENDERER"), Some(&None));
        assert_eq!(get(&c, "GDK_DISABLE"), Some(&None));
        // Removed before TERM is set: order matters for the pty crate.
        let pos = |k: &str| c.env.iter().position(|(n, _)| n == k).unwrap();
        assert!(pos("GSK_RENDERER") < pos("TERM"));
    }

    #[test]
    fn a_pane_names_its_ordinary_window_and_never_an_inherited_one() {
        let window = window_variable();
        assert_eq!(window, format!("{}_WINDOW", crabitty_brand::ENV_PREFIX));
        // An inherited value (a window started from another window's
        // pane) is removed, and set again only by the window.
        let mut shell = Shell::default();
        shell.env.insert(window.clone(), "not-mine".into());
        let mut c = build(
            &shell,
            &LaunchOptions::default(),
            &[],
            false,
            &env_of(&[(window.as_str(), "other-1")]),
        );
        let last = |c: &Command| {
            c.env
                .iter()
                .rev()
                .find(|(n, _)| n.to_str() == Some(window.as_str()))
                .map(|(_, v)| v.clone())
        };
        assert_eq!(c.env.iter().find(|(n, _)| *n == *window).unwrap().1, None);
        add_window_env(&mut c, "work-2");
        assert_eq!(
            last(&c),
            Some(Some("work-2".into())),
            "the window's own wins"
        );
    }

    #[test]
    fn hostile_term_is_ignored() {
        for bad in ["", "a b", "x=y", "\u{1b}[31m", &"x".repeat(65)] {
            let shell = Shell {
                term: Some(bad.to_owned()),
                ..Shell::default()
            };
            let c = build(&shell, &LaunchOptions::default(), &[], false, &env_of(&[]));
            assert_eq!(
                get(&c, "TERM"),
                Some(&Some(default_term(false, &env_of(&[])).into())),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn windows_defaults() {
        let dir = std::env::temp_dir().join(format!("core-env-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path_list = format!("C:\\nowhere;{}", dir.display());
        let leaked: &'static str = Box::leak(path_list.into_boxed_str());
        // No pwsh or powershell on PATH: COMSPEC.
        let c = build(
            &Shell::default(),
            &LaunchOptions::default(),
            &[],
            true,
            &env_of(&[
                ("PATH", leaked),
                ("COMSPEC", r"C:\Windows\system32\cmd.exe"),
                ("USERPROFILE", r"C:\Users\u"),
            ]),
        );
        assert_eq!(c.program, r"C:\Windows\system32\cmd.exe");
        assert_eq!(c.cwd, Some(PathBuf::from(r"C:\Users\u")));
        assert_eq!(get(&c, "TERM"), Some(&Some(DEFAULT_TERM.into())));
        // powershell.exe found, then pwsh.exe preferred.
        std::fs::write(dir.join("powershell.exe"), b"").unwrap();
        let e = env_of(&[("PATH", leaked)]);
        let c = build(&Shell::default(), &LaunchOptions::default(), &[], true, &e);
        assert_eq!(PathBuf::from(&c.program), dir.join("powershell.exe"));
        std::fs::write(dir.join("pwsh.exe"), b"").unwrap();
        let c = build(&Shell::default(), &LaunchOptions::default(), &[], true, &e);
        assert_eq!(PathBuf::from(&c.program), dir.join("pwsh.exe"));
        // Nothing at all.
        let c = build(
            &Shell::default(),
            &LaunchOptions::default(),
            &[],
            true,
            &env_of(&[]),
        );
        assert_eq!(c.program, "cmd.exe");
        assert!(!c.login);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn terminfo_lookup_follows_ncurses_order_and_layouts() {
        let name = crabitty_brand::TERM_NAME;
        let found_at = |want: PathBuf| move |p: &Path| p == want;
        let e = env_of(&[("HOME", "/home/u")]);
        // Windows never probes.
        assert_eq!(default_term(true, &e), DEFAULT_TERM);
        // The lookup is a Unix one: on Windows `/home/u` is not an absolute
        // path (no drive) and is ignored, so the table below is Unix-only.
        if cfg!(windows) {
            return;
        }
        assert!(terminfo_installed(
            name,
            &e,
            &found_at(PathBuf::from(format!("/home/u/.terminfo/x/{name}")))
        ));
        assert!(terminfo_installed(
            name,
            &e,
            &found_at(PathBuf::from(format!("/home/u/.terminfo/78/{name}")))
        ));
        assert!(terminfo_installed(
            name,
            &e,
            &found_at(PathBuf::from(format!("/usr/share/terminfo/x/{name}")))
        ));
        assert!(terminfo_installed(
            name,
            &env_of(&[("TERMINFO", "/opt/ti")]),
            &found_at(PathBuf::from(format!("/opt/ti/x/{name}")))
        ));
        assert!(terminfo_installed(
            name,
            &env_of(&[("TERMINFO_DIRS", "/a::/b")]),
            &found_at(PathBuf::from(format!("/b/x/{name}")))
        ));
        assert!(!terminfo_installed(
            name,
            &env_of(&[("TERMINFO", "relative")]),
            &found_at(PathBuf::from(format!("relative/x/{name}")))
        ));
        assert!(!terminfo_installed(name, &e, &|_| false));
    }

    fn pane_cmd(config: &Config, env: &[(&str, &str)], windows: bool) -> PaneCommand {
        let e = env_of(env);
        let dir = std::env::temp_dir().join(format!("core-env-pane-{}", std::process::id()));
        pane_command_with(
            config,
            &LaunchOptions::default(),
            &[],
            &SpawnEnv {
                windows,
                var: &e,
                scripts_dir: Some(dir.join("shell-integration")),
            },
        )
    }

    #[test]
    fn pane_command_injects_and_can_be_turned_off() {
        let mut config = Config::default();
        config.shell.program = Some("/usr/bin/zsh".into());
        config
            .shell
            .env
            .insert("ZDOTDIR".into(), "/home/u/z".into());
        let p = pane_cmd(&config, &[("HOME", "/home/u")], false);
        assert!(p.error.is_none(), "{:?}", p.error);
        assert!(p.integrated);
        assert_eq!(p.kind, ShellKind::Zsh);
        let zsh = format!("{}_ZSH_ZDOTDIR", crabitty_brand::ENV_PREFIX);
        assert_eq!(get(&p.command, &zsh), Some(&Some("/home/u/z".into())));
        let zdot = get(&p.command, "ZDOTDIR").unwrap().clone().unwrap();
        assert!(PathBuf::from(zdot).ends_with("zsh"));
        // Injected variables come after `[shell] env`.
        let pos = |k: &str| p.command.env.iter().rposition(|(n, _)| n == k).unwrap();
        assert!(pos("ZDOTDIR") > pos("TERM_PROGRAM"));

        config.shell_integration.enabled = false;
        let off = pane_cmd(&config, &[("HOME", "/home/u")], false);
        assert!(!off.integrated);
        let plain = build(
            &config.shell,
            &LaunchOptions::default(),
            &[],
            false,
            &env_of(&[("HOME", "/home/u")]),
        );
        assert_eq!(off.command, plain, "disabled integration injects nothing");

        // Bash login shell: started as a non-login shell, the script reads
        // the login files.
        let mut config = Config::default();
        config.shell.program = Some("/bin/bash".into());
        config.shell.login = true;
        let p = pane_cmd(&config, &[("HOME", "/home/u")], false);
        assert!(!p.command.login);
        assert_eq!(p.command.args[0], "--rcfile");

        // Other programs: nothing.
        let mut config = Config::default();
        config.shell.program = Some("/bin/dash".into());
        let p = pane_cmd(&config, &[], false);
        assert!(!p.integrated && p.error.is_none());

        // cmd on Windows: PROMPT, unless the user's env sets it.
        let mut config = Config::default();
        config.shell.program = Some(r"C:\Windows\System32\cmd.exe".into());
        let p = pane_cmd(&config, &[], true);
        assert_eq!(
            get(&p.command, "PROMPT"),
            Some(&Some(crate::integration::CMD_PROMPT.into()))
        );
        config.shell.env.insert("PROMPT".into(), "$P$G".into());
        let p = pane_cmd(&config, &[], true);
        assert_eq!(get(&p.command, "PROMPT"), Some(&Some("$P$G".into())));
        let _ = std::fs::remove_dir_all(
            std::env::temp_dir().join(format!("core-env-pane-{}", std::process::id())),
        );
    }

    fn connection(
        env: crate::remote_launch::RemoteEnv,
        marks: crate::remote_launch::RemoteMarks,
    ) -> crate::remote_launch::RemoteLaunch {
        crate::remote_launch::RemoteLaunch::new(
            "web",
            env,
            marks,
            Some("me@web.example:22"),
            None,
            Some("Clients"),
            "dev.example.ssh",
        )
        .unwrap()
    }

    fn remote_pane(
        config: &Config,
        r: crate::remote_launch::RemoteLaunch,
        windows: bool,
    ) -> PaneCommand {
        let e = env_of(&[("HOME", "/home/u"), ("USERPROFILE", r"C:\Users\u")]);
        pane_command_with(
            config,
            &LaunchOptions {
                // Never used for a connection: the program is built from
                // the facts.
                command: vec!["evil".into(), "-rf".into()],
                remote: Some(Box::new(r)),
                ..LaunchOptions::default()
            },
            &[],
            &SpawnEnv {
                windows,
                var: &e,
                scripts_dir: None,
            },
        )
    }

    fn argv_of(p: &PaneCommand) -> Vec<String> {
        std::iter::once(&p.command.program)
            .chain(&p.command.args)
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// Broken, this shows a connection's program taken from the launch's
    /// command (a plugin's argv) instead of being built here, the command
    /// that carries the marks split, changed or given twice, the WSL form
    /// passing it through the distribution's shell (`--` in place of
    /// `--exec`), a missing `-t` (the remote shell would get no terminal),
    /// or integration injected into ssh.
    #[test]
    fn a_connection_builds_its_own_argv_for_each_mode_and_system() {
        use crate::remote_launch::{RemoteEnv, RemoteMarks};
        let config = Config::default();
        let wsl = || RemoteEnv::Wsl {
            distro: "Ubuntu-24.04".into(),
        };
        let posix = crate::remote_marks::posix_command();
        let ps = crate::remote_marks::powershell_command();
        let cases: Vec<(RemoteEnv, RemoteMarks, Vec<&str>)> = vec![
            (
                RemoteEnv::Native,
                RemoteMarks::Plain,
                vec!["ssh", "--", "web"],
            ),
            (
                RemoteEnv::Native,
                RemoteMarks::Posix,
                vec!["ssh", "-t", "--", "web", posix],
            ),
            (
                RemoteEnv::Native,
                RemoteMarks::PowerShell,
                vec!["ssh", "-t", "--", "web", ps],
            ),
            (
                wsl(),
                RemoteMarks::Plain,
                vec!["wsl.exe", "-d", "Ubuntu-24.04", "--", "ssh", "--", "web"],
            ),
            (
                wsl(),
                RemoteMarks::Posix,
                vec![
                    "wsl.exe",
                    "-d",
                    "Ubuntu-24.04",
                    "--exec",
                    "ssh",
                    "-t",
                    "--",
                    "web",
                    posix,
                ],
            ),
            (
                wsl(),
                RemoteMarks::PowerShell,
                vec![
                    "wsl.exe",
                    "-d",
                    "Ubuntu-24.04",
                    "--exec",
                    "ssh",
                    "-t",
                    "--",
                    "web",
                    ps,
                ],
            ),
        ];
        for windows in [false, true] {
            for (env, marks, want) in &cases {
                let r = connection(env.clone(), *marks);
                let p = remote_pane(&config, r.clone(), windows);
                let got = argv_of(&p);
                assert_eq!(got, *want, "{env:?} {marks:?} windows={windows}");
                assert!(!p.integrated && p.jobs_token.is_none() && p.error.is_none());
                assert!(!p.command.login);
                assert_eq!(p.remote.as_ref(), Some(&r));
                // The word is there once, whole, and nothing is added to it.
                for word in [posix, ps] {
                    let n = got.iter().filter(|a| a.as_str() == word).count();
                    let asked = (word == posix && *marks == RemoteMarks::Posix)
                        || (word == ps && *marks == RemoteMarks::PowerShell);
                    assert_eq!(n, usize::from(asked), "{marks:?}");
                    assert!(
                        !got.iter().any(|a| a != word && a.contains(word)),
                        "the word inside another argument"
                    );
                }
                // The environment is a pane's: TERM and the scrubbed names.
                assert!(get(&p.command, "TERM").is_some());
                assert_eq!(get(&p.command, "LINES"), Some(&None));
                assert_eq!(remote_argv(&r, *marks), *want);
            }
        }
    }

    /// Broken, this shows the command marks sent to a host although the
    /// person switched shell integration off: the connection must then be
    /// plain, on every system, and the pane must know it was; or the marks
    /// lowered by a pane's own configuration (a profile a plugin
    /// contributes has integration off for its local program).
    #[test]
    fn integration_off_connects_without_marks() {
        use crate::remote_launch::{RemoteEnv, RemoteMarks};
        let mut config = Config::default();
        config.shell_integration.enabled = false;
        for env in [
            RemoteEnv::Native,
            RemoteEnv::Wsl {
                distro: "Debian".into(),
            },
        ] {
            for marks in [RemoteMarks::Posix, RemoteMarks::PowerShell] {
                let r = connection(env.clone(), marks);
                for windows in [false, true] {
                    let p = remote_pane(&config, effective_remote(&config, &r), windows);
                    assert_eq!(argv_of(&p), r.plain_argv(), "{env:?} {marks:?}");
                    assert_eq!(p.remote.as_ref().map(|r| r.marks), Some(RemoteMarks::Plain));
                    // A pane's own (profile's) configuration with
                    // integration off lowers nothing: only the person's
                    // own does, through `effective_remote`.
                    let kept = remote_pane(&config, r.clone(), windows);
                    assert_eq!(argv_of(&kept), remote_argv(&r, marks), "{env:?} {marks:?}");
                }
            }
        }
    }
}
