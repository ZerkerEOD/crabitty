//! Profiles: detected shells, resolution into a pane's configuration, and
//! their palette entries (`docs/specs/daily-driver.md` section 8).
//!
//! Detection never runs before the first frame. It runs on a background
//! thread after the first frame ([`detect`]), and its result is cached
//! next to the startup cache ([`store_cache`], [`load_cache`]) so menus are
//! complete at once on the next start. The default profile needs no
//! detection: it is `[shell]`, or a user profile, or a detected id resolved
//! from the cache, falling back to `[shell]` ([`resolve_default`]).
//!
//! Detected profiles become [`Profile`]s with stable ids (`auto:...`), so
//! they resolve exactly like user profiles; `profile_detection.hidden`
//! removes detected ids. The `auto:` prefix belongs to detection: the
//! config validator refuses user profile names that start with it, and
//! this module never treats such a name as a user profile (so a user
//! profile can never replace a detected one; hide the detected id and add
//! a profile under another name instead).
//!
//! | Platform | Source | Id |
//! |---|---|---|
//! | Linux and other Unix | the login shell (the `/etc/passwd` entry of our uid, else `$SHELL`) first, then every executable in `/etc/shells` | `auto:shell:<path>` |
//! | Windows | PowerShell 7 | `auto:pwsh` |
//! | | Windows PowerShell | `auto:powershell` |
//! | | cmd (`%ComSpec%`) | `auto:cmd` |
//! | | Git Bash | `auto:git-bash` |
//! | | each WSL distribution (`wsl.exe --list --quiet`, 3 s timeout) | `auto:wsl:<name>` |
//!
//! Everything read here (files, program output, the cache) is untrusted:
//! parsers are bounded, names are checked, and nothing read is executed
//! except as the program of a profile the user picks.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crabitty_config::Config;
use crabitty_config::model::Profile;
use crabitty_config::profile::UnknownProfile;
use serde::{Deserialize, Serialize};

/// What kind of shell a profile runs (also picks the integration script).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ShellKind {
    /// bash (Linux, Git Bash on Windows).
    Bash,
    /// zsh.
    Zsh,
    /// fish.
    Fish,
    /// PowerShell 7 (`pwsh`).
    Pwsh,
    /// Windows PowerShell 5.1 (`powershell.exe`).
    WindowsPowerShell,
    /// nushell.
    Nu,
    /// cmd.exe.
    Cmd,
    /// A WSL distribution (`wsl.exe -d NAME`); the shell inside is unknown.
    Wsl,
    /// Anything else (`/bin/sh`, dash, ksh, tcsh, xonsh, ...).
    Other,
}

impl ShellKind {
    /// Classifies a program by its file name (without directories or
    /// `.exe`, case-insensitive on Windows).
    pub fn from_program(program: &str) -> Self {
        let base = program
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(program)
            .trim_start_matches('-');
        let lower = base.to_ascii_lowercase();
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        match stem {
            "bash" => Self::Bash,
            "zsh" => Self::Zsh,
            "fish" => Self::Fish,
            "pwsh" | "pwsh-preview" => Self::Pwsh,
            "powershell" => Self::WindowsPowerShell,
            "nu" => Self::Nu,
            "cmd" => Self::Cmd,
            "wsl" => Self::Wsl,
            _ => Self::Other,
        }
    }
}

/// One detected shell.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Detected {
    /// Stable id: `auto:<kind>` or `auto:<kind>:<detail>`, for example
    /// `auto:pwsh`, `auto:wsl:Ubuntu-24.04`, `auto:shell:/usr/bin/zsh`.
    pub id: String,
    /// Kind.
    pub kind: ShellKind,
    /// The profile it stands for (title, program, args).
    pub profile: Profile,
}

/// The prefix of detected ids.
pub const DETECTED_PREFIX: &str = "auto:";

/// Most detected profiles kept (a hostile `/etc/shells` or a huge WSL list
/// cannot flood menus).
pub const MAX_DETECTED: usize = 64;

