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
//!   choice; set `TERM` (config, else `xterm-256color`),
//!   `COLORTERM=truecolor`, `TERM_PROGRAM=<BINARY_NAME>`,
//!   `TERM_PROGRAM_VERSION=<version>`; then `[shell] env`. Nothing secret
//!   is added.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use hermitty_pty::Command;

use crate::LaunchOptions;

/// `TERM` until our terminfo entry ships and is detected (Phase 3; spec 5.5
/// fallback).
pub const DEFAULT_TERM: &str = "xterm-256color";

/// Variables removed from the inherited environment (spec 8.4).
pub const SCRUBBED: &[&str] = &["LINES", "COLUMNS", "TERMCAP", "VTE_VERSION"];

/// Builds the command for a new pane. `injected` lists the variables the
/// shell added to its own environment.
pub fn child_command(
    shell: &hermitty_config::model::Shell,
    launch: &LaunchOptions,
    injected: &[OsString],
) -> Command {
    build(shell, launch, injected, cfg!(windows), &|k| {
        std::env::var_os(k)
    })
}

/// [`child_command`] with the platform and the parent environment passed
/// in, so both platforms are testable everywhere.
pub(crate) fn build(
    shell: &hermitty_config::model::Shell,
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
    for k in injected {
        changes.push((k.clone(), None));
    }
    let term = shell
        .term
        .as_deref()
        .filter(|t| is_sane_term(t))
        .unwrap_or(DEFAULT_TERM);
    changes.push(("TERM".into(), Some(term.into())));
    changes.push(("COLORTERM".into(), Some("truecolor".into())));
    changes.push((
        "TERM_PROGRAM".into(),
        Some(hermitty_brand::BINARY_NAME.into()),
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

/// A `TERM` value: printable ASCII without spaces or `=`, at most 64 bytes.
fn is_sane_term(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 64
        && t.bytes().all(|b| b.is_ascii_graphic() && b != b'=')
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
    use hermitty_config::model::Shell;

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
        c.env
            .iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v)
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
        assert_eq!(get(&c, "TERM"), Some(&Some("xterm-256color".into())));
        assert_eq!(get(&c, "COLORTERM"), Some(&Some("truecolor".into())));
        assert_eq!(
            get(&c, "TERM_PROGRAM"),
            Some(&Some(hermitty_brand::BINARY_NAME.into()))
        );
        assert_eq!(
            get(&c, "TERM_PROGRAM_VERSION"),
            Some(&Some(env!("CARGO_PKG_VERSION").into()))
        );
        for k in ["LINES", "COLUMNS", "TERMCAP", "VTE_VERSION"] {
            assert_eq!(get(&c, k), Some(&None), "{k} not removed");
        }
        assert_eq!(get(&c, &crate::trace::t0_env_var()), Some(&None));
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
    fn hostile_term_is_ignored() {
        for bad in ["", "a b", "x=y", "\u{1b}[31m", &"x".repeat(65)] {
            let shell = Shell {
                term: Some(bad.to_owned()),
                ..Shell::default()
            };
            let c = build(&shell, &LaunchOptions::default(), &[], false, &env_of(&[]));
            assert_eq!(get(&c, "TERM"), Some(&Some(DEFAULT_TERM.into())), "{bad:?}");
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
}
