//! Linux: starting the background session service through systemd's user
//! manager (spec 4.2): the installed user unit, else a transient one, for
//! the default endpoint only. Moved out of the shared Unix module
//! unchanged; macOS has no user manager start in this stage (the detached
//! spawn only).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::socket_file_name;
use crate::{Endpoint, Started};

/// How long `systemctl --user start` or `systemd-run --user` may take.
const UNIT_START_WAIT: Duration = Duration::from_secs(5);

/// The user manager's start for the endpoint `path`, tried before the
/// detached spawn: the plan for this account (root: root's own user
/// manager only), its systemd commands, then [`start_order`] with `up`
/// waiting for the socket after a start that succeeded. `None`: nothing
/// applied or nothing answered, and the caller spawns the service itself.
pub(super) fn start<T>(
    path: &Path,
    session_binary: &Path,
    up: &mut dyn FnMut() -> Option<T>,
) -> Option<(Started, T)> {
    let env = |k: &str| std::env::var_os(k);
    // As root: root's own user manager only.
    let root_home = crabitty_privilege::uid::is_root().then(|| {
        use crabitty_config::account::Host as _;
        crabitty_config::account::ThisHost
            .account(0)
            .map(|a| a.home)
    });
    let exists = |p: &Path| p.exists();
    let plan = match &root_home {
        Some(home) => root_plan(path, home.as_deref(), &exists),
        None => user_plan(path, &env, &exists),
    };
    let calls = systemd_calls(
        plan,
        session_binary,
        root_home.as_ref().map(Option::as_deref),
        &|p| p.is_file(),
    );
    start_order(&calls, &mut run_call, up)
}

/// Tries each systemd start in order: `run` runs the command (whether it
/// exited 0), `up` waits for the daemon's socket after a start that
/// succeeded. The first start whose daemon answers wins; `None` when none
/// did (the caller then spawns the daemon itself).
fn start_order<T>(
    calls: &[(Started, SystemdCall)],
    run: &mut dyn FnMut(&SystemdCall) -> bool,
    up: &mut dyn FnMut() -> Option<T>,
) -> Option<(Started, T)> {
    for (how, call) in calls {
        if run(call)
            && let Some(c) = up()
        {
            return Some((*how, c));
        }
    }
    None
}

/// Which systemd start applies to an endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnitPlan {
    /// No user manager for this endpoint: the detached spawn only.
    Spawn,
    /// The unit file is installed: `systemctl --user start`.
    Installed,
    /// A user manager but no unit file: a transient unit.
    Transient,
}