/// Finds the shells installed for this user (spec section 8.3: Linux
/// `/etc/shells` and the login shell; Windows PowerShell 7, Windows
/// PowerShell, cmd, Git Bash and every WSL distribution). Blocking (on
/// Windows it runs `wsl.exe` with a 3 s timeout); call it on a background
/// thread after the first frame.
pub fn detect() -> Vec<Detected> {
    #[cfg(windows)]
    {
        let env = |k: &str| std::env::var_os(k);
        let exists = |p: &Path| std::fs::symlink_metadata(p).is_ok();
        let git = git_install_path_from_registry();
        let wsl = || wsl_list_output(WSL_LIST_TIMEOUT);
        detect_windows(&WindowsSources {
            env: &env,
            exists: &exists,
            git_install_path: git,
            wsl_list: &wsl,
        })
    }
    #[cfg(not(windows))]
    {
        let etc_shells = read_capped(Path::new("/etc/shells"));
        let login = login_shell();
        detect_unix(&UnixSources {
            etc_shells: etc_shells.as_deref(),
            login_shell: login,
            canonical: &|p| std::fs::canonicalize(p).ok(),
            is_executable: &is_executable,
        })
    }
}

// ---------------------------------------------------------------- Unix

/// What [`detect_unix`] reads, passed in so it is testable anywhere.
pub struct UnixSources<'a> {
    /// The text of `/etc/shells`, if readable.
    pub etc_shells: Option<&'a str>,
    /// The login shell (`/etc/passwd` of our uid, else `$SHELL`).
    pub login_shell: Option<String>,
    /// `realpath`.
    pub canonical: &'a dyn Fn(&Path) -> Option<PathBuf>,
    /// An existing executable file.
    pub is_executable: &'a dyn Fn(&Path) -> bool,
}

/// Programs listed in `/etc/shells` that are not interactive shells:
/// `nologin` and `false` (spec 8.3), and `git-shell` and
/// `systemd-home-fallback-shell`, which only serve restricted logins (our
/// choice).
const NOT_SHELLS: &[&str] = &[
    "nologin",
    "false",
    "git-shell",
    "systemd-home-fallback-shell",
];

/// The absolute paths in an `/etc/shells` text (shells(5): one path per
/// line, `#` comments). Bounded: at most 256 entries of at most 4096
/// bytes, no control characters.
pub fn parse_etc_shells(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| l.starts_with('/') && l.len() <= 4096)
        .filter(|l| !l.chars().any(char::is_control) && !l.contains(char::is_whitespace))
        .take(256)
        .map(str::to_owned)
        .collect()
}

/// The shell field of the `/etc/passwd` line whose uid is `uid`
/// (passwd(5): `name:password:uid:gid:gecos:home:shell`). The line parser
/// is the one the account lookup of session sharing uses.
pub fn passwd_shell(text: &str, uid: u32) -> Option<String> {
    text.lines().find_map(|line| {
        let l = crabitty_config::sharing::passwd_line(line)?;
        (l.uid == uid)
            .then(|| l.shell.trim().to_owned())
            .filter(|s| s.starts_with('/') && !s.chars().any(char::is_control))
    })
}

/// Detected shells from Unix sources: the login shell first, then
/// `/etc/shells` in file order; executable files only; duplicates (same
/// canonical program and same file name, so `/bin/bash` and
/// `/usr/bin/bash` are one, but `sh` linked to bash stays separate) and
/// non-shells removed.
pub fn detect_unix(src: &UnixSources<'_>) -> Vec<Detected> {
    let mut candidates: Vec<String> = Vec::new();
    candidates.extend(src.login_shell.iter().cloned());
    if let Some(text) = src.etc_shells {
        candidates.extend(parse_etc_shells(text));
    }
    let mut seen: Vec<(PathBuf, String)> = Vec::new();
    let mut out: Vec<Detected> = Vec::new();
    for path in candidates {
        let p = Path::new(&path);
        let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if NOT_SHELLS.contains(&name.as_str()) || !(src.is_executable)(p) {
            continue;
        }
        let key = (
            (src.canonical)(p).unwrap_or_else(|| p.to_path_buf()),
            name.clone(),
        );
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(Detected {
            id: format!("{DETECTED_PREFIX}shell:{path}"),
            kind: ShellKind::from_program(&path),
            profile: Profile {
                title: Some(name),
                program: Some(path.clone()),
                ..Profile::default()
            },
        });
        if out.len() >= MAX_DETECTED {
            break;
        }
    }
    // Two shells of the same name in different places: show the path.
    let titles: Vec<Option<String>> = out.iter().map(|d| d.profile.title.clone()).collect();
    for d in &mut out {
        if titles.iter().filter(|t| **t == d.profile.title).count() > 1 {
            d.profile.title = d.profile.program.clone();
        }
    }
    out
}

