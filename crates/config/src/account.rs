//! Who this process runs as, and what that changes about its folders.
//!
//! A process that runs as root takes no path from its environment: `HOME`
//! and the `XDG_*` folder variables may have been left by the account
//! that started it (`sudo -E`, a kept variable), and a config file or a
//! state folder that account can write would steer a root process. So, as
//! root, the folders come from the home of uid 0 in the account database,
//! the system config layer is `/etc/xdg`, the runtime folder is
//! `/run/user/0` only when it is root's and private, and the user config
//! override variable is not read. Each variable that is set and names
//! another place is said once on standard error ([`Ignored`]).
//!
//! [`Host`] is what [`AppDirs::resolve_on`](crate::dirs::AppDirs::resolve_on)
//! and [`Sources`](crate::Sources) need to know about the process and the
//! system, so both can be tested without being root; [`ThisHost`] is the
//! real one.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

/// The folder variables a root process does not read.
pub const ROOT_IGNORES: &[&str] = &[
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_DIRS",
];

/// Root's runtime folder, used only when it passes [`ThisHost`]'s probe.
pub const ROOT_RUNTIME: &str = "/run/user/0";

/// The system config base of a root process.
pub const ROOT_SYSTEM_CONFIG: &str = "/etc/xdg";

/// The longest shown part of an ignored value.
const SHOWN_MAX: usize = 200;

/// `<ENV_PREFIX>_CONFIG`: the user config file override.
#[must_use]
pub fn config_override_var() -> String {
    format!("{}_CONFIG", crabitty_brand::ENV_PREFIX)
}

/// An account of the account database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    /// Its uid.
    pub uid: u32,
    /// Its name.
    pub name: String,
    /// Its home folder (absolute).
    pub home: PathBuf,
    /// Its login shell (absolute), when the entry names one.
    pub shell: Option<PathBuf>,
}

/// What resolving the folders needs to know about this process and its
/// system.
pub trait Host {
    /// The effective uid; `None` where there are none (Windows) or where
    /// the ordinary rules apply (tests of them).
    fn euid(&self) -> Option<u32>;
    /// The account database's entry for `uid`.
    fn account(&self, uid: u32) -> Option<Account>;
    /// [`ROOT_RUNTIME`] when it exists, passes the chain check and is a
    /// folder of root with mode 0700.
    fn root_runtime(&self) -> Option<PathBuf>;
}

/// The ordinary rules: no uid, nothing looked up.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ordinary;

impl Host for Ordinary {
    fn euid(&self) -> Option<u32> {
        None
    }
    fn account(&self, _uid: u32) -> Option<Account> {
        None
    }
    fn root_runtime(&self) -> Option<PathBuf> {
        None
    }
}

/// This process and this system.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThisHost;

/// The account database file.
#[cfg(unix)]
const PASSWD: &str = "/etc/passwd";
/// The most of it read.
#[cfg(unix)]
const PASSWD_MAX: u64 = 4 << 20;

impl Host for ThisHost {
    fn euid(&self) -> Option<u32> {
        crabitty_privilege::uid::effective()
    }

    fn account(&self, uid: u32) -> Option<Account> {
        #[cfg(unix)]
        {
            use std::io::Read as _;
            // As root the file passes the chain check first (it is
            // root's on every system); otherwise it is read as it is.
            let file = if crabitty_privilege::uid::is_root() {
                crabitty_privilege::chain::open_file(
                    Path::new(PASSWD),
                    &crabitty_privilege::chain::Policy::root(),
                )
                .ok()??
            } else {
                std::fs::File::open(PASSWD).ok()?
            };
            let mut buf = Vec::new();
            file.take(PASSWD_MAX).read_to_end(&mut buf).ok()?;
            account_in(&String::from_utf8_lossy(&buf), uid)
        }
        #[cfg(not(unix))]
        {
            let _ = uid;
            None
        }
    }

