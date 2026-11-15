//! Command-line options shared by both shells.
//!
//! ```text
//! <binary> [--config PATH] [-o KEY=VALUE]... [--working-directory DIR]
//!          [--startup-trace[=PATH]] [--exit-after first-frame|first-content]
//!          [-e PROGRAM [ARGS...]]
//! <binary> --version | --help
//! ```
//!
//! `--exit-after` exists for the startup harness and the window smoke tests
//! (renderer spec section 13.5); it is documented, not hidden.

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
        "usage: {} [--config PATH] [-o KEY=VALUE]... [--working-directory DIR]\n\
         \x20      [--startup-trace[=PATH]] [--exit-after first-frame|first-content]\n\
         \x20      [-e PROGRAM [ARGS...]]\n\
         \x20      --version | --help\n",
        hermitty_brand::BINARY_NAME
    )
}

/// Parses arguments (without the program name).
pub fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, ArgsError> {
    let mut opts = LaunchOptions::default();
    let mut args = args.into_iter();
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
    fn errors_and_flags() {
        assert_eq!(parse(&["--version"]), Ok(Invocation::Version));
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["-e"]).is_err());
        assert!(parse(&["--exit-after", "never"]).is_err());
        assert!(parse(&["--config"]).is_err());
    }
}