#[cfg(not(windows))]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The login shell: the `/etc/passwd` entry of our uid, else `$SHELL`.
/// Our uid is the owner of `/proc/self` (Linux), which needs no `unsafe`;
/// accounts that exist only in NSS services other than files fall back to
/// `$SHELL` (spec 8.3 names `getpwuid_r`, which needs `unsafe` or a new
/// dependency).
#[cfg(not(any(windows, target_os = "macos")))]
fn login_shell() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let from_passwd = std::fs::metadata("/proc/self").ok().and_then(|m| {
        let text = read_capped(Path::new("/etc/passwd"))?;
        passwd_shell(&text, m.uid())
    });
    from_passwd.or_else(|| {
        std::env::var("SHELL")
            .ok()
            .filter(|s| s.starts_with('/') && !s.chars().any(char::is_control))
    })
}

/// The login shell on macOS, whose ordinary accounts are not in
/// `/etc/passwd`: the account database's entry of our uid
/// (`getpwuid_r` in the pty crate, which asks Directory Services), else
/// `$SHELL`. Not run on a Mac yet.
#[cfg(target_os = "macos")]
fn login_shell() -> Option<String> {
    let from_database = crate::elevation::own_uid()
        .and_then(crabitty_pty::process::account_shell)
        .and_then(|s| s.into_string().ok());
    from_database.or_else(|| {
        std::env::var("SHELL")
            .ok()
            .filter(|s| s.starts_with('/') && !s.chars().any(char::is_control))
    })
}

/// Reads a small text file (at most 1 MiB).
#[cfg_attr(windows, allow(dead_code))]
fn read_capped(path: &Path) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    let mut s = String::new();
    f.take(1 << 20).read_to_string(&mut s).ok()?;
    Some(s)
}

// ---------------------------------------------------------------- Windows

/// What [`detect_windows`] reads, passed in so it is testable anywhere.
pub struct WindowsSources<'a> {
    /// The environment.
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// Whether a path exists (the Store alias of `pwsh.exe` is a reparse
    /// point, so this is not "is a regular file").
    pub exists: &'a dyn Fn(&Path) -> bool,
    /// Git for Windows' `InstallPath` from the registry, if known.
    pub git_install_path: Option<PathBuf>,
    /// The raw output of `wsl.exe --list --quiet`, or `None` (not
    /// installed, failed, timed out). Called once.
    pub wsl_list: &'a dyn Fn() -> Option<Vec<u8>>,
}

/// `wsl.exe` listing timeout (spec 8.3).
pub const WSL_LIST_TIMEOUT: Duration = Duration::from_secs(3);

