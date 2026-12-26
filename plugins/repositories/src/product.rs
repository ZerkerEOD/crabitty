//! Finding the product's own command line from the screen: the session
//! program for `new-tab`, `split`, `agents runs` and `history search`, the
//! launcher for a new window; and `gh`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crabitty_config::dirs::product_dirs;
use crabitty_core::env::{SessionEnv, pane_variable, session_variable};

use crate::scan::paths;

/// The product's programs, found from this program's own path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Product {
    /// The session program (run with `ctl` first); `None` when not found.
    pub session: Option<PathBuf>,
    /// The program that opens a window (on Windows the console one).
    pub launcher: Option<PathBuf>,
}

impl Product {
    /// Looks beside this program, then in `PATH`.
    pub fn find() -> Self {
        let exe = std::env::current_exe().ok();
        // A build tree or a packager may have linked the program.
        let real = exe.as_deref().and_then(|e| std::fs::canonicalize(e).ok());
        let exes: Vec<&Path> = exe.iter().chain(&real).map(PathBuf::as_path).collect();
        Self::find_from(
            &exes,
            std::env::var_os("PATH").as_deref(),
            std::env::consts::OS,
        )
    }

    /// [`find`](Self::find) for the program at one of `exes`.
    #[must_use]
    pub fn find_from(exes: &[&Path], path: Option<&OsStr>, os: &str) -> Self {
        let near: Vec<_> = exes.iter().filter_map(|e| product_dirs(e, os)).collect();
        let search = paths::search_folders(path);
        let look = |beside: Vec<&PathBuf>, names: &[String]| {
            beside
                .into_iter()
                .chain(&search)
                .flat_map(|d| names.iter().map(|n| d.join(n)))
                .find(|p| paths::is_program(p))
        };
        Self {
            session: look(
                near.iter().flat_map(|d| &d.helpers).collect(),
                &session_names(os),
            ),
            launcher: look(
                near.iter().flat_map(|d| &d.launchers).collect(),
                &launcher_names(os),
            ),
        }
    }

    /// The program and arguments that run `words`, a command of the session
    /// program such as `new-tab …` or `agents runs …` (with or without
    /// [`CONTROL`] in front); `None` when there is no program for it. The
    /// one rule for everything this plugin asks of the product.
    ///
    /// Without a session program the launcher gets the words without
    /// [`CONTROL`] and passes them on, output and exit status unchanged, to
    /// the session program of its own build. After an update that is the
    /// only way to find it from an open screen on Windows, where every
    /// build has a folder of its own.
    #[must_use]
    pub fn control(&self, words: &[OsString]) -> Option<(PathBuf, Vec<OsString>)> {
        let has_word = words.first().is_some_and(|w| w == CONTROL);
        let words = words.iter().skip(usize::from(has_word)).cloned();
        match (&self.session, &self.launcher) {
            (Some(s), _) => Some((
                s.clone(),
                std::iter::once(CONTROL.into()).chain(words).collect(),
            )),
            (None, Some(l)) => Some((l.clone(), words.collect())),
            (None, None) => None,
        }
    }
}

/// The word that makes the session program run a command of the product.
pub const CONTROL: &str = "ctl";

fn session_names(os: &str) -> Vec<String> {
    let name = crabitty_brand::SESSION_BINARY_NAME;
    vec![if os == "windows" {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }]
}

/// On Windows the launcher's console build only: the window program gives
/// no output and no exit status to the program that starts it.
fn launcher_names(os: &str) -> Vec<String> {
    if os == "windows" {
        vec![
            format!("{}.com", crabitty_brand::BINARY_NAME),
            format!("{}.exe", crabitty_brand::CONSOLE_BINARY_NAME),
        ]
    } else {
        vec![crabitty_brand::BINARY_NAME.to_owned()]
    }
}

/// The session and pane this program runs in, from the pane's variables;
/// `None` in a plain window or another terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InSession {
    /// The pane's id, for `split -t`.
    pub pane: String,
}

impl InSession {
    /// Reads the variables.
    pub fn from_env() -> Option<Self> {
        Self::from_vars(&|k| std::env::var_os(k))
    }

    /// [`from_env`](Self::from_env) with the variables given.
    pub fn from_vars(var: &dyn Fn(&str) -> Option<OsString>) -> Option<Self> {
        SessionEnv::parse(&var(&session_variable())?)?;
        let pane = var(&pane_variable())?.into_string().ok()?;
        let is_id = (1..=20).contains(&pane.len()) && pane.bytes().all(|b| b.is_ascii_digit());
        is_id.then_some(Self { pane })
    }
}

