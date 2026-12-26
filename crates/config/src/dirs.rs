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
//!   `<prefix>/lib/<dir>/plugins`, else `<prefix>/share/<dir>/plugins`,
//!   the first that exists. `<prefix>` is the parent of the executable's
//!   directory, or, for a helper installed in `<prefix>/lib/<dir>/` (the GTK
//!   host, the session and plugin executables), the directory two levels
//!   up (`docs/user/install.md`). After these: on macOS the app bundle's
//!   `<exe dir>/../Resources/plugins` (plugin data; a plugin's programs
//!   stay in `<exe dir>/plugins/<id>/bin`, [`bundled_program_dir`]), on
//!   Windows `<exe dir>\<version>\plugins` (the installer's folder of this
//!   version).
//! - Helper programs (the session, plugin and pane host executables):
//!   beside the executable, else (Unix) `<prefix>/lib/<dir>/`, else on
//!   Windows `<exe dir>\<version>\` ([`helper_candidates`]).
//!
//! - Runtime (Unix only; remote-sessions spec 18.1): `$XDG_RUNTIME_DIR/<dir>`
//!   when the variable is absolute, else `None` (the session daemon then
//!   falls back to `<state>/run-<hash>/`, spec 4.1). `None` on Windows.
//!
//! Relative environment values are ignored, as the XDG specification
//! requires. No file system access except the bundled-directory probe.
//!
//! As root ([`AppDirs::resolve_on`] with a [`Host`] whose effective uid is
//! 0) the environment chooses no folder: they come from the home of uid 0
//! in the account database, and the runtime folder is `/run/user/0` only
//! when it is root's and private ([`crate::account`]).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::account::{Host, Ignored, ThisHost};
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
    ///
    /// As root the environment's folder variables are ignored, and each
    /// one that names another place is said once on standard error
    /// ([`resolve_on`](Self::resolve_on)).
    pub fn from_env() -> Option<Self> {
        let exe = std::env::current_exe().ok();
        let (dirs, ignored) = Self::resolve_on(
            cfg!(windows),
            &|k| std::env::var_os(k),
            exe.as_deref(),
            &ThisHost,
        );
        crate::account::warn_once(&ignored);
        dirs
    }

    /// [`resolve`](Self::resolve) for the process `host` describes: as
    /// root (effective uid 0, not Windows) config, data, state and cache
    /// are under the home of uid 0 in the account database (none without
    /// an entry), the runtime folder is [`Host::root_runtime`]'s, and
    /// `HOME`, the `XDG_*` folder variables and the user config override
    /// are not read; the variables that name another place are returned.
    /// Otherwise [`resolve`](Self::resolve) and nothing ignored.
    pub fn resolve_on(
        windows: bool,
        env: &dyn Fn(&str) -> Option<OsString>,
        exe: Option<&Path>,
        host: &dyn Host,
    ) -> (Option<Self>, Vec<Ignored>) {
        if windows || host.euid() != Some(0) {
            return (Self::resolve(windows, env, exe), Vec::new());
        }
        let home = host.account(0).map(|a| a.home);
        let runtime = host.root_runtime();
        let ignored = crate::account::root_ignored(env, home.as_deref(), runtime.as_deref());
        let root_env = crate::account::root_env(env, home.as_deref());
        let dirs = Self::resolve(false, &root_env, exe).map(|mut d| {
            d.runtime = runtime.map(|r| r.join(crabitty_brand::DIR_NAME));
            d
        });
        (dirs, ignored)
    }

    /// [`from_env`](Self::from_env) with the platform, the environment and
    /// the executable given (tests).
    pub fn resolve(
        windows: bool,
        env: &dyn Fn(&str) -> Option<OsString>,
        exe: Option<&Path>,
    ) -> Option<Self> {
        let dir = crabitty_brand::DIR_NAME;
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
        // The app bundle's folder only on macOS itself; `windows` decides
        // the rest, as before.
        let os = match (windows, std::env::consts::OS) {
            (true, _) => "windows",
            (false, "macos") => "macos",
            (false, _) => "unix",
        };
        let bundled = exe.and_then(Path::parent).and_then(|bin| {
            bundled_candidates_on(bin, os, VERSION)
                .into_iter()
                .find(|c| c.is_dir())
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

/// The directories searched for bundled plugins, in order, for an
/// executable in `bin` (see the module documentation).
pub fn bundled_candidates(bin: &Path, windows: bool) -> Vec<PathBuf> {
    let dir = crabitty_brand::DIR_NAME;
    let mut candidates = vec![bin.join("plugins")];
    if windows {
        return candidates;
    }
    // A helper in `<prefix>/lib/<dir>/` has its prefix two levels up.
    let in_lib_dir = bin.file_name().is_some_and(|n| n == dir)
        && bin
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "lib");
    let prefix = if in_lib_dir {
        bin.parent().and_then(Path::parent)
    } else {
        bin.parent()
    };
    if let Some(prefix) = prefix {
        for c in [
            prefix.join("lib").join(dir).join("plugins"),
            prefix.join("share").join(dir).join("plugins"),
        ] {
            if !candidates.contains(&c) {
                candidates.push(c);
            }
        }
    }
    candidates
}

/// This build's id: the name of the installer's folder of helper programs
/// and bundled plugins on Windows. The id and not the version number,
/// because two builds of one version must not share the folder: a running
/// daemon keeps its files in use, and an update must never write over
/// them.
pub const VERSION: &str = crabitty_brand::BUILD_ID;

/// [`bundled_candidates`] for the system `os` (a `std::env::consts::OS`
/// value) and the build `version`: the same places in the same order,
/// then on macOS the app bundle's `<bin>/../Resources/plugins` and on
/// Windows `<bin>\<version>\plugins`.
#[must_use]
pub fn bundled_candidates_on(bin: &Path, os: &str, version: &str) -> Vec<PathBuf> {
    let mut candidates = bundled_candidates(bin, os == "windows");
    let extra = match os {
        "macos" => bin
            .parent()
            .map(|contents| contents.join("Resources").join("plugins")),
        "windows" => Some(bin.join(version).join("plugins")),
        _ => None,
    };
    if let Some(c) = extra
        && !candidates.contains(&c)
    {
        candidates.push(c);
    }
    candidates
}

/// macOS app bundle: the folder of the programs of the bundled plugin
/// `id`, beside the executable in `bin` (`<bin>/plugins/<id>/bin`), when
/// its data is in `<bin>/../Resources/plugins/<id>`.
#[must_use]
pub fn bundled_program_dir(bin: &Path, id: &str) -> PathBuf {
    bin.join("plugins").join(id).join("bin")
}

/// The folders searched, in order, for a helper program of an executable
/// in `bin` on the system `os` (a `std::env::consts::OS` value) of build
/// `version`: `bin` itself, then `<prefix>/lib/<dir>`, then on Windows
/// `<bin>\<version>` (the installer's folder of this version).
#[must_use]
pub fn helper_candidates(bin: &Path, os: &str, version: &str) -> Vec<PathBuf> {
    let dir = crabitty_brand::DIR_NAME;
    let mut candidates = vec![bin.to_path_buf()];
    // A helper in `<prefix>/lib/<dir>/` has its prefix two levels up.
    let in_lib_dir = bin.file_name().is_some_and(|n| n == dir)
        && bin
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "lib");
    let prefix = if in_lib_dir {
        bin.parent().and_then(Path::parent)
    } else {
        bin.parent()
    };
    if let Some(prefix) = prefix {
        let lib = prefix.join("lib").join(dir);
        if lib != bin {
            candidates.push(lib);
        }
    }
    if os == "windows" {
        candidates.push(bin.join(version));
    }
    candidates
}

/// Where the product's own programs are, as seen from a bundled plugin's
/// program ([`product_dirs`]). Both lists are in the order to search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProductDirs {
    /// Folders of the helper programs (the session executable among them).
    pub helpers: Vec<PathBuf>,
    /// Folders of the launcher a person runs.
    pub launchers: Vec<PathBuf>,
}

