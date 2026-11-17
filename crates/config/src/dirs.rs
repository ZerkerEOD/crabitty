//! The application's per-user directories, in one place (plugins spec 7.6):
//! the GUI's plugin host, the `+plugin` tool, the plugins page and the
//! package store all resolve them here, so a plugin the tool installs is the
//! plugin the host finds.
//!
//! - Linux and other Unix: `$XDG_DATA_HOME/<dir>` (else
//!   `~/.local/share/<dir>`), `$XDG_STATE_HOME/<dir>` (`~/.local/state`),
//!   `$XDG_CACHE_HOME/<dir>` (`~/.cache`).
//! - Windows: `%LOCALAPPDATA%\<dir>\data`, `\state` and `\cache` (local,
//!   never roaming: packages and the AOT cache are machine-specific).
//! - The config directory is the directory of the user's config file as the
//!   loader finds it (`<ENV_PREFIX>_CONFIG`, then the platform location), so
//!   `plugins.lock` sits next to the file `+plugin disable` edits.
//! - Bundled plugins: `<exe dir>/plugins`, else (Unix)
//!   `<exe dir>/../lib/<dir>/plugins`, the first that exists.
//!
//! - Runtime (Unix only; remote-sessions spec 18.1): `$XDG_RUNTIME_DIR/<dir>`
//!   when the variable is absolute, else `None` (the session daemon then
//!   falls back to `<state>/run-<hash>/`, spec 4.1). `None` on Windows.
//!
//! Relative environment values are ignored, as the XDG specification
//! requires. No file system access except the bundled-directory probe.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::load::{is_absolute, platform_sources};

/// The resolved directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppDirs {
    /// Per-user data directory of the application.
    pub data: PathBuf,
    /// Per-user state directory.
    pub state: PathBuf,
    /// Per-user cache directory.
    pub cache: PathBuf,
    /// The directory of the user's config file.
    pub config: PathBuf,
    /// Bundled plugins in the install prefix, if the directory exists.
    pub bundled: Option<PathBuf>,
    /// Per-login runtime directory (Unix `$XDG_RUNTIME_DIR/<dir>`), where
    /// the session daemon's socket lives (remote-sessions spec 18.1).
    pub runtime: Option<PathBuf>,
}

impl AppDirs {
    /// For this user and executable; `None` without a home (Unix) or
    /// local application data directory (Windows).
    pub fn from_env() -> Option<Self> {
        let exe = std::env::current_exe().ok();
        Self::resolve(cfg!(windows), &|k| std::env::var_os(k), exe.as_deref())
    }

