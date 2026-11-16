//! Command-line options shared by both shells.
//!
//! ```text
//! <binary> [--config PATH] [-o KEY=VALUE]... [--working-directory DIR]
//!          [--profile NAME] [--tab] [--new-instance]
//!          [--startup-trace[=PATH]] [--exit-after first-frame|first-content]
//!          [-e PROGRAM [ARGS...]]
//! <binary> +import-theme FILE [--name NAME] [--force]
//! <binary> +terminfo
//! <binary> --version | --help
//! ```
//!
//! `--exit-after` exists for the startup harness and the window smoke tests
//! (renderer spec section 13.5); it is documented, not hidden.
//!
//! Single-instance mode (daily-driver spec section 10): `--profile` and
//! `--tab` travel to the running instance; `--new-instance`, `--config`,
//! `-o`, `--startup-trace` and `--exit-after` bypass it
//! ([`LaunchOptions::bypasses_instance`]). `+` subcommands (spec 9.4,
//! 14.1) run in the launching process and never reach an instance.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

use crate::trace::TraceSink;

/// When to exit on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExitAfter {
    /// After the first frame is presented.
    FirstFrame,
    /// After the first frame containing program output is presented.
    FirstContent,
}

/// What the user asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    /// `--config PATH`: replaces the user config file.
    pub config: Option<PathBuf>,
    /// `-o KEY=VALUE`: command-line config layer.
    pub overrides: Vec<String>,
    /// `--working-directory DIR`.
    pub working_directory: Option<PathBuf>,
    /// `--startup-trace[=PATH]`.
    pub startup_trace: Option<TraceSink>,
    /// `--exit-after`.
    pub exit_after: Option<ExitAfter>,
    /// `-e PROGRAM ARGS...`: everything after `-e`.
    pub command: Vec<OsString>,
    /// `--profile NAME` (spec 8.4): user or `auto:` profile id.
    pub profile: Option<String>,
    /// `--tab`: open as a tab of the running instance's most recently
    /// focused window (a launch that starts its own process opens a
    /// window).
    pub tab: bool,
    /// `--new-instance`: never join or become the single instance.
    pub new_instance: bool,
}

impl LaunchOptions {
    /// This launch neither joins a running instance nor becomes one
    /// (spec 10.1): `--new-instance`, `--config`, `-o`, `--startup-trace`,
    /// `--exit-after`. `instance.mode = "multiple"` is checked by the
    /// caller from the configuration.
    pub fn bypasses_instance(&self) -> bool {
        self.new_instance
            || self.config.is_some()
            || !self.overrides.is_empty()
            || self.startup_trace.is_some()
            || self.exit_after.is_some()
    }
}

/// Longest `--profile` value, in bytes (the IPC cap).
pub const MAX_PROFILE_BYTES: usize = 256;

/// `+import-theme FILE [--name NAME] [--force]` (spec 9.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportTheme {
    /// The scheme file to import.
    pub file: PathBuf,
    /// Name for the theme file (default: from the scheme or file name).
    pub name: Option<String>,
    /// Overwrite an existing theme of that name.
    pub force: bool,
}

/// What `main` should do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invocation {
    /// Open a window.
    Run(LaunchOptions),
    /// Print the version and exit.
    Version,
    /// Print usage and exit.
    Help,
    /// `+import-theme`: convert a scheme file into a theme file, then exit.
    ImportTheme(ImportTheme),
    /// `+terminfo`: print the terminfo source, then exit.
    Terminfo,
    /// `+plugin ARGS...`: hand the arguments to the plugin helper
    /// executable (`docs/specs/plugins.md` 9.6), which the launcher never
    /// links.
    Plugin(Vec<OsString>),
}

/// A command line that does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgsError(pub String);

impl fmt::Display for ArgsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ArgsError {}

/// Usage text.
pub fn usage() -> String {
    format!(
        "usage: {0} [--config PATH] [-o KEY=VALUE]... [--working-directory DIR]\n\
         \x20      [--profile NAME] [--tab] [--new-instance]\n\
         \x20      [--startup-trace[=PATH]] [--exit-after first-frame|first-content]\n\
         \x20      [-e PROGRAM [ARGS...]]\n\
         \x20      {0} +import-theme FILE [--name NAME] [--force]\n\
         \x20      {0} +terminfo\n\
         \x20      {0} +plugin COMMAND [ARGS...]  ({0} +plugin help)\n\
         \x20      {0} --version | --help\n",
        hermitty_brand::BINARY_NAME
    )
}

