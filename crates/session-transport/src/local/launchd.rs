//! macOS: starting the background session service through launchd, the
//! counterpart of Linux's systemd user manager (`systemd.rs`), tried
//! before the detached spawn. A service that launchd starts is launchd's
//! child: it does not end with the window or command that asked for it,
//! is in no process group of theirs, and has no terminal.
//!
//! Two ways, in the order of Linux's two:
//!
//! - **The installed agent** ([`agent_label`], `~/Library/LaunchAgents/`
//!   or `/Library/LaunchAgents/`, put there by the install; launchd reads
//!   it at login but never starts it then, as `RunAtLoad` is false: the
//!   counterpart of the Linux unit installed but not enabled). It runs
//!   `<session> daemon --foreground` in
//!   launchd's environment, which knows nothing of the starter's folder
//!   variables, so it is used only where the starter's folders are the
//!   defaults of its home: no socket variable, no `XDG_*` folder variable,
//!   no configuration variable, and the endpoint the one under the state
//!   folder of `HOME`.
//! - **A job of its own** for every other default endpoint: a property
//!   list written into the endpoint's own private folder, with a label
//!   made from the endpoint's path ([`transient_agent_label`], never the
//!   agent's), the starter's folder variables and the variables of this
//!   program (`<P>_*`) in its environment, so the service binds exactly
//!   the endpoint the starter waits on.
//!
//! An endpoint named by the socket variable (tests, overrides) never uses
//! launchd, as on Linux, and neither does a starter whose values cannot be
//! written into a property list (a value that is not UTF-8 or holds a
//! control character). Neither does root: it has no login session of its
//! own, and its daemon starts detached (`setsid`).
//!
//! Both property lists set `AbandonProcessGroup`: when the job's main
//! process ends (after a live upgrade handed everything to its successor),
//! launchd leaves the rest of its process group alone. The successor and
//! the panes' programs leave that group with `setsid` anyway; the key
//! covers the moment before.
//!
//! The calls (`launchctl(1)`, the subcommands of macOS 10.10 and later):
//! `bootstrap <domain> <file>` loads the job, `kickstart <domain>/<label>`
//! starts it; a job of its own is first unloaded with `bootout
//! <domain>/<label>` (it may be loaded from an earlier start with an older
//! file). The domain is the account's login session `gui/<uid>`, else its
//! background domain `user/<uid>` (a login over SSH has no `gui` domain).
//! The exact answers of these calls on a given macOS are not assumed: a
//! call that fails moves on to the next way, and in the end to the
//! detached spawn. With `<P>_SESSIOND_START_DEBUG` set, each call and its
//! answer is written to standard error.
//!
//! launchd keeps a loaded job in its own memory until it is unloaded or
//! the login session ends; a job of its own stays loaded (not running)
//! after its service stopped, and the next start of the same endpoint
//! replaces it. Nothing is written outside the endpoint's folder.
//!
//! Written and type-checked on Linux; the plan, the property list and the
//! calls are tested there as data. Starting through launchd has run only
//! where a macOS run of the workflow says so.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
use crate::Started;

/// Where `launchctl` is (every macOS).
pub(crate) const LAUNCHCTL: &str = "/bin/launchctl";

/// How long one `launchctl` call may take.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const CALL_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The installed agent's label: `<APP_ID>.<SESSION_SOCKET_NAME>`.
#[must_use]
pub fn agent_label() -> String {
    format!(
        "{}.{}",
        crabitty_brand::APP_ID,
        crabitty_brand::SESSION_SOCKET_NAME
    )
}

/// The installed agent's file name (`<label>.plist`).
#[must_use]
pub fn agent_file_name() -> String {
    format!("{}.plist", agent_label())
}

/// The label of the job of its own for the endpoint `path`: the agent's
/// label and a key of the path, so two endpoints never share one and no
/// such job is ever the installed agent.
#[must_use]
pub fn transient_agent_label(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    format!(
        "{}.{}",
        agent_label(),
        crabitty_ipc::display_key(path.as_os_str().as_bytes())
    )
}

/// The folder variables that make a starter's folders differ from the
/// defaults of its home (the installed agent knows none of them).
fn folder_variables() -> Vec<String> {
    let mut v: Vec<String> = [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_DIRS",
        "XDG_DATA_DIRS",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    v.push(crabitty_config::account::config_override_var());
    v
}

/// Variables a job of its own takes from the starter when they are set,
/// beside every variable of this program (`<P>_*`, the socket variable
/// excepted: an endpoint named by it never comes here).
const PASSED: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PATH",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_DIRS",
];