/// `gh` in this program's `PATH`, then on macOS in the Homebrew folders,
/// which a program started from the Finder does not have there.
#[must_use]
pub fn find_gh() -> Option<PathBuf> {
    let mut folders = paths::search_folders(std::env::var_os("PATH").as_deref());
    if cfg!(target_os = "macos") {
        folders.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    let name = if cfg!(windows) { "gh.exe" } else { "gh" };
    folders
        .into_iter()
        .map(|d| d.join(name))
        .find(|p| paths::is_program(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::files::testing::Temp;

    /// Puts a program into a folder of the test.
    fn program(t: &Temp, rel: &str) -> PathBuf {
        let p = t.file(rel, "x");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("set");
        }
        p
    }

    const ID: &str = "plugins/com.example.x/bin/x";

    // Broken, the screen would open no tab and show no agents in an
    // installed product, or take a program of another build from `PATH`.
    #[test]
    fn programs_beside_this_one_come_before_path() {
        let t = Temp::new("product");
        let (s, l) = (
            crabitty_brand::SESSION_BINARY_NAME,
            crabitty_brand::BINARY_NAME,
        );
        let base = format!("p/lib/{}", crabitty_brand::DIR_NAME);
        let exe = program(&t, &format!("{base}/{ID}"));
        let session = program(&t, &format!("{base}/{s}"));
        let launcher = program(&t, &format!("p/bin/{l}"));
        let other = program(&t, &format!("other/{s}"));
        program(&t, &format!("other/{l}"));
        let path = std::env::join_paths([other.parent().expect("a folder")]).expect("a PATH");
        let got = Product::find_from(&[&exe], Some(&path), "linux");
        assert_eq!(
            got,
            Product {
                session: Some(session),
                launcher: Some(launcher)
            }
        );
        // Not started as a bundled plugin: `PATH` alone.
        let got = Product::find_from(&[Path::new("x")], Some(&path), "linux");
        assert_eq!(got.session, Some(other));
        let got = Product::find_from(&[], None, "linux");
        assert_eq!((got.session, got.launcher), (None, None));
    }

    // Broken, "window" on Windows would start the program that says
    // nothing about how it went.
    #[test]
    fn on_windows_the_console_launcher_is_used() {
        let t = Temp::new("product-win");
        let (s, l) = (
            crabitty_brand::SESSION_BINARY_NAME,
            crabitty_brand::BINARY_NAME,
        );
        let exe = program(&t, &format!("P/build/{ID}"));
        let session = program(&t, &format!("P/build/{s}.exe"));
        program(&t, &format!("P/{l}.exe"));
        let got = Product::find_from(&[&exe], None, "windows");
        assert_eq!((got.session, got.launcher), (Some(session), None));
        let com = program(&t, &format!("P/{l}.com"));
        let got = Product::find_from(&[&exe], None, "windows");
        assert_eq!(got.launcher, Some(com));
    }

    // Broken, a screen left open across an update on Windows would ask
    // nobody: only the launcher, one folder up, is still found from there.
    #[test]
    fn after_an_update_the_launcher_passes_the_words_on() {
        let t = Temp::new("product-update");
        let (s, l) = (
            crabitty_brand::SESSION_BINARY_NAME,
            crabitty_brand::BINARY_NAME,
        );
        let exe = program(&t, &format!("P/old/{ID}"));
        let session = program(&t, &format!("P/old/{s}.exe"));
        let com = program(&t, &format!("P/{l}.com"));
        let words = |w: &[&str]| w.iter().map(OsString::from).collect::<Vec<_>>();
        let with = words(&["ctl", "agents", "list", "--json"]);
        let without = words(&["agents", "list", "--json"]);
        let find = || Product::find_from(&[&exe], None, "windows");
        for asked in [&with, &without] {
            assert_eq!(find().control(asked), Some((session.clone(), with.clone())));
        }
        std::fs::remove_file(&session).expect("removed");
        program(&t, &format!("P/new/{s}.exe"));
        for asked in [&with, &without] {
            assert_eq!(find().control(asked), Some((com.clone(), without.clone())));
        }
        std::fs::remove_file(&com).expect("removed");
        assert_eq!(find().control(&with), None);
    }

    // Broken, tab and split would be offered where they act on some other
    // session, or a strange value would reach a command line.
    #[test]
    fn the_session_comes_from_both_variables() {
        let get = |session: &'static str, pane: &'static str| {
            InSession::from_vars(&move |k| {
                if k == session_variable() {
                    Some(session.into())
                } else if k == pane_variable() {
                    Some(pane.into())
                } else {
                    None
                }
            })
        };
        let ok = get("/run/x,1,2", "7");
        assert_eq!(ok.map(|s| s.pane).as_deref(), Some("7"));
        for (s, p) in [
            ("", "7"),
            ("/run/x", "7"),
            ("/run/x,1,2", ""),
            ("/run/x,1,2", "7 -x"),
        ] {
            assert_eq!(get(s, p), None, "{s:?} {p:?}");
        }
        assert_eq!(InSession::from_vars(&|_| None), None);
    }
}
