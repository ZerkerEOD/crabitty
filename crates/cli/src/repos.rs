//! `repos [FOLDER] [--page activity]`: the screen of the bundled
//! Repositories plugin in the terminal this runs in. Plugin actions do not
//! reach the in-terminal client or a plain ssh login; this word does.
//!
//! The launcher finds the plugin's program where the plugin host finds it,
//! asks the config whether the plugin is switched on, and becomes that
//! program (Windows: runs it and waits). It links nothing of the plugin and
//! reads no repository.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crabitty_config::{Config, Sources};
use crabitty_core::launch::exit_code;

/// The word.
pub const REPOS_WORD: &str = "repos";
/// The plugin's id.
pub const REPOSITORIES_ID: &str = "io.zerkersec.repositories";
/// Its program, without the system's suffix.
pub const REPOSITORIES_PROGRAM: &str = "repositories";
/// The first argument of its program that selects the screen.
const SCREEN_WORD: &str = "screen";
/// The pages `--page` takes.
const PAGES: [&str; 2] = ["repositories", "activity"];
/// What a person reads when the plugin is off.
const OFF: &str = "The Repositories plugin is switched off.";

/// The words after `repos`, or `None` when `args` is another command.
pub fn repos_words(args: &[OsString]) -> Option<&[OsString]> {
    (args.first()? == REPOS_WORD).then(|| &args[1..])
}

/// What a command line asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Repos {
    /// `--help`.
    Help,
    /// The screen, with the arguments of the plugin's program.
    Screen(Vec<OsString>),
}

/// Reads the words after `repos`.
///
/// # Errors
/// What is wrong with them.
pub fn parse_repos(words: &[OsString]) -> Result<Repos, String> {
    if crabitty_core::launch::asks_for_help(words) {
        return Ok(Repos::Help);
    }
    let mut folder: Option<&OsString> = None;
    let mut page: Option<&OsString> = None;
    let mut plain = false;
    let mut rest = words.iter();
    while let Some(w) = rest.next() {
        let text = w.to_string_lossy();
        if !plain && text == "--" {
            plain = true;
        } else if !plain && text == "--page" {
            let known = |p: &&OsString| PAGES.iter().any(|k| *p == k);
            page = Some(
                rest.next()
                    .filter(known)
                    .ok_or_else(|| format!("the pages are {} and {}", PAGES[0], PAGES[1]))?,
            );
        } else if !plain && text.starts_with('-') {
            return Err(format!("{REPOS_WORD}: unknown option {text:?}"));
        } else if w.is_empty() {
            return Err(format!("{REPOS_WORD}: the folder is empty"));
        } else if folder.replace(w).is_some() {
            return Err(format!("{REPOS_WORD}: one folder at most"));
        }
    }
    let mut args: Vec<OsString> = vec![SCREEN_WORD.into()];
    if let Some(f) = folder {
        args.extend(["--at".into(), f.clone()]);
    }
    if let Some(p) = page {
        args.extend(["--page".into(), p.clone()]);
    }
    Ok(Repos::Screen(args))
}

/// The usage of the command.
pub fn repos_usage() -> String {
    format!(
        "usage: {0} {REPOS_WORD} [FOLDER] [--page activity]\n\n\
         Opens the Repositories screen in this terminal: your locations with every\n\
         repository under them. With FOLDER it goes to the repository or group that\n\
         holds that folder; --page activity shows the activity page first.\n\
         example: {0} {REPOS_WORD} .\n",
        crabitty_brand::BINARY_NAME
    )
}

/// Whether the config leaves the plugin switched on.
pub fn repositories_on(config: &Config) -> bool {
    let p = &config.plugins;
    p.enabled && !p.disabled.iter().any(|d| d == REPOSITORIES_ID)
}

/// The places the program `program` of the bundled plugin `id` is looked
/// for, in order, for an executable in `bin` on the system `os` (a
/// `std::env::consts::OS` value) of build `version`: `<id>/bin/<program>`
/// in each folder of bundled plugins
/// (`crabitty_config::dirs::bundled_candidates_on`, the folders every
/// program searches), then on macOS the bundle's programs folder
/// (`crabitty_config::dirs::bundled_program_dir`) when that is another.
pub fn bundled_program_candidates(
    bin: &Path,
    id: &str,
    program: &str,
    os: &str,
    version: &str,
) -> Vec<PathBuf> {
    let file = if os == "windows" {
        format!("{program}.exe")
    } else {
        program.to_owned()
    };
    let mut v: Vec<PathBuf> = crabitty_config::dirs::bundled_candidates_on(bin, os, version)
        .into_iter()
        .map(|d| d.join(id).join("bin").join(&file))
        .collect();
    if os == "macos" {
        let p = crabitty_config::dirs::bundled_program_dir(bin, id).join(&file);
        if !v.contains(&p) {
            v.push(p);
        }
    }
    v
}