/// Which launchd start applies to an endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AgentPlan {
    /// No launchd start: the detached spawn only.
    Spawn,
    /// The installed agent's file.
    Installed(PathBuf),
    /// A job of its own.
    Transient,
}

/// Where the installed agent's file is looked for, in order: the
/// account's own `~/Library/LaunchAgents`, then the machine's
/// `/Library/LaunchAgents` (a package).
pub(crate) fn agent_files(home: Option<&Path>) -> Vec<PathBuf> {
    let name = agent_file_name();
    let mut out = Vec::new();
    if let Some(h) = home {
        out.push(h.join("Library").join("LaunchAgents").join(&name));
    }
    out.push(Path::new("/Library/LaunchAgents").join(name));
    out
}

/// The endpoint a service started with only `HOME` in its environment
/// binds (the installed agent's), on the machine `host`.
fn home_default_endpoint(home: &Path, host: &[u8]) -> Option<PathBuf> {
    let h = home.as_os_str().to_owned();
    let only_home = move |k: &str| (k == "HOME").then(|| h.clone());
    let dirs = crabitty_config::dirs::AppDirs::resolve(false, &only_home, None)?;
    Some(super::unix::endpoint_dir_for(&dirs, host).join(super::socket_file_name()))
}

/// The plan for the endpoint `path` with the starter's environment `env`,
/// the machine's name `host`, `exists` for files and the starter's `uid`
/// (root: the detached spawn).
pub(crate) fn plan(
    path: &Path,
    env: &dyn Fn(&str) -> Option<OsString>,
    host: &[u8],
    exists: &dyn Fn(&Path) -> bool,
    uid: u32,
) -> AgentPlan {
    let set = |k: &str| env(k).is_some_and(|v| !v.is_empty());
    if uid == 0 || set(&crate::Endpoint::env_var()) {
        return AgentPlan::Spawn;
    }
    let home = env("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let defaults = !folder_variables().iter().any(|k| set(k));
    if defaults
        && let Some(home) = &home
        && home_default_endpoint(home, host).as_deref() == Some(path)
        && let Some(file) = agent_files(Some(home)).into_iter().find(|f| exists(f))
    {
        return AgentPlan::Installed(file);
    }
    AgentPlan::Transient
}

/// A value as property-list text: the five XML characters escaped; `None`
/// for a value that is not UTF-8 or holds a control character (XML 1.0
/// cannot carry most of them, and none belongs in a path or a name).
pub(crate) fn plist_text(v: &std::ffi::OsStr) -> Option<String> {
    let s = v.to_str()?;
    if s.chars().any(char::is_control) {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    Some(out)
}

/// The environment a job of its own gets: [`PASSED`] and every `<P>_*`
/// variable but the socket's, in name order, each once. A variable whose
/// name ends in `_TOKEN` is left out (a pane's own token, when the starter
/// runs inside a pane): its value belongs in no file.
pub(crate) fn job_environment(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let prefix = format!("{}_", crabitty_brand::ENV_PREFIX);
    let socket = crate::Endpoint::env_var();
    let mut out: Vec<(OsString, OsString)> = vars
        .into_iter()
        .filter(|(k, _)| {
            k.to_str().is_some_and(|k| {
                PASSED.contains(&k)
                    || (k.starts_with(&prefix) && k != socket.as_str() && !k.ends_with("_TOKEN"))
            })
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

/// The property list of a job of its own: `label`, `<session_binary>
/// daemon --foreground` from `/`, not started at load, not restarted, its
/// process group left alone when it ends, with `env`. `None` when a value
/// cannot be written into it.
pub(crate) fn job_plist(
    label: &str,
    session_binary: &Path,
    env: &[(OsString, OsString)],
) -> Option<String> {
    let mut vars = String::new();
    for (k, v) in env {
        vars.push_str(&format!(
            "\t\t<key>{}</key>\n\t\t<string>{}</string>\n",
            plist_text(k)?,
            plist_text(v)?
        ));
    }
    Some(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{label}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{bin}</string>\n\
         \t\t<string>daemon</string>\n\
         \t\t<string>--foreground</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<false/>\n\
         \t<key>KeepAlive</key>\n\
         \t<false/>\n\
         \t<key>AbandonProcessGroup</key>\n\
         \t<true/>\n\
         \t<key>ProcessType</key>\n\
         \t<string>Interactive</string>\n\
         \t<key>WorkingDirectory</key>\n\
         \t<string>/</string>\n\
         \t<key>EnvironmentVariables</key>\n\
         \t<dict>\n\
         {vars}\
         \t</dict>\n\
         </dict>\n\
         </plist>\n",
        label = plist_text(std::ffi::OsStr::new(label))?,
        bin = plist_text(session_binary.as_os_str())?,
    ))
}

/// The domains a job is tried in, in order: the login session's, then
/// the account's background domain.
#[must_use]
pub fn domains(uid: u32) -> [String; 2] {
    [format!("gui/{uid}"), format!("user/{uid}")]
}

/// One `launchctl` call's arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Call(pub(crate) Vec<OsString>);

/// The calls of one try in `domain`: for a job of its own (`fresh`) an
/// unload first, whose failure (nothing loaded) is expected; then the
/// load, whose failure (loaded already) is not the end; then the start,
/// which decides.
pub(crate) fn calls(domain: &str, file: &Path, label: &str, fresh: bool) -> Vec<Call> {
    let os = |s: &str| OsString::from(s);
    let target = format!("{domain}/{label}");
    let mut v = Vec::new();
    if fresh {
        v.push(Call(vec![os("bootout"), os(&target)]));
    }
    v.push(Call(vec![
        os("bootstrap"),
        os(domain),
        file.as_os_str().to_owned(),
    ]));
    v.push(Call(vec![os("kickstart"), os(&target)]));
    v
}

/// Tries each domain: the calls of [`calls`] through `run` (whether the
/// last, the start, exited 0), then `up` waits for the service. The first
/// domain whose service answers wins.
pub(crate) fn start_order<T>(
    domains: &[String],
    file: &Path,
    label: &str,
    fresh: bool,
    run: &mut dyn FnMut(&Call) -> bool,
    up: &mut dyn FnMut() -> Option<T>,
) -> Option<T> {
    for d in domains {
        let mut started = false;
        for c in calls(d, file, label, fresh) {
            started = run(&c);
        }
        if started && let Some(t) = up() {
            return Some(t);
        }
    }
    None
}

/// The launchd start for the endpoint `path`, tried before the detached
/// spawn (`None`: nothing applied or nothing answered).
#[cfg(target_os = "macos")]
pub(super) fn start<T>(
    path: &Path,
    session_binary: &Path,
    up: &mut dyn FnMut() -> Option<T>,
) -> Option<(Started, T)> {
    use std::os::unix::fs::OpenOptionsExt as _;

    if !Path::new(LAUNCHCTL).is_file() {
        return None;
    }
    let env = |k: &str| std::env::var_os(k);
    let host = rustix::system::uname().nodename().to_bytes().to_vec();
    let uid = rustix::process::getuid().as_raw();
    let domains = domains(uid);
    let debug = std::env::var_os(format!(
        "{}_SESSIOND_START_DEBUG",
        crabitty_brand::ENV_PREFIX
    ))
    .is_some();
    let mut run = |c: &Call| run_call(c, debug);
    match plan(path, &env, &host, &|p| p.is_file(), uid) {
        AgentPlan::Spawn => None,
        AgentPlan::Installed(file) => {
            start_order(&domains, &file, &agent_label(), false, &mut run, up)
                .map(|t| (Started::Agent, t))
        }
        AgentPlan::Transient => {
            let label = transient_agent_label(path);
            let text = job_plist(
                &label,
                session_binary,
                &job_environment(std::env::vars_os()),
            )?;
            // Beside the socket, in the endpoint's private folder (made
            // and checked by the caller before this).
            let file = path.parent()?.join(format!("{label}.plist"));
            let _ = std::fs::remove_file(&file);
            let written = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&file)
                .and_then(|mut f| std::io::Write::write_all(&mut f, text.as_bytes()));
            if let Err(e) = written {
                if debug {
                    eprintln!("launchd: cannot write {}: {e}", file.display());
                }
                return None;
            }
            start_order(&domains, &file, &label, true, &mut run, up)
                .map(|t| (Started::TransientAgent, t))
        }
    }
}

/// Runs `launchctl` with the call's arguments, null standard input and
/// output, bounded by [`CALL_WAIT`]; whether it exited 0. With `debug`
/// the call, its status and what it said are written to standard error.
#[cfg(target_os = "macos")]
fn run_call(call: &Call, debug: bool) -> bool {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let Ok(mut child) = Command::new(LAUNCHCTL)
        .args(&call.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(if debug { Stdio::piped() } else { Stdio::null() })
        .current_dir("/")
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + CALL_WAIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    if debug {
        let mut said = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut said);
        }
        eprintln!(
            "launchd: launchctl {:?}: {:?}: {}",
            call.0,
            status,
            said.trim()
        );
    }
    status.is_some_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_labels_come_from_the_brand_and_a_job_of_its_own_is_never_the_agent() {
        assert_eq!(
            agent_label(),
            format!(
                "{}.{}",
                crabitty_brand::APP_ID,
                crabitty_brand::SESSION_SOCKET_NAME
            )
        );
        assert_eq!(agent_file_name(), format!("{}.plist", agent_label()));
        let a = transient_agent_label(Path::new("/tmp/a/run/x/sessiond.sock"));
        let b = transient_agent_label(Path::new("/tmp/b/run/x/sessiond.sock"));
        assert_ne!(a, b);
        assert_ne!(a, agent_label());
        assert!(a.starts_with(&format!("{}.", agent_label())));
        assert_eq!(
            a,
            transient_agent_label(Path::new("/tmp/a/run/x/sessiond.sock"))
        );
    }

    #[test]
    fn the_agent_only_for_the_default_folders_of_home_and_never_for_the_socket_variable() {
        let host = b"mac";
        let home = Path::new("/Users/u");
        let default = home_default_endpoint(home, host).unwrap();
        assert!(default.starts_with("/Users/u/.local/state"));
        let agent = home.join("Library/LaunchAgents").join(agent_file_name());
        let base = |k: &str| match k {
            "HOME" => Some(OsString::from("/Users/u")),
            "PATH" => Some(OsString::from("/usr/bin:/bin")),
            _ => None,
        };
        let installed = |p: &Path| p == agent;
        assert_eq!(
            plan(&default, &base, host, &installed, 501),
            AgentPlan::Installed(agent.clone())
        );
        // Installed for the machine: found there.
        let system = Path::new("/Library/LaunchAgents").join(agent_file_name());
        assert_eq!(
            plan(&default, &base, host, &|p: &Path| p == system, 501),
            AgentPlan::Installed(system.clone())
        );
        // Not installed: a job of its own.
        assert_eq!(
            plan(&default, &base, host, &|_| false, 501),
            AgentPlan::Transient
        );
        // A folder variable: the agent would bind elsewhere.
        for var in [
            "XDG_RUNTIME_DIR",
            "XDG_STATE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
        ] {
            let with = |k: &str| {
                if k == var {
                    Some(OsString::from("/tmp/elsewhere"))
                } else {
                    base(k)
                }
            };
            assert_eq!(
                plan(&default, &with, host, &installed, 501),
                AgentPlan::Transient
            );
        }
        let config = crabitty_config::account::config_override_var();
        let with_config = |k: &str| {
            if k == config {
                Some(OsString::from("/tmp/c.toml"))
            } else {
                base(k)
            }
        };
        assert_eq!(
            plan(&default, &with_config, host, &installed, 501),
            AgentPlan::Transient
        );
        // Another endpoint (another machine's name): never the agent.
        assert_eq!(
            plan(&default, &base, b"other", &installed, 501),
            AgentPlan::Transient
        );
        // The socket variable: never launchd, as on Linux.
        let socket = crate::Endpoint::env_var();
        let with_socket = |k: &str| {
            if k == socket {
                Some(OsString::from("/tmp/x/s.sock"))
            } else {
                base(k)
            }
        };
        assert_eq!(
            plan(&default, &with_socket, host, &installed, 501),
            AgentPlan::Spawn
        );
        // Root has no login session of its own: its daemon starts
        // detached, never as a job, installed agent or not.
        // Broken, this shows root's daemon handed to launchd.
        assert_eq!(plan(&default, &base, host, &installed, 0), AgentPlan::Spawn);
        assert_eq!(plan(&default, &base, host, &|_| false, 0), AgentPlan::Spawn);
        // An empty variable counts as unset.
        let empty = |k: &str| {
            if k == "XDG_RUNTIME_DIR" || k == socket {
                Some(OsString::new())
            } else {
                base(k)
            }
        };
        assert_eq!(
            plan(&default, &empty, host, &installed, 501),
            AgentPlan::Installed(agent)
        );
    }

    #[test]
    fn a_job_of_its_own_gets_the_folders_and_the_programs_variables_but_not_the_socket() {
        let p = crabitty_brand::ENV_PREFIX;
        let vars = [
            ("HOME", "/Users/u"),
            ("XDG_RUNTIME_DIR", "/tmp/r"),
            ("SECRET_TOKEN", "x"),
            ("DISPLAY", ":0"),
            ("PATH", "/usr/bin"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .into_iter()
        .chain([
            (
                OsString::from(format!("{p}_NO_KEYCHAIN")),
                OsString::from("1"),
            ),
            (
                OsString::from(format!("{p}_SESSIOND_SOCKET")),
                OsString::from("/tmp/s"),
            ),
        ]);
        let got: Vec<String> = job_environment(vars)
            .into_iter()
            .map(|(k, _)| k.into_string().unwrap())
            .collect();
        let mut want = vec![
            "HOME".to_owned(),
            "PATH".to_owned(),
            "XDG_RUNTIME_DIR".to_owned(),
            format!("{p}_NO_KEYCHAIN"),
        ];
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn the_property_list_runs_the_daemon_in_the_foreground_and_escapes_every_value() {
        let env = vec![
            (OsString::from("HOME"), OsString::from("/Users/a&b <c>")),
            (OsString::from("LANG"), OsString::from("en_GB.UTF-8")),
        ];
        let text = job_plist("lab.el", Path::new("/opt/x/lib/session"), &env).unwrap();
        assert!(text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
        assert!(text.contains("<key>Label</key>\n\t<string>lab.el</string>"));
        assert!(text.contains(
            "\t\t<string>/opt/x/lib/session</string>\n\t\t<string>daemon</string>\n\t\t<string>--foreground</string>\n"
        ));
        assert!(text.contains("<key>RunAtLoad</key>\n\t<false/>"));
        assert!(text.contains("<key>KeepAlive</key>\n\t<false/>"));
        assert!(text.contains("<key>AbandonProcessGroup</key>\n\t<true/>"));
        assert!(text.contains("<string>/Users/a&amp;b &lt;c&gt;</string>"));
        assert!(!text.contains("a&b"));
        assert_eq!(text.matches("<key>").count(), 10);
        // A value XML cannot hold: no property list, so no launchd start.
        let bad = vec![(OsString::from("HOME"), OsString::from("/a\x1b[31m"))];
        assert_eq!(job_plist("l", Path::new("/x"), &bad), None);
        assert_eq!(plist_text(OsStr::new("a\nb")), None);
        assert_eq!(
            plist_text(OsStr::new("'\"")).as_deref(),
            Some("&apos;&quot;")
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            assert_eq!(plist_text(OsStr::from_bytes(b"\xff")), None);
        }
    }

    #[test]
    fn the_launchctl_calls_are_exactly_these() {
        assert_eq!(domains(501), ["gui/501".to_owned(), "user/501".to_owned()]);
        let file = Path::new("/tmp/r/x/lab.plist");
        assert_eq!(
            calls("gui/501", file, "lab", true),
            [
                Call(os(&["bootout", "gui/501/lab"])),
                Call(os(&["bootstrap", "gui/501", "/tmp/r/x/lab.plist"])),
                Call(os(&["kickstart", "gui/501/lab"])),
            ]
        );
        // The installed agent is never unloaded first.
        assert_eq!(
            calls("user/501", file, "lab", false),
            [
                Call(os(&["bootstrap", "user/501", "/tmp/r/x/lab.plist"])),
                Call(os(&["kickstart", "user/501/lab"])),
            ]
        );
    }

    #[test]
    fn a_domain_whose_start_fails_or_whose_service_never_answers_falls_through() {
        let ds = domains(7);
        let file = Path::new("/f.plist");
        // The login session refuses the start, the background domain
        // starts it and the service answers.
        let mut ran: Vec<Vec<OsString>> = Vec::new();
        let mut waited = 0;
        let got = start_order(
            &ds,
            file,
            "l",
            true,
            &mut |c| {
                ran.push(c.0.clone());
                !(c.0[0] == "kickstart" && c.0[1] == "gui/7/l")
            },
            &mut || {
                waited += 1;
                Some(5)
            },
        );
        assert_eq!(got, Some(5));
        assert_eq!(waited, 1, "no wait after a refused start");
        assert_eq!(ran.len(), 6);
        assert_eq!(ran[3], os(&["bootout", "user/7/l"]));
        // A refused load does not end the try: the start decides.
        let got = start_order(
            &ds,
            file,
            "l",
            false,
            &mut |c| c.0[0] != "bootstrap",
            &mut || Some(()),
        );
        assert_eq!(got, Some(()));
        // Started but never answering anywhere: the caller spawns.
        let got: Option<()> = start_order(&ds, file, "l", true, &mut |_| true, &mut || None);
        assert_eq!(got, None);
    }
}
