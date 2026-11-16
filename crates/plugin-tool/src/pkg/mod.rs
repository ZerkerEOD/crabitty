//! Package-management subcommands (work package WP-PKG; spec 9.6): `install`,
//! `remove`, `enable`, `disable`, `grants`, `list`, `info`, `dev`, `sync`,
//! `sign`, `pack`. One file per subcommand; this module holds what they
//! share (directories, configuration, argument parsing, prompts). All of
//! them work offline; none makes a network request.

use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use hermitty_plugin_package::installer::FsInstaller;
use hermitty_plugin_package::store::Layout;

mod dev;
mod enable;
mod grants;
mod info;
mod install;
mod list;
mod pack;
mod remove;
mod sign;
mod sync;

/// Runs a package subcommand; `None` when `cmd` is not one.
pub fn dispatch(cmd: &str, args: &[String]) -> Option<ExitCode> {
    let r = match cmd {
        "install" => install::run(args),
        "remove" => remove::run(args),
        "enable" => enable::run(args, true),
        "disable" => enable::run(args, false),
        "grants" => grants::run(args),
        "list" => list::run(args),
        "info" => info::run(args),
        "dev" => dev::run(args),
        "sync" => sync::run(args),
        "sign" => sign::run(args),
        "pack" => pack::run(args),
        _ => return None,
    };
    Some(r.unwrap_or_else(|e| {
        eprintln!("{}: {e}", hermitty_brand::PLUGIN_TOOL_BINARY_NAME);
        ExitCode::from(1)
    }))
}

/// Result of a subcommand: an exit code, or an error message (exit 1).
pub type Outcome = Result<ExitCode, String>;

/// The directories and configuration a subcommand works with.
pub struct Ctx {
    /// The store's directories.
    pub layout: Layout,
    /// The user's config file (it need not exist).
    pub config_file: PathBuf,
    /// The resolved configuration, or why it does not load.
    pub config: Result<hermitty_config::Config, String>,
}

impl Ctx {
    /// From the environment, like the GUI finds its files.
    pub fn new() -> Result<Self, String> {
        let sources = hermitty_config::Sources::platform_default(None);
        let config_file = sources
            .user
            .clone()
            .ok_or("cannot find the user's config directory (set HOME or XDG_CONFIG_HOME)")?;
        let config_dir = config_file
            .parent()
            .map(Path::to_path_buf)
            .ok_or("the config file has no directory")?;
        let layout = Layout::from_env(
            &|n| std::env::var_os(n),
            cfg!(windows),
            config_dir,
            bundled_dir(),
        )
        .ok_or("cannot find the data, state and cache directories (set HOME)")?;
        let config = hermitty_config::load(&sources)
            .map(|l| l.config)
            .map_err(|r| {
                r.diagnostics.first().map_or_else(
                    || "the config file does not load".to_owned(),
                    |d| d.to_string(),
                )
            });
        Ok(Self {
            layout,
            config_file,
            config,
        })
    }

    /// `[plugins]` of the configuration (defaults when it does not load).
    pub fn plugins(&self) -> hermitty_config::model::Plugins {
        self.config
            .as_ref()
            .map(|c| c.plugins.clone())
            .unwrap_or_default()
    }

    /// The installer, with `plugins.allow_untrusted` applied. When the
    /// configuration does not load, untrusted plugins are refused (the
    /// safe reading of a setting that cannot be read).
    pub fn installer(&self) -> Result<FsInstaller, String> {
        let mut i = FsInstaller::open(self.layout.clone()).map_err(|e| e.to_string())?;
        let allow = match &self.config {
            Ok(c) => c.plugins.allow_untrusted,
            Err(e) => {
                eprintln!("warning: config: {e}; treating plugins.allow_untrusted as false");
                false
            }
        };
        i.set_allow_untrusted(allow);
        Ok(i)
    }
}

/// Bundled plugins: `<prefix>/lib/<dir>/plugins` for a tool in
/// `<prefix>/bin` or `<prefix>/lib/<dir>`; on Windows `plugins` next to the
/// executable (spec 12.3).
fn bundled_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    if cfg!(windows) {
        return Some(dir.join("plugins"));
    }
    let in_lib = dir
        .file_name()
        .is_some_and(|n| n == hermitty_brand::DIR_NAME)
        && dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "lib");
    if in_lib {
        return Some(dir.join("plugins"));
    }
    Some(
        dir.parent()?
            .join("lib")
            .join(hermitty_brand::DIR_NAME)
            .join("plugins"),
    )
}