/// Root's plan: the endpoint is the one under `/run/user/0` and root's
/// user manager is there; the unit file counts as installed when it is in
/// one of root's user unit folders (from `home`, root's home in the
/// account database, never from `XDG_*`).
pub(crate) fn root_plan(
    path: &Path,
    home: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> UnitPlan {
    let run = Path::new(crabitty_config::account::ROOT_RUNTIME);
    if path != run.join(crabitty_brand::DIR_NAME).join(socket_file_name()) {
        return UnitPlan::Spawn;
    }
    if !exists(&run.join("systemd").join("private")) {
        return UnitPlan::Spawn;
    }
    let none = |_: &str| -> Option<OsString> { None };
    let env = crabitty_config::account::root_env(&none, home);
    if crate::user_unit_installed(&env, exists) {
        UnitPlan::Installed
    } else {
        UnitPlan::Transient
    }
}

/// Whether a root client starts root's installed user unit.
#[cfg(test)]
pub(crate) fn root_unit_applies(
    path: &Path,
    home: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> bool {
    root_plan(path, home, exists) == UnitPlan::Installed
}

/// An ordinary account's plan: no socket override, the
/// endpoint is the default one under an absolute `XDG_RUNTIME_DIR` (the
/// unit's daemon binds exactly that) and the user manager's socket
/// exists; then the unit file installed in one of the user unit
/// directories, or a transient unit.
pub(crate) fn user_plan(
    path: &Path,
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> UnitPlan {
    let abs = |k: &str| {
        env(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    if env(&Endpoint::env_var()).is_some_and(|v| !v.is_empty()) {
        return UnitPlan::Spawn;
    }
    let Some(xdg) = abs("XDG_RUNTIME_DIR") else {
        return UnitPlan::Spawn;
    };
    if path != xdg.join(crabitty_brand::DIR_NAME).join(socket_file_name()) {
        return UnitPlan::Spawn;
    }
    if !exists(&xdg.join("systemd").join("private")) {
        return UnitPlan::Spawn;
    }
    if crate::user_unit_installed(env, exists) {
        UnitPlan::Installed
    } else {
        UnitPlan::Transient
    }
}

/// Whether the client starts the installed user unit.
#[cfg(test)]
pub(crate) fn unit_applies(
    path: &Path,
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> bool {
    user_plan(path, env, exists) == UnitPlan::Installed
}

/// Where a root client looks for `systemctl`, in order.
const ROOT_SYSTEMCTL: &[&str] = &["/usr/bin/systemctl", "/bin/systemctl"];
/// Where a root client looks for `systemd-run`, in order.
const ROOT_SYSTEMD_RUN: &[&str] = &["/usr/bin/systemd-run", "/bin/systemd-run"];

/// One systemd command a starter runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SystemdCall {
    /// `systemctl` or `systemd-run`: a bare name (found on `PATH`) for an
    /// ordinary account, an absolute path for root.
    pub(crate) program: PathBuf,
    /// The arguments.
    pub(crate) args: Vec<OsString>,
    /// `Some`: the environment is cleared and holds only these (root);
    /// `None`: inherited.
    pub(crate) env: Option<Vec<(OsString, OsString)>>,
}

/// The transient unit's name: the installed unit's without `.service`.
fn transient_unit_name() -> &'static str {
    crabitty_brand::SESSIOND_UNIT_NAME
        .strip_suffix(".service")
        .unwrap_or(crabitty_brand::SESSIOND_UNIT_NAME)
}

/// The variable the shipped unit sets beside `ExitType=cgroup`
/// (`<P>_SESSIOND_EXIT_TYPE`, read by the daemon before a live upgrade).
fn exit_type_variable() -> String {
    format!("{}_SESSIOND_EXIT_TYPE", crabitty_brand::ENV_PREFIX)
}

/// The arguments of `systemd-run` that start the daemon as a transient
/// user unit: named as the installed unit without `.service`, unloaded
/// once it ends even when it failed (`--collect`, so a failed run never
/// blocks the next start), with the installed unit's `ExitType=cgroup`
/// and the variable that goes with it (live upgrade), running
/// `<session_binary> daemon --foreground`.
#[must_use]
pub fn transient_unit_args(session_binary: &Path) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec![
        "--user".into(),
        format!("--unit={}", transient_unit_name()).into(),
        "--collect".into(),
        "--quiet".into(),
        "-p".into(),
        "ExitType=cgroup".into(),
        format!("--setenv={}=cgroup", exit_type_variable()).into(),
        "--".into(),
        session_binary.as_os_str().to_owned(),
    ];
    a.extend(["daemon", "--foreground"].map(OsString::from));
    a
}

/// The systemd starts to try for `plan`, in order. `root`:
/// `Some(root's home)` for a root client, which runs the commands from a
/// fixed place (the first of the candidates `is_file` finds; none: no
/// systemd start) with an empty environment plus root's runtime folder,
/// home and a fixed `PATH`, so they reach root's user manager and nobody
/// else's.
pub(crate) fn systemd_calls(
    plan: UnitPlan,
    session_binary: &Path,
    root: Option<Option<&Path>>,
    is_file: &dyn Fn(&Path) -> bool,
) -> Vec<(Started, SystemdCall)> {
    let (how, name, candidates, args): (_, _, _, Vec<OsString>) = match plan {
        UnitPlan::Spawn => return Vec::new(),
        UnitPlan::Installed => (
            Started::Unit,
            "systemctl",
            ROOT_SYSTEMCTL,
            ["--user", "start", "--", crabitty_brand::SESSIOND_UNIT_NAME]
                .iter()
                .map(OsString::from)
                .collect(),
        ),
        UnitPlan::Transient => (
            Started::TransientUnit,
            "systemd-run",
            ROOT_SYSTEMD_RUN,
            transient_unit_args(session_binary),
        ),
    };
    let call = match root {
        None => SystemdCall {
            program: name.into(),
            args,
            env: None,
        },
        Some(home) => {
            let Some(program) = candidates.iter().map(Path::new).find(|p| is_file(p)) else {
                return Vec::new();
            };
            let mut env: Vec<(OsString, OsString)> = vec![
                (
                    "XDG_RUNTIME_DIR".into(),
                    crabitty_config::account::ROOT_RUNTIME.into(),
                ),
                (
                    "PATH".into(),
                    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
                ),
            ];
            if let Some(h) = home {
                env.push(("HOME".into(), h.as_os_str().to_owned()));
            }
            SystemdCall {
                program: program.to_path_buf(),
                args,
                env: Some(env),
            }
        }
    };
    vec![(how, call)]
}

/// Runs one systemd command with null standard streams, bounded by
/// [`UNIT_START_WAIT`]; whether it exited 0.
fn run_call(call: &SystemdCall) -> bool {
    let mut cmd = Command::new(&call.program);
    if let Some(env) = &call.env {
        cmd.env_clear().envs(env.clone());
    }
    let Ok(mut child) = cmd
        .args(&call.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir("/")
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + UNIT_START_WAIT;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn root_starts_only_its_own_unit_through_its_own_user_manager() {
        let run = Path::new("/run/user/0");
        let own = run.join(crabitty_brand::DIR_NAME).join("sessiond.sock");
        let unit = Path::new("/root/.config/systemd/user").join(crabitty_brand::SESSIOND_UNIT_NAME);
        let manager = run.join("systemd").join("private");
        let all = |p: &Path| p == manager || p == unit;
        assert!(root_unit_applies(&own, Some(Path::new("/root")), &all));
        // No user manager of root's.
        assert!(!root_unit_applies(
            &own,
            Some(Path::new("/root")),
            &|p: &Path| p == unit
        ));
        // Not installed in root's folders (another account's home has it).
        let elsewhere =
            Path::new("/home/dana/.config/systemd/user").join(crabitty_brand::SESSIOND_UNIT_NAME);
        assert!(!root_unit_applies(
            &own,
            Some(Path::new("/root")),
            &|p: &Path| { p == manager || p == elsewhere }
        ));
        // A system unit folder counts.
        let packaged = Path::new("/usr/lib/systemd/user").join(crabitty_brand::SESSIOND_UNIT_NAME);
        assert!(root_unit_applies(&own, None, &|p: &Path| p == manager || p == packaged));
        // Any other endpoint (another account's runtime folder, the state
        // fallback): never the unit.
        let other = Path::new("/run/user/1000")
            .join(crabitty_brand::DIR_NAME)
            .join("sessiond.sock");
        assert!(!root_unit_applies(&other, Some(Path::new("/root")), &all));
        assert!(!root_unit_applies(
            Path::new("/root/.local/state/x/run-1/sessiond.sock"),
            Some(Path::new("/root")),
            &all
        ));
    }

    #[test]
    fn unit_only_for_the_default_endpoint_with_a_user_manager() {
        let base = |k: &str| match k {
            "XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/1000")),
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        };
        let default = Path::new("/run/user/1000")
            .join(crabitty_brand::DIR_NAME)
            .join("sessiond.sock");
        let unit = format!(
            "/home/u/.config/systemd/user/{}",
            crabitty_brand::SESSIOND_UNIT_NAME
        );
        let all =
            |p: &Path| p == Path::new("/run/user/1000/systemd/private") || p == Path::new(&unit);
        assert!(unit_applies(&default, &base, &all));
        // Not installed.
        assert!(!unit_applies(&default, &base, &|p: &Path| p
            == Path::new("/run/user/1000/systemd/private")));
        // No user manager.
        assert!(!unit_applies(&default, &base, &|p: &Path| p == Path::new(&unit)));
        // A private endpoint (tests, overrides) never starts the unit.
        assert!(!unit_applies(Path::new("/x/y/sessiond.sock"), &base, &all));
        let with_override = |k: &str| {
            if k == Endpoint::env_var() {
                Some(OsString::from(default.clone()))
            } else {
                base(k)
            }
        };
        assert!(!unit_applies(&default, &with_override, &all));
        let no_runtime = |k: &str| {
            if k == "XDG_RUNTIME_DIR" {
                None
            } else {
                base(k)
            }
        };
        assert!(!unit_applies(&default, &no_runtime, &all));
        let packaged = format!(
            "/usr/lib/systemd/user/{}",
            crabitty_brand::SESSIOND_UNIT_NAME
        );
        assert!(unit_applies(&default, &base, &|p: &Path| p
            == Path::new("/run/user/1000/systemd/private")
            || p == Path::new(&packaged)));
    }

    #[test]
    fn the_plan_is_the_unit_when_installed_else_a_transient_unit_else_the_spawn() {
        let base = |k: &str| match k {
            "XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/1000")),
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        };
        let default = Path::new("/run/user/1000")
            .join(crabitty_brand::DIR_NAME)
            .join("sessiond.sock");
        let manager = Path::new("/run/user/1000/systemd/private");
        let unit =
            Path::new("/home/u/.config/systemd/user").join(crabitty_brand::SESSIOND_UNIT_NAME);
        let all = |p: &Path| p == manager || p == unit;
        assert_eq!(user_plan(&default, &base, &all), UnitPlan::Installed);
        // A user manager without the unit file: a transient unit.
        assert_eq!(
            user_plan(&default, &base, &|p: &Path| p == manager),
            UnitPlan::Transient
        );
        // No user manager (containers, other init systems): the spawn,
        // installed or not.
        assert_eq!(
            user_plan(&default, &base, &|p: &Path| p == unit),
            UnitPlan::Spawn
        );
        assert_eq!(user_plan(&default, &base, &|_| false), UnitPlan::Spawn);
        // A socket override or another endpoint never uses a unit name
        // shared with the real service, transient or not.
        let with_override = |k: &str| {
            if k == Endpoint::env_var() {
                Some(OsString::from(default.clone()))
            } else {
                base(k)
            }
        };
        assert_eq!(
            user_plan(&default, &with_override, &|p: &Path| p == manager),
            UnitPlan::Spawn
        );
        assert_eq!(
            user_plan(Path::new("/x/y/sessiond.sock"), &base, &|p: &Path| p
                == manager),
            UnitPlan::Spawn
        );
        // Root: its own manager only; a transient unit when root has no
        // unit file.
        let run0 = Path::new("/run/user/0");
        let own = run0.join(crabitty_brand::DIR_NAME).join("sessiond.sock");
        let manager0 = run0.join("systemd").join("private");
        assert_eq!(
            root_plan(&own, Some(Path::new("/root")), &|p: &Path| p == manager0),
            UnitPlan::Transient
        );
        assert_eq!(
            root_plan(&own, Some(Path::new("/root")), &|_| false),
            UnitPlan::Spawn
        );
        assert_eq!(
            root_plan(&default, Some(Path::new("/root")), &|p: &Path| p
                == manager0
                || p == manager),
            UnitPlan::Spawn
        );
    }

    #[test]
    fn the_systemd_commands_are_exactly_these() {
        let bin = Path::new("/opt/x/lib/session");
        let stem = crabitty_brand::SESSIOND_UNIT_NAME
            .strip_suffix(".service")
            .unwrap();
        let var = format!("{}_SESSIOND_EXIT_TYPE", crabitty_brand::ENV_PREFIX);
        assert!(systemd_calls(UnitPlan::Spawn, bin, None, &|_| true).is_empty());
        assert_eq!(
            systemd_calls(UnitPlan::Installed, bin, None, &|_| true),
            [(
                Started::Unit,
                SystemdCall {
                    program: "systemctl".into(),
                    args: os(&["--user", "start", "--", crabitty_brand::SESSIOND_UNIT_NAME]),
                    env: None,
                }
            )]
        );
        let transient = os(&[
            "--user",
            &format!("--unit={stem}"),
            "--collect",
            "--quiet",
            "-p",
            "ExitType=cgroup",
            &format!("--setenv={var}=cgroup"),
            "--",
            "/opt/x/lib/session",
            "daemon",
            "--foreground",
        ]);
        assert_eq!(
            systemd_calls(UnitPlan::Transient, bin, None, &|_| true),
            [(
                Started::TransientUnit,
                SystemdCall {
                    program: "systemd-run".into(),
                    args: transient.clone(),
                    env: None,
                }
            )]
        );
        // Root: from a fixed place, with only the fixed environment.
        let root = systemd_calls(
            UnitPlan::Transient,
            bin,
            Some(Some(Path::new("/root"))),
            &|p: &Path| p == Path::new("/bin/systemd-run"),
        );
        assert_eq!(root.len(), 1);
        let (how, call) = &root[0];
        assert_eq!(*how, Started::TransientUnit);
        assert_eq!(call.program, Path::new("/bin/systemd-run"));
        assert_eq!(call.args, transient);
        let env = call.env.clone().expect("a cleared environment");
        let keys: Vec<&OsString> = env.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["XDG_RUNTIME_DIR", "PATH", "HOME"]);
        assert_eq!(env[0].1, "/run/user/0");
        assert_eq!(env[2].1, "/root");
        let root_unit = systemd_calls(UnitPlan::Installed, bin, Some(None), &|p: &Path| {
            p == Path::new("/usr/bin/systemctl")
        });
        assert_eq!(root_unit[0].1.program, Path::new("/usr/bin/systemctl"));
        assert_eq!(root_unit[0].1.env.as_ref().map(Vec::len), Some(2));
        // Root without the program: no systemd start.
        assert!(systemd_calls(UnitPlan::Transient, bin, Some(None), &|_| false).is_empty());
    }

    #[test]
    fn the_start_order_falls_through_a_refusal_or_a_service_that_never_answers() {
        let call = |how: Started| {
            (
                how,
                SystemdCall {
                    program: how.word().into(),
                    args: Vec::new(),
                    env: None,
                },
            )
        };
        let calls = [call(Started::TransientUnit)];
        // systemd-run refuses (an older systemd that does not know
        // ExitType=, a unit of that name already loaded): no wait, the
        // caller spawns.
        let mut ran = Vec::new();
        let mut waited = 0;
        let r: Option<(Started, ())> = start_order(
            &calls,
            &mut |c| {
                ran.push(c.program.clone());
                false
            },
            &mut || {
                waited += 1;
                Some(())
            },
        );
        assert_eq!(r, None);
        assert_eq!(ran, [PathBuf::from("transient-unit")]);
        assert_eq!(waited, 0);
        // Started, but the service never answers: the caller spawns.
        let r: Option<(Started, ())> = start_order(&calls, &mut |_| true, &mut || None);
        assert_eq!(r, None);
        // Started and answering.
        assert_eq!(
            start_order(&calls, &mut |_| true, &mut || Some(7)),
            Some((Started::TransientUnit, 7))
        );
        // Nothing to try: straight to the spawn.
        let r: Option<(Started, ())> =
            start_order(&[], &mut |_| panic!("nothing runs"), &mut || Some(()));
        assert_eq!(r, None);
    }
}