/// Detected shells from Windows sources, in menu order: PowerShell 7,
/// Windows PowerShell, cmd, Git Bash, then each WSL distribution.
pub fn detect_windows(src: &WindowsSources<'_>) -> Vec<Detected> {
    let var = |k: &str| (src.env)(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let mut out = Vec::new();
    let mut push = |id: &str, kind: ShellKind, title: &str, program: PathBuf, args: Vec<String>| {
        out.push(Detected {
            id: format!("{DETECTED_PREFIX}{id}"),
            kind,
            profile: Profile {
                title: Some(title.to_owned()),
                program: Some(program.to_string_lossy().into_owned()),
                args: (!args.is_empty()).then_some(args),
                ..Profile::default()
            },
        });
    };

    // PowerShell 7: PATH, then the default install, then the Store alias.
    let on_path = (src.env)("PATH").and_then(|path| {
        path.to_string_lossy()
            .split(';')
            .map(|d| d.trim().trim_matches('"'))
            .filter(|d| !d.is_empty())
            .map(|d| PathBuf::from(d).join("pwsh.exe"))
            .find(|p| (src.exists)(p))
    });
    let pwsh = on_path
        .or_else(|| {
            var("ProgramFiles")
                .map(|p| p.join("PowerShell").join("7").join("pwsh.exe"))
                .filter(|p| (src.exists)(p))
        })
        .or_else(|| {
            var("LOCALAPPDATA")
                .map(|p| p.join("Microsoft").join("WindowsApps").join("pwsh.exe"))
                .filter(|p| (src.exists)(p))
        });
    if let Some(p) = pwsh {
        push("pwsh", ShellKind::Pwsh, "PowerShell", p, Vec::new());
    }
    let system_root = var("SystemRoot").or_else(|| var("windir"));
    if let Some(p) = system_root
        .as_ref()
        .map(|r| {
            r.join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        })
        .filter(|p| (src.exists)(p))
    {
        push(
            "powershell",
            ShellKind::WindowsPowerShell,
            "Windows PowerShell",
            p,
            Vec::new(),
        );
    }
    if let Some(p) = var("ComSpec").filter(|p| (src.exists)(p)) {
        push("cmd", ShellKind::Cmd, "Command Prompt", p, Vec::new());
    }
    let git = src
        .git_install_path
        .clone()
        .or_else(|| var("ProgramFiles").map(|p| p.join("Git")))
        .map(|p| p.join("bin").join("bash.exe"))
        .filter(|p| (src.exists)(p));
    if let Some(p) = git {
        push(
            "git-bash",
            ShellKind::Bash,
            "Git Bash",
            p,
            vec!["--login".into(), "-i".into()],
        );
    }
    // WSL (Microsoft Learn, "Basic commands for WSL": `wsl --list --quiet`
    // lists names only; `wsl -d <name> --cd ~` starts one in its home).
    let wsl_exe = system_root
        .map(|r| r.join("System32").join("wsl.exe"))
        .filter(|p| (src.exists)(p));
    if let Some(wsl_exe) = wsl_exe
        && let Some(bytes) = (src.wsl_list)()
    {
        let wslenv = wslenv_with_ours((src.env)("WSLENV"));
        for name in parse_wsl_list(&bytes) {
            out.push(Detected {
                id: format!("{DETECTED_PREFIX}wsl:{name}"),
                kind: ShellKind::Wsl,
                profile: Profile {
                    title: Some(name.clone()),
                    program: Some(wsl_exe.to_string_lossy().into_owned()),
                    args: Some(vec!["-d".into(), name, "--cd".into(), "~".into()]),
                    env: Some([("WSLENV".to_owned(), wslenv.clone())].into()),
                    ..Profile::default()
                },
            });
        }
    }
    out.truncate(MAX_DETECTED);
    out
}

/// The variables a WSL profile shares with the distribution (spec 8.3;
/// Microsoft Learn, "Share environment variables between WSL and
/// Windows"): appended to the user's `WSLENV`, without duplicates.
pub const WSLENV_SHARED: &[&str] = &["TERM", "COLORTERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION"];

fn wslenv_with_ours(existing: Option<OsString>) -> String {
    let existing = existing
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut parts: Vec<String> = existing
        .split(':')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    for v in WSLENV_SHARED {
        // An entry may carry flags (`NAME/u`); compare the name.
        if !parts.iter().any(|p| p.split('/').next() == Some(v)) {
            parts.push((*v).to_owned());
        }
    }
    parts.join(":")
}

/// The distribution names in `wsl.exe --list --quiet` output: UTF-16LE
/// (with or without a byte-order mark), or UTF-8 when `WSL_UTF8=1` is set.
/// Lines are trimmed; names that are not 1 to 64 characters of letters,
/// digits, `.`, `_` and `-` are dropped (they become a program argument
/// and a menu title). At most [`MAX_DETECTED`] names.
pub fn parse_wsl_list(bytes: &[u8]) -> Vec<String> {
    let bytes = &bytes[..bytes.len().min(64 * 1024)];
    let utf16 = bytes.starts_with(&[0xff, 0xfe])
        || (bytes.len() >= 2
            && bytes.len().is_multiple_of(2)
            && bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count() * 2 >= bytes.len() / 2);
    let text = if utf16 {
        let (pairs, _) = bytes.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|c| u16::from_le_bytes(*c)).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    let mut out: Vec<String> = Vec::new();
    for line in text.split(['\r', '\n']) {
        let name = line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == '\0');
        if is_wsl_name(name) && !out.iter().any(|n| n == name) {
            out.push(name.to_owned());
            if out.len() >= MAX_DETECTED {
                break;
            }
        }
    }
    out
}

/// A WSL distribution name we accept.
pub fn is_wsl_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Runs `wsl.exe --list --quiet` and returns its standard output, or
/// `None` when WSL is not installed, the command fails, or it takes longer
/// than `timeout` (the process is then killed). Windows only; elsewhere
/// `None`.
///
/// Unverified (spec 23, WP-P): whether listing ever starts the WSL virtual
/// machine. This is the only place that runs it, so a different method can
/// replace it here.
pub fn wsl_list_output(timeout: Duration) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window flashes up.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let root = std::env::var_os("SystemRoot").map(PathBuf::from)?;
        let exe = root.join("System32").join("wsl.exe");
        if !exe.is_file() {
            return None;
        }
        let mut child = std::process::Command::new(exe)
            .args(["--list", "--quiet"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .ok()?;
        let mut stdout = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = (&mut stdout).take(64 * 1024).read_to_end(&mut buf);
            buf
        });
        let end = std::time::Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let out = reader.join().ok()?;
                    return status.success().then_some(out);
                }
                Ok(None) if std::time::Instant::now() < end => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = timeout;
        None
    }
}