    /// [`from_env`](Self::from_env) with the platform, the environment and
    /// the executable given (tests).
    pub fn resolve(
        windows: bool,
        env: &dyn Fn(&str) -> Option<OsString>,
        exe: Option<&Path>,
    ) -> Option<Self> {
        let dir = hermitty_brand::DIR_NAME;
        let abs = |name: &str| {
            env(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .filter(|p| is_absolute(p, windows))
        };
        let config = platform_sources(None, windows, env)
            .user?
            .parent()
            .map(Path::to_path_buf)?;
        let (data, state, cache) = if windows {
            let base = abs("LOCALAPPDATA")?.join(dir);
            (base.join("data"), base.join("state"), base.join("cache"))
        } else {
            let home = abs("HOME");
            let pick = |var: &str, fallback: &[&str]| {
                abs(var)
                    .or_else(|| {
                        home.as_ref()
                            .map(|h| fallback.iter().fold(h.clone(), |p, s| p.join(s)))
                    })
                    .map(|p| p.join(dir))
            };
            (
                pick("XDG_DATA_HOME", &[".local", "share"])?,
                pick("XDG_STATE_HOME", &[".local", "state"])?,
                pick("XDG_CACHE_HOME", &[".cache"])?,
            )
        };
        let bundled = exe.and_then(Path::parent).and_then(|bin| {
            let mut candidates = vec![bin.join("plugins")];
            if !windows && let Some(prefix) = bin.parent() {
                candidates.push(prefix.join("lib").join(dir).join("plugins"));
            }
            candidates.into_iter().find(|c| c.is_dir())
        });
        let runtime = if windows {
            None
        } else {
            abs("XDG_RUNTIME_DIR").map(|p| p.join(dir))
        };
        Some(Self {
            data,
            state,
            cache,
            config,
            bundled,
            runtime,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| OsString::from(*v))
        }
    }

    #[test]
    fn unix_directories_follow_xdg() {
        let dir = hermitty_brand::DIR_NAME;
        let d = AppDirs::resolve(
            false,
            &env(&[
                ("HOME", "/h"),
                ("XDG_CACHE_HOME", "/c"),
                ("XDG_DATA_HOME", "rel"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(d.cache, Path::new("/c").join(dir));
        assert_eq!(
            d.data,
            Path::new("/h/.local/share").join(dir),
            "relative ignored"
        );
        assert_eq!(d.state, Path::new("/h/.local/state").join(dir));
        assert_eq!(d.config, Path::new("/h/.config").join(dir));
        assert_eq!(d.bundled, None);
        assert_eq!(d.runtime, None);
        assert_eq!(AppDirs::resolve(false, &env(&[]), None), None);
    }

    #[test]
    fn runtime_directory_needs_an_absolute_xdg_runtime_dir() {
        let dir = hermitty_brand::DIR_NAME;
        let d = AppDirs::resolve(
            false,
            &env(&[("HOME", "/h"), ("XDG_RUNTIME_DIR", "/run/user/1000")]),
            None,
        )
        .unwrap();
        assert_eq!(d.runtime, Some(Path::new("/run/user/1000").join(dir)));
        let d = AppDirs::resolve(
            false,
            &env(&[("HOME", "/h"), ("XDG_RUNTIME_DIR", "run")]),
            None,
        )
        .unwrap();
        assert_eq!(d.runtime, None);
        let d = AppDirs::resolve(
            true,
            &env(&[
                ("APPDATA", r"C:\R"),
                ("LOCALAPPDATA", r"C:\L"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(d.runtime, None);
    }

    #[test]
    fn the_config_directory_follows_the_config_override() {
        let var: &'static str =
            Box::leak(format!("{}_CONFIG", hermitty_brand::ENV_PREFIX).into_boxed_str());
        let pairs: &'static [(&'static str, &'static str)] =
            Box::leak(vec![("HOME", "/h"), (var, "/elsewhere/my.toml")].into_boxed_slice());
        let d = AppDirs::resolve(false, &env(pairs), None).unwrap();
        assert_eq!(d.config, Path::new("/elsewhere"));
    }

    #[test]
    fn windows_directories_are_local() {
        let dir = hermitty_brand::DIR_NAME;
        let d = AppDirs::resolve(
            true,
            &env(&[("APPDATA", r"C:\R"), ("LOCALAPPDATA", r"C:\L")]),
            None,
        )
        .unwrap();
        assert_eq!(d.data, PathBuf::from(r"C:\L").join(dir).join("data"));
        assert_eq!(d.state, PathBuf::from(r"C:\L").join(dir).join("state"));
        assert_eq!(d.cache, PathBuf::from(r"C:\L").join(dir).join("cache"));
        assert_eq!(d.config, PathBuf::from(r"C:\R").join(dir));
        assert_eq!(
            AppDirs::resolve(
                true,
                &env(&[("APPDATA", r"C:\R"), ("LOCALAPPDATA", "rel")]),
                None
            ),
            None
        );
    }

    #[test]
    fn bundled_plugins_beside_the_executable() {
        let base = std::env::temp_dir().join(format!("appdirs-bundled-{}", std::process::id()));
        let lib = base
            .join("lib")
            .join(hermitty_brand::DIR_NAME)
            .join("plugins");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(base.join("bin")).unwrap();
        let exe = base.join("bin").join("x");
        let d = AppDirs::resolve(false, &env(&[("HOME", "/h")]), Some(&exe)).unwrap();
        assert_eq!(d.bundled.as_deref(), Some(lib.as_path()));
        let _ = std::fs::remove_dir_all(&base);
    }
}