/// Parses arguments (without the program name).
pub fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, ArgsError> {
    let mut opts = LaunchOptions::default();
    let mut args = args.into_iter().peekable();
    match args.peek().and_then(|a| a.to_str()) {
        Some("+import-theme") => {
            args.next();
            return parse_import_theme(args);
        }
        Some("+terminfo") => {
            args.next();
            if let Some(extra) = args.next() {
                return Err(ArgsError(format!(
                    "+terminfo: unexpected argument {extra:?}"
                )));
            }
            return Ok(Invocation::Terminfo);
        }
        Some("+plugin") => {
            args.next();
            return Ok(Invocation::Plugin(args.collect()));
        }
        Some(s) if s.starts_with('+') => {
            return Err(ArgsError(format!("unknown subcommand {s:?}")));
        }
        _ => {}
    }
    while let Some(arg) = args.next() {
        let Some(s) = arg.to_str() else {
            return Err(ArgsError(format!("unexpected argument {arg:?}")));
        };
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| ArgsError(format!("{name} needs a value")))
        };
        match s {
            "--version" | "-V" => return Ok(Invocation::Version),
            "--help" | "-h" => return Ok(Invocation::Help),
            "--config" => opts.config = Some(value("--config")?.into()),
            "-o" | "--option" => {
                let v = value(s)?;
                let v = v
                    .into_string()
                    .map_err(|v| ArgsError(format!("option is not UTF-8: {v:?}")))?;
                opts.overrides.push(v);
            }
            "--working-directory" => {
                opts.working_directory = Some(value("--working-directory")?.into());
            }
            "--profile" => {
                let v = value("--profile")?
                    .into_string()
                    .map_err(|v| ArgsError(format!("--profile is not UTF-8: {v:?}")))?;
                if v.is_empty() || v.len() > MAX_PROFILE_BYTES || v.chars().any(char::is_control) {
                    return Err(ArgsError(format!("--profile: invalid name {v:?}")));
                }
                opts.profile = Some(v);
            }
            "--tab" => opts.tab = true,
            "--new-instance" => opts.new_instance = true,
            "--startup-trace" => opts.startup_trace = Some(TraceSink::Stderr),
            "--exit-after" => {
                let v = value("--exit-after")?;
                opts.exit_after = Some(match v.to_str() {
                    Some("first-frame") => ExitAfter::FirstFrame,
                    Some("first-content") => ExitAfter::FirstContent,
                    _ => return Err(ArgsError(format!("--exit-after: unknown value {v:?}"))),
                });
            }
            "-e" | "--command" => {
                opts.command = args.by_ref().collect();
                if opts.command.is_empty() {
                    return Err(ArgsError(format!("{s} needs a program")));
                }
            }
            _ => match s.strip_prefix("--startup-trace=") {
                Some(path) => opts.startup_trace = Some(TraceSink::File(path.into())),
                None => return Err(ArgsError(format!("unknown argument {s:?}"))),
            },
        }
    }
    Ok(Invocation::Run(opts))
}