/// Git for Windows' `InstallPath` (`HKLM` or `HKCU`
/// `\SOFTWARE\GitForWindows`). Not read yet: the core has no registry
/// binding (it needs the `Win32_System_Registry` feature of `windows-sys`,
/// a manifest change); detection falls back to `%ProgramFiles%\Git`.
#[cfg(windows)]
fn git_install_path_from_registry() -> Option<PathBuf> {
    None
}

// ---------------------------------------------------------------- resolution

/// The detected profiles a configuration offers: none when
/// `profile_detection.enabled` is off; ids in `profile_detection.hidden`
/// removed. Plugin profiles (`<plugin-id>/<name>`, plugins spec 9.4) come
/// in the same list and are offered whether detection is on or not; hiding
/// applies to them too.
pub fn offered<'a>(config: &Config, detected: &'a [Detected]) -> Vec<&'a Detected> {
    detected
        .iter()
        .filter(|d| config.profile_detection.enabled || !d.id.starts_with(DETECTED_PREFIX))
        .filter(|d| !config.profile_detection.hidden.contains(&d.id))
        .collect()
}

/// A plugin's profile as a profile entry (plugins spec 9.4): argv replaces
/// `shell.program`/`args`, env merges, the theme applies. `None` for an id
/// that is not `<plugin-id>/<name>` (1 to 200 bytes, no control
/// characters, not the detected prefix) or an empty argv.
pub fn from_plugin(p: &crate::plugins::ProfileContribution) -> Option<Detected> {
    let (plugin, name) = p.id.split_once('/')?;
    let ok = !plugin.is_empty()
        && !name.is_empty()
        && p.id.len() <= 200
        && !p.id.starts_with(DETECTED_PREFIX)
        && !p.id.chars().any(char::is_control);
    let program = p.argv.first().filter(|_| ok)?.clone();
    Some(Detected {
        id: p.id.clone(),
        kind: ShellKind::from_program(&program),
        profile: Profile {
            title: Some(p.title.clone()),
            args: Some(p.argv[1..].to_vec()),
            program: Some(program),
            working_directory: p.cwd.clone(),
            env: (!p.env.is_empty()).then(|| p.env.iter().cloned().collect()),
            theme: p
                .theme
                .clone()
                .map(crabitty_config::model::ThemeSetting::Name),
            // No shell integration is injected into a plugin's program
            // (it names the program itself, `ssh -- host`).
            shell_integration: Some(false),
            ..Profile::default()
        },
    })
}

/// Whether `name` is a user profile of `config`. A name with the detected
/// prefix never is (the validator refuses it; a `Config` built in code is
/// held to the same rule).
fn is_user_profile(config: &Config, name: &str) -> bool {
    !name.starts_with(DETECTED_PREFIX) && config.profile.contains_key(name)
}

/// `config` with the profile `name` applied: a user profile of that name,
/// else an offered detected profile with that id.
pub fn resolve(
    config: &Config,
    name: &str,
    detected: &[Detected],
) -> Result<Config, UnknownProfile> {
    if is_user_profile(config, name) {
        return crabitty_config::profile::resolve(config, name);
    }
    offered(config, detected)
        .into_iter()
        .find(|d| d.id == name)
        .map(|d| crabitty_config::profile::apply(config, &d.profile))
        .ok_or_else(|| UnknownProfile(name.to_owned()))
}

/// The configuration of a new tab or window with no profile named:
/// `default_profile` when it resolves, else `config` itself (`[shell]`).
/// An unknown `default_profile` (a detected id not in the cache yet, a
/// typo) falls back silently; the caller may show a banner.
pub fn resolve_default(config: &Config, detected: &[Detected]) -> Config {
    config
        .default_profile
        .as_deref()
        .and_then(|name| resolve(config, name, detected).ok())
        .unwrap_or_else(|| config.clone())
}