    fn root_runtime(&self) -> Option<PathBuf> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let p = Path::new(ROOT_RUNTIME);
            let policy = crabitty_privilege::chain::Policy::root();
            crabitty_privilege::chain::check_dir_chain(p, &policy).ok()?;
            let m = std::fs::symlink_metadata(p).ok()?;
            (m.is_dir() && m.uid() == 0 && m.mode() & 0o777 == 0o700).then(|| p.to_path_buf())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

/// The first entry of a passwd text (passwd(5)) whose uid is `uid`, when
/// its home is absolute; a shell that is not absolute or holds control
/// characters is left out.
#[must_use]
pub fn account_in(text: &str, uid: u32) -> Option<Account> {
    let line = text
        .lines()
        .filter_map(crate::sharing::passwd_line)
        .find(|l| l.uid == uid)?;
    let clean = |s: &str| !s.is_empty() && s.starts_with('/') && !s.chars().any(char::is_control);
    if !clean(line.home) {
        return None;
    }
    Some(Account {
        uid,
        name: line.name.chars().filter(|c| !c.is_control()).collect(),
        home: PathBuf::from(line.home),
        shell: clean(line.shell.trim()).then(|| PathBuf::from(line.shell.trim())),
    })
}

/// The environment a root process sees: `HOME` is `home` (absent when
/// unknown), the variables of [`ROOT_IGNORES`] and the user config
/// override are absent, everything else is `env`'s.
pub fn root_env<'a>(
    env: &'a dyn Fn(&str) -> Option<OsString>,
    home: Option<&'a Path>,
) -> impl Fn(&str) -> Option<OsString> + 'a {
    let config_var = config_override_var();
    move |k: &str| {
        if k == "HOME" {
            home.map(|h| h.as_os_str().to_owned())
        } else if ROOT_IGNORES.contains(&k) || k == config_var {
            None
        } else {
            env(k)
        }
    }
}

/// What a root process uses instead of an ignored variable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Used {
    /// This folder or file.
    Path(PathBuf),
    /// No runtime folder: the socket is in this state folder.
    StateFolder(PathBuf),
}

/// A variable a root process did not use, and what it used instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ignored {
    /// The variable.
    pub var: String,
    /// Its value.
    pub value: OsString,
    /// What was used.
    pub used: Used,
}

/// A value as shown: control characters removed, at most 200 bytes.
fn shown(v: &std::ffi::OsStr) -> String {
    let mut out = String::new();
    for c in v.to_string_lossy().chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > SHOWN_MAX {
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

impl fmt::Display for Ignored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is set to {}, which a program running as root does not use; ",
            self.var,
            shown(&self.value)
        )?;
        match &self.used {
            Used::Path(p) => write!(f, "it uses {}.", p.display()),
            Used::StateFolder(p) => {
                write!(
                    f,
                    "it keeps its socket in the state folder {}.",
                    p.display()
                )
            }
        }
    }
}