/// The plugin's program for the executable `exe`.
fn program_near(exe: &Path) -> Option<PathBuf> {
    bundled_program_candidates(
        exe.parent()?,
        REPOSITORIES_ID,
        REPOSITORIES_PROGRAM,
        std::env::consts::OS,
        crabitty_config::dirs::VERSION,
    )
    .into_iter()
    .find(|p| p.is_file())
}

/// Runs the command (`words` are those after `repos`) and gives its exit
/// status: the screen's own, 1 when the plugin is off or its program is not
/// found, 2 for words that make no sense.
pub fn run_repos_command(words: &[OsString]) -> ExitCode {
    let me = crabitty_brand::BINARY_NAME;
    let args = match parse_repos(words) {
        Ok(Repos::Help) => {
            print!("{}", repos_usage());
            return ExitCode::SUCCESS;
        }
        Ok(Repos::Screen(args)) => args,
        Err(e) => {
            eprintln!("{me}: {e}\n{}", repos_usage());
            return ExitCode::from(exit_code::USAGE);
        }
    };
    // A config that does not load switches nothing off; the screen says
    // what is wrong with it.
    let on = crabitty_config::load(&Sources::platform_default(None))
        .map_or(true, |l| repositories_on(&l.config));
    if !on {
        eprintln!("{OFF}");
        return ExitCode::from(exit_code::FAILURE);
    }
    let program = crate::helper::own_paths()
        .iter()
        .find_map(|p| program_near(p));
    let Some(program) = program else {
        eprintln!(
            "The program of the Repositories plugin was not found among the bundled plugins \
             beside {me} or in <prefix>/lib/{}/plugins.",
            crabitty_brand::DIR_NAME
        );
        return ExitCode::from(exit_code::FAILURE);
    };
    crate::exec_session(&program, &args, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(w: &[&str]) -> Vec<OsString> {
        w.iter().map(OsString::from).collect()
    }

    // Broken, the word would be taken from another command, or the screen
    // would open at another folder or page than the one typed.
    #[test]
    fn the_words_become_the_screens_arguments() {
        assert_eq!(repos_words(&os(&["repos", "x"])), Some(&os(&["x"])[..]));
        assert_eq!(repos_words(&os(&["repo"])), None);
        assert_eq!(repos_words(&[]), None);
        for (words, want) in [
            (&[][..], &["screen"][..]),
            (&["."], &["screen", "--at", "."]),
            (&["--page", "activity"], &["screen", "--page", "activity"]),
            (
                &["--page", "activity", "/w"],
                &["screen", "--at", "/w", "--page", "activity"],
            ),
            (&["--", "-odd"], &["screen", "--at", "-odd"]),
        ] {
            assert_eq!(parse_repos(&os(words)), Ok(Repos::Screen(os(want))));
        }
        for bad in [
            &["a", "b"][..],
            &["--page"],
            &["--page", "x"],
            &["--at", "x"],
            &[""],
        ] {
            assert!(parse_repos(&os(bad)).is_err(), "{bad:?}");
        }
        for h in ["--help", "-h"] {
            assert_eq!(parse_repos(&os(&["x", h])), Ok(Repos::Help));
        }
        // No other parser of the launcher takes the word first.
        assert!(crabitty_core::launch::session_command_word(REPOS_WORD).is_none());
        assert!(!crate::PHASE6_WORDS.contains(&REPOS_WORD));
        let line = format!("{} {REPOS_WORD} [FOLDER]", crabitty_brand::BINARY_NAME);
        assert!(crabitty_core::launch::usage().contains(&line));
        assert!(repos_usage().contains(&line));
    }

    // Broken, the word would open a plugin the person switched off.
    #[test]
    fn the_config_switches_it_off() {
        let mut c = Config::default();
        assert!(repositories_on(&c), "on by default");
        c.plugins.disabled = vec!["io.zerkersec.agents".into()];
        assert!(repositories_on(&c));
        c.plugins.disabled.push(REPOSITORIES_ID.into());
        assert!(!repositories_on(&c));
        c.plugins.disabled.clear();
        c.plugins.enabled = false;
        assert!(!repositories_on(&c));
    }

    // Broken, the names here would not be those of the plugin that ships.
    #[test]
    fn the_names_are_the_plugins() {
        let manifest = include_str!("../../../plugins/repositories/plugin.toml");
        assert!(manifest.contains(&format!("id = \"{REPOSITORIES_ID}\"")));
        assert!(manifest.contains(&format!("linux = \"bin/{REPOSITORIES_PROGRAM}\"")));
        assert!(manifest.contains(&format!("windows = \"bin/{REPOSITORIES_PROGRAM}.exe\"")));
    }
}