/// The configuration of a new pane (daily-driver spec 8): `profile` when
/// named (a user profile, else an offered detected id; an unknown name is
/// an error the caller reports), else `default_profile` when it resolves,
/// else `config` itself. A user profile's `theme` is resolved into its
/// colours against `sources` (`crabitty_config::profile::resolve_in`).
/// Returns the profile in force with the configuration.
pub fn pane_config(
    config: &Config,
    profile: Option<&str>,
    detected: &[Detected],
    sources: Option<&crabitty_config::Sources>,
) -> Result<(Option<String>, Config), UnknownProfile> {
    let resolve_one = |name: &str| {
        if is_user_profile(config, name) {
            crabitty_config::profile::resolve_in(config, name, sources)
        } else {
            resolve(config, name, detected)
        }
    };
    match profile {
        Some(name) => resolve_one(name).map(|c| (Some(name.to_owned()), c)),
        None => Ok(config
            .default_profile
            .as_deref()
            .and_then(|name| resolve_one(name).ok().map(|c| (Some(name.to_owned()), c)))
            .unwrap_or_else(|| (None, config.clone()))),
    }
}

/// A window's configuration when its first pane runs `profile`: `config`
/// with that profile's `font_family`, `font_size` and `opacity` laid over
/// it (`crabitty_config::profile::apply`). The rest stays `config`'s:
/// the shell keys, the scrollback and shell integration belong to each
/// pane's start, the theme to each pane's colours, and the cursor shape to
/// each pane's drawing ([`cursor_shape_of`]); the window's other panes and
/// its new tabs start from `config` as before. Only user profiles set these
/// keys (detected and plugin profiles never do), so a detected id, an
/// unknown name or none gives `config` itself. The window builds it at
/// creation and again from every reloaded `config`.
pub fn window_config(config: &Config, profile: Option<&str>) -> Config {
    let Some(p) = profile
        .filter(|name| is_user_profile(config, name))
        .and_then(|name| config.profile.get(name))
    else {
        return config.clone();
    };
    let look = Profile {
        font_family: p.font_family.clone(),
        font_size: p.font_size,
        opacity: p.opacity,
        ..Profile::default()
    };
    crabitty_config::profile::apply(config, &look)
}

/// The cursor shape a pane of `profile` draws while its program has not
/// chosen one: the user profile's `cursor_shape`, `None` when it names
/// none, for a detected id and without a profile (the window's
/// `cursor.shape` applies then).
pub fn cursor_shape_of(
    config: &Config,
    profile: Option<&str>,
) -> Option<crabitty_config::model::CursorShape> {
    profile
        .filter(|name| is_user_profile(config, name))
        .and_then(|name| config.profile.get(name))
        .and_then(|p| p.cursor_shape)
}

/// Whether `name` names a profile `config` offers (a user profile, or a
/// detected id in `detected` that is not hidden).
pub fn exists(config: &Config, name: &str, detected: &[Detected]) -> bool {
    is_user_profile(config, name) || offered(config, detected).iter().any(|d| d.id == name)
}

/// Whether resolving `name` may need the detection cache: it is not a user
/// profile but has the detected prefix. Start-up reads the cache only
/// then (spec 19.1).
pub fn needs_detected(config: &Config, name: &str) -> bool {
    !is_user_profile(config, name) && name.starts_with(DETECTED_PREFIX)
}

/// Whether a pane of `profile` with `config` runs WSL (a detected
/// `auto:wsl:` id, or a program named `wsl`): an inherited directory is
/// never passed into it (spec 3.6).
pub fn is_wsl(profile: Option<&str>, config: &Config) -> bool {
    profile.is_some_and(|p| p.starts_with("auto:wsl:"))
        || config
            .shell
            .program
            .as_deref()
            .is_some_and(|p| ShellKind::from_program(p) == ShellKind::Wsl)
}

/// One profile as menus and the palette show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileEntry {
    /// The name to resolve (`new_tab:<id>`): the table name or the
    /// detected id.
    pub id: String,
    /// Shown text: the profile's `title`, else its id.
    pub title: String,
    /// The program, for palette keywords (empty for `[shell]`'s).
    pub program: String,
    /// Kind of the program.
    pub kind: ShellKind,
    /// Detected (not a user table).
    pub detected: bool,
    /// Not shown in menus or the palette (`hidden = true`).
    pub hidden: bool,
}

/// Every profile in menu order: user profiles (by name), then the offered
/// detected ones (in detection order).
pub fn entries(config: &Config, detected: &[Detected]) -> Vec<ProfileEntry> {
    let entry = |id: &str, p: &Profile, detected: bool| {
        let program = p.program.clone().unwrap_or_default();
        ProfileEntry {
            id: id.to_owned(),
            title: p.title.clone().unwrap_or_else(|| id.to_owned()),
            kind: ShellKind::from_program(&program),
            program,
            detected,
            hidden: p.hidden,
        }
    };
    let mut out: Vec<ProfileEntry> = config
        .profile
        .iter()
        .filter(|(name, _)| is_user_profile(config, name))
        .map(|(name, p)| entry(name, p, false))
        .collect();
    out.extend(
        offered(config, detected)
            .into_iter()
            .map(|d| entry(&d.id, &d.profile, true)),
    );
    out
}