fn parse_import_theme(args: impl Iterator<Item = OsString>) -> Result<Invocation, ArgsError> {
    let mut file = None;
    let mut name = None;
    let mut force = false;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--force") => force = true,
            Some("--name") => {
                let v = args
                    .next()
                    .ok_or_else(|| ArgsError("--name needs a value".into()))?
                    .into_string()
                    .map_err(|v| ArgsError(format!("--name is not UTF-8: {v:?}")))?;
                name = Some(v);
            }
            Some(s) if s.starts_with("--") => {
                return Err(ArgsError(format!("+import-theme: unknown option {s:?}")));
            }
            _ if file.is_none() => file = Some(PathBuf::from(arg)),
            _ => {
                return Err(ArgsError(format!(
                    "+import-theme: unexpected argument {arg:?}"
                )));
            }
        }
    }
    let file = file.ok_or_else(|| ArgsError("+import-theme needs a FILE".into()))?;
    Ok(Invocation::ImportTheme(ImportTheme { file, name, force }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Invocation, ArgsError> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn full_command_line() {
        let Ok(Invocation::Run(o)) = parse(&[
            "--config",
            "/c.toml",
            "-o",
            "font.size=12",
            "--startup-trace=/t.jsonl",
            "--exit-after",
            "first-content",
            "-e",
            "vim",
            "-u",
            "NONE",
        ]) else {
            panic!("did not parse");
        };
        assert_eq!(o.config, Some(PathBuf::from("/c.toml")));
        assert_eq!(o.overrides, ["font.size=12"]);
        assert_eq!(o.startup_trace, Some(TraceSink::File("/t.jsonl".into())));
        assert_eq!(o.exit_after, Some(ExitAfter::FirstContent));
        assert_eq!(o.command, ["vim", "-u", "NONE"]);
    }

    #[test]
    fn instance_options() {
        let Ok(Invocation::Run(o)) = parse(&["--profile", "fish", "--tab", "-e", "htop"]) else {
            panic!("did not parse");
        };
        assert_eq!(o.profile.as_deref(), Some("fish"));
        assert!(o.tab);
        assert!(!o.new_instance);
        assert!(!o.bypasses_instance());
        assert_eq!(o.command, ["htop"]);
        // `-e` takes the rest, flags included.
        let Ok(Invocation::Run(o)) = parse(&["-e", "sh", "--tab"]) else {
            panic!("did not parse");
        };
        assert!(!o.tab);
        assert_eq!(o.command, ["sh", "--tab"]);
        assert!(parse(&["--profile"]).is_err());
        assert!(parse(&["--profile", ""]).is_err());
        assert!(parse(&["--profile", "a\nb"]).is_err());
        assert!(parse(&["--profile", &"p".repeat(MAX_PROFILE_BYTES + 1)]).is_err());
    }

    #[test]
    fn bypasses() {
        for args in [
            &["--new-instance"][..],
            &["--config", "/c.toml"],
            &["-o", "font.size=12"],
            &["--startup-trace"],
            &["--startup-trace=/t"],
            &["--exit-after", "first-frame"],
        ] {
            let Ok(Invocation::Run(o)) = parse(args) else {
                panic!("{args:?}");
            };
            assert!(o.bypasses_instance(), "{args:?}");
        }
        for args in [
            &[][..],
            &["--working-directory", "/tmp"],
            &["--tab"],
            &["--profile", "x"],
            &["-e", "true"],
        ] {
            let Ok(Invocation::Run(o)) = parse(args) else {
                panic!("{args:?}");
            };
            assert!(!o.bypasses_instance(), "{args:?}");
        }
    }

    #[test]
    fn plus_plugin_passes_everything_on() {
        assert_eq!(
            parse(&["+plugin", "install", "--key", "x", "-e"]),
            Ok(Invocation::Plugin(
                ["install", "--key", "x", "-e"].map(OsString::from).to_vec()
            ))
        );
        assert_eq!(parse(&["+plugin"]), Ok(Invocation::Plugin(Vec::new())));
    }

    #[test]
    fn plus_subcommands() {
        assert_eq!(
            parse(&[
                "+import-theme",
                "Dracula.itermcolors",
                "--name",
                "dracula",
                "--force"
            ]),
            Ok(Invocation::ImportTheme(ImportTheme {
                file: "Dracula.itermcolors".into(),
                name: Some("dracula".into()),
                force: true,
            }))
        );
        assert_eq!(
            parse(&["+import-theme", "a.conf"]),
            Ok(Invocation::ImportTheme(ImportTheme {
                file: "a.conf".into(),
                name: None,
                force: false,
            }))
        );
        assert!(parse(&["+import-theme"]).is_err());
        assert!(parse(&["+import-theme", "a", "b"]).is_err());
        assert!(parse(&["+import-theme", "a", "--bogus"]).is_err());
        assert!(parse(&["+import-theme", "a", "--name"]).is_err());
        assert_eq!(parse(&["+terminfo"]), Ok(Invocation::Terminfo));
        assert!(parse(&["+terminfo", "x"]).is_err());
        assert!(parse(&["+bogus"]).is_err());
        // Only as the first argument.
        assert!(parse(&["--tab", "+terminfo"]).is_err());
        let Ok(Invocation::Run(o)) = parse(&["-e", "+terminfo"]) else {
            panic!("-e +terminfo is a program name");
        };
        assert_eq!(o.command, ["+terminfo"]);
    }

    #[test]
    fn usage_mentions_every_option() {
        let u = usage();
        for o in [
            "--profile",
            "--tab",
            "--new-instance",
            "+import-theme",
            "+terminfo",
            "--exit-after",
        ] {
            assert!(u.contains(o), "{o}");
        }
    }

    #[test]
    fn errors_and_flags() {
        assert_eq!(parse(&["--version"]), Ok(Invocation::Version));
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["-e"]).is_err());
        assert!(parse(&["--exit-after", "never"]).is_err());
        assert!(parse(&["--config"]).is_err());
    }
}