/// The variables a root process with home `home` and runtime base
/// `runtime` (see [`Host::root_runtime`]) ignores although they are set
/// and name another place than the one it uses, in a fixed order. With no
/// home, `HOME` and the per-user folders are not reported (there are no
/// per-user folders then).
#[must_use]
pub fn root_ignored(
    env: &dyn Fn(&str) -> Option<OsString>,
    home: Option<&Path>,
    runtime: Option<&Path>,
) -> Vec<Ignored> {
    let dir = crabitty_brand::DIR_NAME;
    let check = |var: &str, used: Option<Used>| -> Option<Ignored> {
        let value = env(var).filter(|v| !v.is_empty())?;
        let used = used?;
        let same = match &used {
            Used::Path(p) => Path::new(&value) == p.as_path(),
            Used::StateFolder(_) => false,
        };
        (!same).then(|| Ignored {
            var: var.to_owned(),
            value,
            used,
        })
    };
    let under = |parts: &[&str]| home.map(|h| parts.iter().fold(h.to_path_buf(), |p, s| p.join(s)));
    let mut out: Vec<Ignored> = [
        check("HOME", home.map(|h| Used::Path(h.to_path_buf()))),
        check("XDG_CONFIG_HOME", under(&[".config"]).map(Used::Path)),
        check("XDG_DATA_HOME", under(&[".local", "share"]).map(Used::Path)),
        check(
            "XDG_STATE_HOME",
            under(&[".local", "state"]).map(Used::Path),
        ),
        check("XDG_CACHE_HOME", under(&[".cache"]).map(Used::Path)),
        check(
            "XDG_RUNTIME_DIR",
            match runtime {
                Some(r) => Some(Used::Path(r.to_path_buf())),
                None => under(&[".local", "state", dir]).map(Used::StateFolder),
            },
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    // `XDG_CONFIG_DIRS` is a list: it names another place when its first
    // absolute entry is not the system base used.
    if let Some(v) = env("XDG_CONFIG_DIRS").filter(|v| !v.is_empty()) {
        let first = v
            .to_string_lossy()
            .split(':')
            .find(|p| p.starts_with('/'))
            .map(PathBuf::from);
        if first.as_deref() != Some(Path::new(ROOT_SYSTEM_CONFIG)) {
            out.push(Ignored {
                var: "XDG_CONFIG_DIRS".into(),
                value: v,
                used: Used::Path(PathBuf::from(ROOT_SYSTEM_CONFIG)),
            });
        }
    }
    out.extend(check(
        &config_override_var(),
        under(&[".config", dir, "config.toml"]).map(Used::Path),
    ));
    out
}

/// Prints each line on standard error once per process (both the folder
/// and the config resolution report the same variables).
pub fn warn_once(ignored: &[Ignored]) {
    static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    if ignored.is_empty() {
        return;
    }
    let mut said = SAID
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for i in ignored {
        if said.contains(&i.var) {
            continue;
        }
        said.push(i.var.clone());
        eprintln!("{i}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn the_account_entry_of_a_uid() {
        let text = "\
            root:x:0:0:root:/root:/bin/bash\n\
            dana:x:1000:1000:Dana:/home/dana:/usr/bin/fish\n\
            odd:x:7:7::relative:/bin/sh\n\
            noshell:x:8:8::/var/empty:\n";
        assert_eq!(
            account_in(text, 0),
            Some(Account {
                uid: 0,
                name: "root".into(),
                home: "/root".into(),
                shell: Some("/bin/bash".into()),
            })
        );
        assert_eq!(
            account_in(text, 1000).unwrap().home,
            Path::new("/home/dana")
        );
        // A home that is not absolute: no account.
        assert_eq!(account_in(text, 7), None);
        // No shell: none.
        assert_eq!(account_in(text, 8).unwrap().shell, None);
        assert_eq!(account_in(text, 42), None);
        // The first entry wins.
        let twice = "root:x:0:0::/root:/bin/sh\ntoor:x:0:0::/home/toor:/bin/sh\n";
        assert_eq!(account_in(twice, 0).unwrap().home, Path::new("/root"));
    }

    #[test]
    fn a_root_process_sees_its_own_home_and_no_folder_variable() {
        let var = config_override_var();
        let outer = env(&[
            ("HOME", "/home/dana"),
            ("XDG_CONFIG_HOME", "/home/dana/.config"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("XDG_CONFIG_DIRS", "/home/dana/xdg"),
            (&var, "/home/dana/evil.toml"),
            ("PATH", "/usr/bin"),
        ]);
        let home = Path::new("/root");
        let e = root_env(&outer, Some(home));
        assert_eq!(e("HOME"), Some(OsString::from("/root")));
        for k in ROOT_IGNORES {
            assert_eq!(e(k), None, "{k}");
        }
        assert_eq!(e(&var), None);
        assert_eq!(e("PATH"), Some(OsString::from("/usr/bin")));
        let none = root_env(&outer, None);
        assert_eq!(none("HOME"), None);
    }

    // Unix only: the check is of a program running as root, which Windows
    // has not (`AppDirs::resolve_on` and `platform_sources_on` never make
    // it there), and the places it names are joined the way the system
    // joins folders, so `/root/.config` is `/root\.config` on Windows.
    #[cfg(unix)]
    #[test]
    fn each_variable_naming_another_place_is_reported_once_with_what_is_used() {
        let dir = crabitty_brand::DIR_NAME;
        let var = config_override_var();
        let outer = env(&[
            ("HOME", "/home/dana"),
            ("XDG_CONFIG_HOME", "/home/dana/.config"),
            ("XDG_DATA_HOME", "/home/dana/.local/share"),
            ("XDG_STATE_HOME", "/root/.local/state"),
            ("XDG_CACHE_HOME", ""),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("XDG_CONFIG_DIRS", "/etc/xdg:/home/dana/xdg"),
            (&var, "/home/dana/evil.toml"),
        ]);
        let got = root_ignored(
            &outer,
            Some(Path::new("/root")),
            Some(Path::new(ROOT_RUNTIME)),
        );
        let vars: Vec<&str> = got.iter().map(|i| i.var.as_str()).collect();
        // The state variable names the place used; the cache variable is
        // empty (unset); the system list starts with the base used.
        assert_eq!(
            vars,
            [
                "HOME",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_RUNTIME_DIR",
                var.as_str()
            ]
        );
        assert_eq!(
            got[1].to_string(),
            "XDG_CONFIG_HOME is set to /home/dana/.config, which a program running as root does not use; it uses /root/.config."
        );
        assert_eq!(
            got[3].to_string(),
            "XDG_RUNTIME_DIR is set to /run/user/1000, which a program running as root does not use; it uses /run/user/0."
        );
        assert_eq!(
            got[4].used,
            Used::Path(Path::new("/root/.config").join(dir).join("config.toml"))
        );
        // Without a usable runtime folder the socket's place is said.
        let got = root_ignored(&outer, Some(Path::new("/root")), None);
        let rt = got.iter().find(|i| i.var == "XDG_RUNTIME_DIR").unwrap();
        assert_eq!(
            rt.to_string(),
            format!(
                "XDG_RUNTIME_DIR is set to /run/user/1000, which a program running as root does not use; it keeps its socket in the state folder /root/.local/state/{dir}."
            )
        );
        // Another system list.
        let got = root_ignored(
            &env(&[("XDG_CONFIG_DIRS", "/opt/xdg")]),
            Some(Path::new("/root")),
            None,
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].used, Used::Path(PathBuf::from("/etc/xdg")));
        // Nothing set, or everything naming the places used: no line.
        assert!(root_ignored(&env(&[]), Some(Path::new("/root")), None).is_empty());
        assert!(
            root_ignored(
                &env(&[
                    ("HOME", "/root"),
                    ("XDG_CONFIG_HOME", "/root/.config"),
                    ("XDG_RUNTIME_DIR", ROOT_RUNTIME),
                    ("XDG_CONFIG_DIRS", "/etc/xdg"),
                ]),
                Some(Path::new("/root")),
                Some(Path::new(ROOT_RUNTIME))
            )
            .is_empty()
        );
    }

    #[test]
    fn a_shown_value_has_no_control_characters_and_is_cut() {
        let long = format!("/home/\u{1b}[31mdana{}", "x".repeat(400));
        let i = Ignored {
            var: "HOME".into(),
            value: long.into(),
            used: Used::Path("/root".into()),
        };
        let s = i.to_string();
        assert!(!s.contains('\u{1b}'), "{s}");
        assert!(s.contains("/home/[31mdanaxxx"), "{s}");
        assert!(s.contains("x…, which"), "{s}");
        assert!(s.len() < 320, "{}", s.len());
    }
}