/// The palette's dynamic `new_tab:<id>` entries for the visible profiles
/// (spec 6.4), for
/// [`ActionRegistry::set_dynamic`](crate::action::ActionRegistry::set_dynamic)
/// together with the theme entries. Profiles whose id cannot be an action
/// argument are left out.
pub fn palette_entries(entries: &[ProfileEntry]) -> Vec<crate::action::Entry> {
    entries
        .iter()
        .filter(|e| !e.hidden)
        .filter_map(|e| {
            let action = crabitty_config::ActionRef::parse(&format!("new_tab:{}", e.id)).ok()?;
            Some(crate::action::Entry {
                action,
                title: format!("New tab: {}", e.title).into(),
                keywords: e.program.clone().into(),
                category: crate::action::Category::Tab,
                chord: None,
            })
        })
        .collect()
}

// ---------------------------------------------------------------- cache

/// The detection cache's file name, next to the startup cache.
pub const CACHE_FILE_NAME: &str = "profiles-v1.bin";

/// First 8 bytes of the detection cache.
pub const CACHE_MAGIC: [u8; 8] = *b"CRBTPD01";

/// Largest detection cache read.
pub const MAX_CACHE_BYTES: u64 = 1 << 20;

#[derive(Serialize, Deserialize)]
struct CacheFile {
    app_version: String,
    fingerprint: u64,
    detected: Vec<Detected>,
}

/// `<cache dir>/<DIR_NAME>/profiles-v1.bin` (next to
/// [`crate::cache::default_path`]).
pub fn cache_path() -> Option<PathBuf> {
    crate::cache::default_path().map(|p| p.with_file_name(CACHE_FILE_NAME))
}

/// A fingerprint of detection's cheap inputs: the paths, sizes and
/// modification times of `/etc/shells` and `/etc/passwd` and `$SHELL` on
/// Unix; the environment variables that locate the shells on Windows. WSL
/// distributions cannot be fingerprinted cheaply, so detection runs again
/// after every first frame and replaces the cached list when it differs.
pub fn inputs_fingerprint() -> u64 {
    let mut h = Fnv::new();
    if cfg!(windows) {
        for k in [
            "PATH",
            "ProgramFiles",
            "LOCALAPPDATA",
            "SystemRoot",
            "ComSpec",
            "WSLENV",
        ] {
            h.bytes(k.as_bytes());
            h.bytes(std::env::var_os(k).unwrap_or_default().as_encoded_bytes());
        }
    } else {
        for p in ["/etc/shells", "/etc/passwd"] {
            h.bytes(p.as_bytes());
            match std::fs::metadata(p) {
                Ok(m) => {
                    h.u64(m.len());
                    let t = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_nanos() as u64);
                    h.u64(t);
                }
                Err(_) => h.u64(u64::MAX),
            }
        }
        h.bytes(
            std::env::var_os("SHELL")
                .unwrap_or_default()
                .as_encoded_bytes(),
        );
    }
    h.0
}

/// Encodes a detection cache.
pub fn encode_cache(fingerprint: u64, detected: &[Detected]) -> Vec<u8> {
    let file = CacheFile {
        app_version: env!("CARGO_PKG_VERSION").to_owned(),
        fingerprint,
        detected: detected.to_vec(),
    };
    postcard::to_extend(&file, CACHE_MAGIC.to_vec()).unwrap_or_default()
}

/// Decodes and checks a detection cache; `None` on any problem (wrong
/// magic, version or fingerprint, trailing bytes, too many entries, an id
/// that is not `auto:...`, a profile the config validator rejects).
pub fn decode_cache(bytes: &[u8], fingerprint: u64) -> Option<Vec<Detected>> {
    if bytes.len() as u64 > MAX_CACHE_BYTES {
        return None;
    }
    let rest = bytes.strip_prefix(&CACHE_MAGIC)?;
    let (file, rest) = postcard::take_from_bytes::<CacheFile>(rest).ok()?;
    if !rest.is_empty()
        || file.app_version != env!("CARGO_PKG_VERSION")
        || file.fingerprint != fingerprint
        || file.detected.len() > MAX_DETECTED
    {
        return None;
    }
    for d in &file.detected {
        if !d.id.starts_with(DETECTED_PREFIX)
            || d.id.len() > 4096
            || d.id.chars().any(char::is_control)
        {
            return None;
        }
        let mut probe = Config::default();
        probe.profile.insert("cached".into(), d.profile.clone());
        crabitty_config::validate(&probe).ok()?;
    }
    Some(file.detected)
}