/// Parsed arguments: positionals, boolean flags, and flags with values
/// (repeatable).
#[derive(Debug, Default)]
pub struct Args {
    /// Positional arguments.
    pub pos: Vec<String>,
    flags: Vec<String>,
    values: Vec<(String, String)>,
}

impl Args {
    /// Parses `args`; `valued` names the flags that take a value, `known`
    /// the boolean ones.
    pub fn parse(args: &[String], valued: &[&str], known: &[&str]) -> Result<Self, String> {
        let mut a = Self::default();
        let mut it = args.iter();
        while let Some(s) = it.next() {
            if s == "--" {
                a.pos.extend(it.by_ref().cloned());
                break;
            }
            if let Some(name) = s.strip_prefix("--") {
                let (name, inline) = match name.split_once('=') {
                    Some((n, v)) => (n, Some(v.to_owned())),
                    None => (name, None),
                };
                if valued.contains(&name) {
                    let v = match inline {
                        Some(v) => v,
                        None => it
                            .next()
                            .cloned()
                            .ok_or(format!("--{name} needs a value"))?,
                    };
                    a.values.push((name.to_owned(), v));
                } else if known.contains(&name) && inline.is_none() {
                    a.flags.push(name.to_owned());
                } else {
                    return Err(format!("unknown option --{name}"));
                }
            } else {
                a.pos.push(s.clone());
            }
        }
        Ok(a)
    }

    /// Whether a boolean flag is present.
    pub fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }

    /// The last value of a flag.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Every value of a repeatable flag.
    pub fn values(&self, name: &str) -> Vec<&str> {
        self.values
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

/// Asks a yes/no question on the terminal; `false` without one.
pub fn confirm(question: &str) -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("{question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim(), "y" | "Y" | "yes" | "Yes")
}

/// A plugin id argument.
pub fn plugin_id(s: Option<&String>, usage: &str) -> Result<hermitty_plugin_api::PluginId, String> {
    let s = s.ok_or_else(|| format!("usage: {usage}"))?;
    hermitty_plugin_api::PluginId::parse(s).map_err(|e| e.to_string())
}

/// A public key given as base64 or as a minisign `.pub` file.
pub fn public_key(arg: &str) -> Result<String, String> {
    let p = Path::new(arg);
    if p.is_file() {
        let text = std::fs::read_to_string(p).map_err(|e| format!("{arg}: {e}"))?;
        return text
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty() && !l.starts_with("untrusted comment:"))
            .map(str::to_owned)
            .ok_or_else(|| format!("{arg}: no key found"));
    }
    Ok(arg.to_owned())
}

/// Prints a JSON value.
pub fn print_json(v: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| "null".into())
    );
}

/// Plain text for a terminal: control and bidirectional-formatting
/// characters of manifest strings (attacker-controlled) are replaced.
pub fn plain(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                '?'
            } else {
                c
            }
        })
        .collect()
}

/// When a time stamp is (seconds since the epoch, UTC), for display.
pub fn when(secs: u64) -> String {
    if secs == 0 {
        return "-".into();
    }
    // Civil date from days since 1970-01-01 (proleptic Gregorian).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args() {
        let v = |s: &[&str]| s.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let a = Args::parse(
            &v(&[
                "f",
                "--key",
                "K",
                "--grant=a",
                "--grant",
                "b",
                "--yes",
                "--",
                "--x",
            ]),
            &["key", "grant"],
            &["yes"],
        )
        .unwrap();
        assert_eq!(a.pos, vec!["f", "--x"]);
        assert_eq!(a.value("key"), Some("K"));
        assert_eq!(a.values("grant"), vec!["a", "b"]);
        assert!(a.flag("yes"));
        assert!(Args::parse(&v(&["--nope"]), &[], &[]).is_err());
        assert!(Args::parse(&v(&["--key"]), &["key"], &[]).is_err());
    }

    #[test]
    fn dates() {
        assert_eq!(when(0), "-");
        assert_eq!(when(951_782_400), "2000-02-29 00:00 UTC");
        assert_eq!(when(1_700_000_000), "2023-11-14 22:13 UTC");
    }
}