/// The way back from [`bundled_candidates_on`] and [`helper_candidates`]:
/// the folders of the product's programs for the bundled plugin program
/// `program` (`<folder>/plugins/<id>/bin/<program>`) on the system `os` (a
/// `std::env::consts::OS` value). `None` when the path does not have that
/// form. No file system access.
///
/// `<folder>` is the programs' own folder in a build tree, in
/// `<prefix>/lib/<dir>` (Linux, the launcher then in `<prefix>/bin`) and in
/// the installer's folder of one build (Windows, the launcher then one
/// folder up). In a macOS app bundle it is `Contents/MacOS` or
/// `Contents/Resources`; the programs are in `Contents/MacOS` both times.
#[must_use]
pub fn product_dirs(program: &Path, os: &str) -> Option<ProductDirs> {
    let bin = program.parent()?;
    let id = bin.parent()?;
    let plugins = id.parent()?;
    let named = |p: &Path, n: &str| p.file_name().is_some_and(|f| f == n);
    if !named(bin, "bin")
        || !named(plugins, "plugins")
        || !id
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(crate::plugin::is_plugin_id)
    {
        return None;
    }
    let base = plugins.parent().filter(|b| !b.as_os_str().is_empty())?;
    if os == "windows" {
        let mut launchers: Vec<PathBuf> =
            base.parent().map(Path::to_path_buf).into_iter().collect();
        launchers.push(base.to_path_buf());
        return Some(ProductDirs {
            helpers: vec![base.to_path_buf()],
            launchers,
        });
    }
    if os == "macos"
        && named(base, "Resources")
        && let Some(contents) = base.parent()
    {
        let macos = contents.join("MacOS");
        return Some(ProductDirs {
            helpers: vec![macos.clone()],
            launchers: vec![macos],
        });
    }
    let dir = crabitty_brand::DIR_NAME;
    let mut helpers = vec![base.to_path_buf()];
    let mut launchers = vec![base.to_path_buf()];
    // `<prefix>/lib/<dir>`, or `<prefix>/share/<dir>` for the plugins alone.
    if named(base, dir)
        && let Some(above) = base.parent()
        && (named(above, "lib") || named(above, "share"))
        && let Some(prefix) = above.parent()
    {
        let lib = prefix.join("lib").join(dir);
        if !helpers.contains(&lib) {
            helpers.push(lib);
        }
        helpers.push(prefix.join("bin"));
        launchers = vec![prefix.join("bin")];
    } else if named(base, "bin")
        && let Some(prefix) = base.parent()
    {
        helpers.push(prefix.join("lib").join(dir));
    }
    Some(ProductDirs { helpers, launchers })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows a bundled plugin's program that cannot find the
    /// product's command line in one of the ways it is installed, or that
    /// looks for it in a folder that is not the product's.
    #[test]
    fn a_bundled_plugin_program_finds_the_products_programs() {
        let dir = crabitty_brand::DIR_NAME;
        let program = |base: &Path| {
            base.join("plugins")
                .join("com.example.x")
                .join("bin")
                .join("x")
        };
        // Installed on Linux.
        let lib = Path::new("/p/lib").join(dir);
        let got = product_dirs(&program(&lib), "linux").unwrap();
        assert_eq!(got.helpers, [lib.clone(), PathBuf::from("/p/bin")]);
        assert_eq!(got.launchers, [Path::new("/p/bin")]);
        // The plugins under `share`, the programs still under `lib`.
        let share = Path::new("/p/share").join(dir);
        let got = product_dirs(&program(&share), "linux").unwrap();
        assert_eq!(got.helpers[1], lib);
        assert_eq!(got.launchers, [Path::new("/p/bin")]);
        // A build tree: everything in one folder.
        let tree = Path::new("/src/target/debug");
        for os in ["linux", "macos"] {
            let got = product_dirs(&program(tree), os).unwrap();
            assert_eq!(got.helpers, [tree]);
            assert_eq!(got.launchers, [tree]);
        }
        // Beside a launcher in `<prefix>/bin`.
        let got = product_dirs(&program(Path::new("/p/bin")), "linux").unwrap();
        assert_eq!(got.helpers, [PathBuf::from("/p/bin"), lib]);
        // The app bundle, with the programs in either place.
        let macos = Path::new("/A.app/Contents/MacOS");
        for base in [macos, Path::new("/A.app/Contents/Resources")] {
            let got = product_dirs(&program(base), "macos").unwrap();
            assert_eq!(got.helpers, [macos]);
            assert_eq!(got.launchers, [macos]);
        }
        // The installer's folder of one build.
        let top = Path::new("/P");
        let build = top.join("1.2.3");
        let got = product_dirs(&program(&build), "windows").unwrap();
        assert_eq!(got.helpers, std::slice::from_ref(&build));
        assert_eq!(got.launchers, [top.to_path_buf(), build.clone()]);
        // It undoes what the search for plugins does.
        for (bin, os) in [
            ("/p/bin", "linux"),
            ("/P", "windows"),
            ("/A/MacOS", "macos"),
        ] {
            let bin = Path::new(bin);
            // Unix looks into `<prefix>/lib` on macOS as well, where no
            // launcher of an app bundle is.
            for plugins in bundled_candidates_on(bin, os, "1.2.3")
                .into_iter()
                .filter(|p| os != "macos" || p.starts_with(bin) || p.ends_with("Resources/plugins"))
            {
                let p = plugins.join("com.example.x").join("bin").join("x");
                let got = product_dirs(&p, os).unwrap();
                assert!(got.launchers.iter().any(|l| l == bin), "{os}: {p:?}");
            }
        }
        // Anything else is not a bundled plugin's program.
        for other in [
            "/p/bin/x",
            "/plugins/com.example.x/x",
            "/p/plugins/x/bin/x",
            "x",
        ] {
            assert_eq!(product_dirs(Path::new(other), "linux"), None, "{other}");
        }
    }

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
        let dir = crabitty_brand::DIR_NAME;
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
        let dir = crabitty_brand::DIR_NAME;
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
            Box::leak(format!("{}_CONFIG", crabitty_brand::ENV_PREFIX).into_boxed_str());
        let pairs: &'static [(&'static str, &'static str)] =
            Box::leak(vec![("HOME", "/h"), (var, "/elsewhere/my.toml")].into_boxed_slice());
        let d = AppDirs::resolve(false, &env(pairs), None).unwrap();
        assert_eq!(d.config, Path::new("/elsewhere"));
    }

    /// A host whose effective uid and account entries the test chooses.
    struct Fake {
        euid: Option<u32>,
        root_home: Option<&'static str>,
        runtime: bool,
    }

    impl Host for Fake {
        fn euid(&self) -> Option<u32> {
            self.euid
        }
        fn account(&self, uid: u32) -> Option<crate::account::Account> {
            (uid == 0).then_some(())?;
            Some(crate::account::Account {
                uid,
                name: "root".into(),
                home: PathBuf::from(self.root_home?),
                shell: Some("/bin/sh".into()),
            })
        }
        fn root_runtime(&self) -> Option<PathBuf> {
            self.runtime
                .then(|| PathBuf::from(crate::account::ROOT_RUNTIME))
        }
    }

    #[test]
    fn as_root_the_folders_come_from_roots_home_and_the_environment_is_ignored() {
        let dir = crabitty_brand::DIR_NAME;
        let var: &'static str = Box::leak(crate::account::config_override_var().into_boxed_str());
        let pairs: &'static [(&'static str, &'static str)] = Box::leak(
            vec![
                ("HOME", "/home/dana"),
                ("XDG_CONFIG_HOME", "/home/dana/.config"),
                ("XDG_DATA_HOME", "/home/dana/.local/share"),
                ("XDG_STATE_HOME", "/home/dana/.local/state"),
                ("XDG_CACHE_HOME", "/home/dana/.cache"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                (var, "/home/dana/evil.toml"),
            ]
            .into_boxed_slice(),
        );
        let root = Fake {
            euid: Some(0),
            root_home: Some("/root"),
            runtime: true,
        };
        let (d, ignored) = AppDirs::resolve_on(false, &env(pairs), None, &root);
        let d = d.unwrap();
        assert_eq!(d.config, Path::new("/root/.config").join(dir));
        assert_eq!(d.data, Path::new("/root/.local/share").join(dir));
        assert_eq!(d.state, Path::new("/root/.local/state").join(dir));
        assert_eq!(d.cache, Path::new("/root/.cache").join(dir));
        assert_eq!(d.runtime, Some(Path::new("/run/user/0").join(dir)));
        let vars: Vec<&str> = ignored.iter().map(|i| i.var.as_str()).collect();
        assert_eq!(
            vars,
            [
                "HOME",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_STATE_HOME",
                "XDG_CACHE_HOME",
                "XDG_RUNTIME_DIR",
                var
            ]
        );
        // Without a private `/run/user/0`: no runtime folder (the socket
        // goes to the state folder), even with `XDG_RUNTIME_DIR` set.
        let no_run = Fake {
            runtime: false,
            ..root
        };
        let (d, _) = AppDirs::resolve_on(false, &env(pairs), None, &no_run);
        assert_eq!(d.unwrap().runtime, None);
        // No account entry for uid 0: no folders, whatever `HOME` says.
        let lost = Fake {
            root_home: None,
            ..no_run
        };
        assert_eq!(AppDirs::resolve_on(false, &env(pairs), None, &lost).0, None);
        // Not root, or Windows: the ordinary rules, nothing ignored.
        for host in [
            Fake {
                euid: Some(1000),
                root_home: Some("/root"),
                runtime: true,
            },
            Fake {
                euid: None,
                root_home: Some("/root"),
                runtime: true,
            },
        ] {
            let (d, ignored) = AppDirs::resolve_on(false, &env(pairs), None, &host);
            let d = d.unwrap();
            // The override names the user file; its folder is the config one.
            assert_eq!(d.config, Path::new("/home/dana"));
            assert_eq!(d.state, Path::new("/home/dana/.local/state").join(dir));
            assert_eq!(d.runtime, Some(Path::new("/run/user/1000").join(dir)));
            assert!(ignored.is_empty());
        }
        let root_on_windows = AppDirs::resolve_on(
            true,
            &env(&[("APPDATA", r"C:\R"), ("LOCALAPPDATA", r"C:\L")]),
            None,
            &Fake {
                euid: Some(0),
                root_home: Some("/root"),
                runtime: true,
            },
        );
        assert!(root_on_windows.0.is_some() && root_on_windows.1.is_empty());
    }

    #[test]
    fn windows_directories_are_local() {
        let dir = crabitty_brand::DIR_NAME;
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
            .join(crabitty_brand::DIR_NAME)
            .join("plugins");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(base.join("bin")).unwrap();
        let exe = base.join("bin").join("x");
        let d = AppDirs::resolve(false, &env(&[("HOME", "/h")]), Some(&exe)).unwrap();
        assert_eq!(d.bundled.as_deref(), Some(lib.as_path()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bundled_candidates_for_launcher_and_helpers() {
        let dir = crabitty_brand::DIR_NAME;
        let prefix = Path::new("/p");
        let lib = prefix.join("lib").join(dir);
        let share = prefix.join("share").join(dir).join("plugins");
        // The launcher in <prefix>/bin.
        assert_eq!(
            bundled_candidates(&prefix.join("bin"), false),
            [
                prefix.join("bin").join("plugins"),
                lib.join("plugins"),
                share.clone()
            ]
        );
        // A helper in <prefix>/lib/<dir>: its own plugins directory is the
        // lib one, and the share one is still searched.
        assert_eq!(
            bundled_candidates(&lib, false),
            [lib.join("plugins"), share]
        );
        // Windows: beside the executable only.
        assert_eq!(
            bundled_candidates(Path::new(r"C:\P"), true),
            [Path::new(r"C:\P").join("plugins")]
        );
    }

    /// Broken, this shows a new place searched before the existing ones,
    /// an existing place lost, or the app bundle's or the installer's
    /// folder of plugins missing on its system.
    #[test]
    fn the_app_bundle_and_the_versioned_folder_come_after_the_existing_places() {
        let dir = crabitty_brand::DIR_NAME;
        let bin = Path::new("/A.app/Contents/MacOS");
        let mac = bundled_candidates_on(bin, "macos", "1.2.3");
        assert_eq!(mac[..mac.len() - 1], bundled_candidates(bin, false)[..]);
        assert_eq!(
            mac.last().unwrap(),
            &Path::new("/A.app/Contents/Resources/plugins")
        );
        assert_eq!(
            bundled_program_dir(bin, "com.example.x"),
            Path::new("/A.app/Contents/MacOS/plugins/com.example.x/bin")
        );
        let win = Path::new(r"C:\P");
        assert_eq!(
            bundled_candidates_on(win, "windows", "1.2.3"),
            [win.join("plugins"), win.join("1.2.3").join("plugins")]
        );
        let linux = Path::new("/p/bin");
        assert_eq!(
            bundled_candidates_on(linux, "linux", "1.2.3"),
            bundled_candidates(linux, false)
        );
        // Helpers: beside the executable first.
        assert_eq!(
            helper_candidates(linux, "linux", "1.2.3"),
            [linux.to_path_buf(), Path::new("/p/lib").join(dir)]
        );
        assert_eq!(
            helper_candidates(linux, "windows", "1.2.3"),
            [
                linux.to_path_buf(),
                Path::new("/p/lib").join(dir),
                linux.join("1.2.3")
            ]
        );
        let lib = Path::new("/p/lib").join(dir);
        assert_eq!(
            helper_candidates(&lib, "linux", "1.2.3"),
            std::slice::from_ref(&lib)
        );
    }

    #[test]
    fn bundled_plugins_under_share_for_a_helper() {
        let base = std::env::temp_dir().join(format!("appdirs-share-{}", std::process::id()));
        let dir = crabitty_brand::DIR_NAME;
        let share = base.join("share").join(dir).join("plugins");
        let helper_dir = base.join("lib").join(dir);
        std::fs::create_dir_all(&share).unwrap();
        std::fs::create_dir_all(&helper_dir).unwrap();
        let exe = helper_dir.join("x");
        let d = AppDirs::resolve(false, &env(&[("HOME", "/h")]), Some(&exe)).unwrap();
        assert_eq!(d.bundled.as_deref(), Some(share.as_path()));
        let _ = std::fs::remove_dir_all(&base);
    }
}