/// Reads the detection cache; `None` on any problem.
pub fn load_cache(path: &Path, fingerprint: u64) -> Option<Vec<Detected>> {
    let f = std::fs::File::open(path).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    f.take(MAX_CACHE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    decode_cache(&bytes, fingerprint)
}

/// Writes the detection cache atomically (temp file created exclusively,
/// then renamed).
pub fn store_cache(path: &Path, fingerprint: u64, detected: &[Detected]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("cache path has no directory"))?;
    std::fs::create_dir_all(dir)?;
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp{}", std::process::id()));
    let tmp = dir.join(tmp_name);
    let _ = std::fs::remove_file(&tmp);
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(&encode_cache(fingerprint, detected))?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// 64-bit FNV-1a.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.u64_raw(bytes.len() as u64);
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn u64_raw(&mut self, v: u64) {
        for b in v.to_le_bytes() {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn u64(&mut self, v: u64) {
        self.u64_raw(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_from_programs() {
        assert_eq!(ShellKind::from_program("/usr/bin/zsh"), ShellKind::Zsh);
        assert_eq!(ShellKind::from_program("-bash"), ShellKind::Bash);
        assert_eq!(
            ShellKind::from_program(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            ShellKind::Pwsh
        );
        assert_eq!(
            ShellKind::from_program("POWERSHELL.EXE"),
            ShellKind::WindowsPowerShell
        );
        assert_eq!(ShellKind::from_program("/bin/dash"), ShellKind::Other);
        assert_eq!(ShellKind::from_program("/usr/bin/nu"), ShellKind::Nu);
        assert_eq!(
            ShellKind::from_program(r"C:\Windows\System32\cmd.exe"),
            ShellKind::Cmd
        );
        assert_eq!(ShellKind::from_program("wsl.exe"), ShellKind::Wsl);
        assert_eq!(
            ShellKind::from_program(r"C:\Program Files\Git\bin\bash.exe"),
            ShellKind::Bash
        );
    }

    #[test]
    fn fnv_is_length_prefixed() {
        let mut a = Fnv::new();
        a.bytes(b"ab");
        a.bytes(b"c");
        let mut b = Fnv::new();
        b.bytes(b"a");
        b.bytes(b"bc");
        assert_ne!(a.0, b.0);
    }

    // Broken, this shows a window of a profile drawn with the global font
    // or opacity, a profile's shell or scrollback keys leaking into the
    // window's own configuration (and so into its other panes), or a
    // detected id taken for a user profile.
    #[test]
    fn a_window_takes_only_its_profiles_look() {
        use crabitty_config::model::CursorShape;
        let mut c = Config::default();
        c.profile.insert(
            "big".into(),
            Profile {
                program: Some("/bin/zsh".into()),
                scrollback_lines: Some(5.into()),
                font_family: Some(vec!["Iosevka".into()]),
                font_size: Some(20.0),
                opacity: Some(0.8),
                cursor_shape: Some(CursorShape::Bar),
                ..Profile::default()
            },
        );
        let w = window_config(&c, Some("big"));
        assert_eq!(w.font.family, ["Iosevka"]);
        assert_eq!(w.font.size, 20.0);
        assert_eq!(w.window.opacity, 0.8);
        // Everything else is the global configuration's.
        assert_eq!(w.shell, c.shell);
        assert_eq!(w.scrollback, c.scrollback);
        assert_eq!(w.cursor, c.cursor);
        let mut back = w.clone();
        back.font = c.font.clone();
        back.window = c.window.clone();
        assert_eq!(back, c, "only the font and the window's opacity differ");
        // No profile, an unknown one, a detected id: the configuration.
        assert_eq!(window_config(&c, None), c);
        assert_eq!(window_config(&c, Some("nope")), c);
        assert_eq!(window_config(&c, Some("auto:shell:/bin/sh")), c);
        // The cursor shape is the pane's.
        assert_eq!(cursor_shape_of(&c, Some("big")), Some(CursorShape::Bar));
        assert_eq!(cursor_shape_of(&c, None), None);
        assert_eq!(cursor_shape_of(&c, Some("nope")), None);
        c.profile.get_mut("big").unwrap().cursor_shape = None;
        assert_eq!(cursor_shape_of(&c, Some("big")), None);
    }
}
