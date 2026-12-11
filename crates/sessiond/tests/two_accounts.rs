//! Sharing sessions between real accounts of one machine: the owner's real
//! daemon and real clients of two other accounts, each process running as
//! its own uid.
//!
//! A second uid cannot be had without privilege, so every test here is
//! `#[ignore]` and does nothing unless `<ENV_PREFIX>_TEST_ACCOUNTS` names
//! three accounts, `owner,guest1,guest2`, and the binary runs as root on a
//! machine made for it. On Linux that is a throwaway container: the job
//! script (`scripts/two-accounts.sh`) makes the accounts, builds as the
//! owner and runs this binary, which starts the daemon as the owner and
//! every client as a guest with `setpriv`. On macOS it is a CI runner
//! (`CI`, `GITHUB_ACTIONS` and `RUNNER_OS` say so): the job script
//! (`scripts/two-accounts-macos.sh`) makes the accounts with `dscl`, copies
//! the built programs to a folder every account can read and runs this
//! binary through `sudo`; each account's process is started with
//! `sudo -n -u NAME -H -- env -i VAR=... PROGRAM` ([`Run::run_as`]). Its
//! last part is root's own: the command-line client run as root, and this
//! binary reaching the owner's sessions as root; and
//! [`a_root_service_ignores_a_guests_folders`] runs root's own service.
//! The shared socket is under the machine's real `/tmp`.
//!
//! On macOS every account's process gets only `HOME`, `USER`, `LOGNAME`
//! and `PATH`: the daemon then uses the default folders, the only ones
//! root looks in for another account's daemon there.
//!
//! What runs as a guest is either the command-line client or this same
//! binary again, as the guest, with `<ENV_PREFIX>_TEST_ACCOUNTS_STEP`
//! naming one step ([`guest_step`]). A step prints lines that start with
//! [`MARK`]; its exit status is its result.
//!
//! The checks, in order: an account that is not listed is refused and
//! counted; a folder made first by another account fails sharing and is
//! never used by a guest; a read-only account sees only its sessions, its
//! keys do nothing and the admin operations are refused; a read-write
//! account types (as the owner), splits and closes a pane, and is refused
//! the admin operations and new sessions; taking the access away, and
//! lowering it, disconnect within a second; twenty guest connections that
//! never say hello do not keep the owner out; the rosters name each other;
//! root lists every account's sessions (a link named like a run folder in
//! the owner's state folder, to a socket another account serves, is never
//! connected to), types into the owner's session and reads its screen with
//! `send --of` and `capture --of`, attaches to the owner's as a guest
//! named root and types, is shown to the owner and refused what is the
//! owner's alone, while a third account is still refused on the private
//! socket and root on the shared one; the access log holds what happened
//! and verifies.
//!
//! One more test runs root's own service: the service and its client,
//! started in a guest's environment, use root's folders and never read the
//! guest's config.
//!
//! Broken, these show a guest reaching what the allow list does not give
//! it, root not finding or not reaching another account's daemon, or root
//! connecting to a socket because of where it was found.

// Linux (in a container, through `setpriv`) and macOS (on a CI runner,
// through `sudo`); the accounts are made by the job scripts.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::session::{RosterWho, SessionLink as _, SessionUpdate};
use crabitty_session_client::{
    AttachKind, AttachRequest, ClientError, Connection, HelloOptions, Timing,
};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch, SizePolicy};
use crabitty_session_proto::msg::{ClientKind, ControlMsg, ErrorCode, Role, SessionTarget};
use crabitty_sessiond::testing::{attach_params, built_binary, skip};

/// What a guest step prints before each of its result lines.
const MARK: &str = "@two-accounts ";

/// How long a step may take on a loaded host.
const T: Duration = Duration::from_secs(30);

fn var(suffix: &str) -> String {
    format!("{}_TEST_ACCOUNTS{suffix}", crabitty_brand::ENV_PREFIX)
}

/// Whether this process runs where accounts may be made and changed: on
/// Linux a container (one of the marks a container runtime leaves; the job
/// script looks for the same ones).
#[cfg(target_os = "linux")]
fn on_build_machine() -> bool {
    Path::new("/.dockerenv").is_file()
        || Path::new("/run/.containerenv").is_file()
        || std::fs::read_to_string("/proc/1/cgroup").is_ok_and(|c| {
            ["docker", "podman", "containerd", "lxc", "libpod"]
                .iter()
                .any(|w| c.contains(w))
        })
}

/// Whether this process runs where accounts may be made and changed: on
/// macOS a GitHub Actions runner (the job script checks the same three
/// variables and passes them on).
#[cfg(target_os = "macos")]
fn on_build_machine() -> bool {
    let is = |k: &str, v: &str| std::env::var(k).is_ok_and(|x| x == v);
    is("CI", "true") && is("GITHUB_ACTIONS", "true") && is("RUNNER_OS", "macOS")
}

/// What the run is called where it refuses to run.
#[cfg(target_os = "linux")]
const NOT_HERE: &str = "runs as root in a container only (it changes uid)";
#[cfg(target_os = "macos")]
const NOT_HERE: &str = "runs as root on a CI runner only (it changes uid)";

/// Root's home folder.
fn root_home() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        PathBuf::from("/root")
    }
    #[cfg(target_os = "macos")]
    {
        crabitty_pty::process::account_home(0).unwrap_or_else(|| PathBuf::from("/var/root"))
    }
}

/// How a process of another account is started on macOS: through
/// `sudo` (the default), or by this process setting the uid and gid
/// itself before the program starts (`<ENV_PREFIX>_TEST_ACCOUNTS_RUN_AS`
/// set to `setuid`), should `sudo` not work on the runner.
#[cfg(target_os = "macos")]
fn through_sudo() -> bool {
    std::env::var(var("_RUN_AS")).as_deref() != Ok("setuid")
}

/// One account of the run.
#[derive(Clone, Debug)]
struct Account {
    name: String,
    uid: u32,
    gid: u32,
    home: PathBuf,
}

impl Account {
    /// From `/etc/passwd` (the job makes the accounts there).
    #[cfg(target_os = "linux")]
    fn lookup(name: &str) -> Option<Self> {
        let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
        let f: Vec<&str> = passwd
            .lines()
            .map(|l| l.split(':').collect::<Vec<&str>>())
            .find(|f| f.len() >= 7 && f[0] == name)?;
        Some(Self {
            name: name.to_owned(),
            uid: f[2].parse().ok()?,
            gid: f[3].parse().ok()?,
            home: PathBuf::from(f[5]),
        })
    }

    /// From the account database (the job makes the accounts with
    /// `dscl`; `/etc/passwd` does not hold them): the ids through `id`, the
    /// home through `getpwuid_r`.
    #[cfg(target_os = "macos")]
    fn lookup(name: &str) -> Option<Self> {
        let id = |flag: &str| -> Option<u32> {
            let o = Command::new("/usr/bin/id")
                .args([flag, name])
                .env_clear()
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !o.status.success() {
                return None;
            }
            String::from_utf8_lossy(&o.stdout).trim().parse().ok()
        };
        let uid = id("-u")?;
        let gid = id("-g")?;
        Some(Self {
            name: name.to_owned(),
            uid,
            gid,
            home: crabitty_pty::process::account_home(uid)?,
        })
    }

    /// The private folders of this account for the run: config, data,
    /// state, cache under its home, and a runtime folder of its own.
    #[cfg(target_os = "linux")]
    fn env(&self, run: &Path) -> Vec<(String, String)> {
        let h = self.home.display().to_string();
        vec![
            ("HOME".into(), h.clone()),
            ("USER".into(), self.name.clone()),
            ("LOGNAME".into(), self.name.clone()),
            ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
            ("XDG_CONFIG_HOME".into(), format!("{h}/.config")),
            ("XDG_DATA_HOME".into(), format!("{h}/.local/share")),
            ("XDG_STATE_HOME".into(), format!("{h}/.local/state")),
            ("XDG_CACHE_HOME".into(), format!("{h}/.cache")),
            (
                "XDG_RUNTIME_DIR".into(),
                run.join(self.uid.to_string()).display().to_string(),
            ),
        ]
    }

    /// The environment of this account's processes on macOS: no folder
    /// variable, so its daemon uses the default folders under its home
    /// (where root looks for it).
    #[cfg(target_os = "macos")]
    fn env(&self, _run: &Path) -> Vec<(String, String)> {
        vec![
            ("HOME".into(), self.home.display().to_string()),
            ("USER".into(), self.name.clone()),
            ("LOGNAME".into(), self.name.clone()),
            ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
        ]
    }

    /// The access log of this account's daemon.
    fn access_log(&self) -> PathBuf {
        self.home
            .join(".local/state")
            .join(crabitty_brand::DIR_NAME)
            .join("sessiond/access.log")
    }
}

/// The run: three accounts, the built programs, the runtime folders.
struct Run {
    owner: Account,
    guest1: Account,
    guest2: Account,
    cli: PathBuf,
    session: PathBuf,
    run: PathBuf,
}

impl Run {
    /// `None` (and a line saying why) unless the variable names three
    /// accounts that exist, this process is root on a machine made for the
    /// run, the tool that changes uid is there and the programs are built.
    fn get(test: &str) -> Option<Self> {
        let Ok(list) = std::env::var(var("")) else {
            skip(test, &format!("{} is not set", var("")));
            return None;
        };
        let names: Vec<&str> = list.split(',').collect();
        let [o, g1, g2] = names[..] else {
            skip(test, "three accounts are needed: owner,guest1,guest2");
            return None;
        };
        let (Some(owner), Some(guest1), Some(guest2)) =
            (Account::lookup(o), Account::lookup(g1), Account::lookup(g2))
        else {
            skip(test, "an account of the list does not exist");
            return None;
        };
        if crabitty_sessiond::hardening::current_euid() != Some(0) {
            skip(test, NOT_HERE);
            return None;
        }
        // It writes under the real /tmp and the runtime folders and into
        // the accounts' home folders: never on a person's machine, whoever
        // asks.
        if !on_build_machine() {
            skip(test, NOT_HERE);
            return None;
        }
        #[cfg(target_os = "linux")]
        if !Path::new("/usr/bin/setpriv").is_file() && !Path::new("/bin/setpriv").is_file() {
            skip(test, "setpriv is not installed");
            return None;
        }
        #[cfg(target_os = "macos")]
        if through_sudo() && !Path::new("/usr/bin/sudo").is_file() {
            skip(test, "sudo is not installed");
            return None;
        }
        let (Some(cli), Some(session)) = (
            built_binary(crabitty_brand::BINARY_NAME),
            built_binary(crabitty_brand::SESSION_BINARY_NAME),
        ) else {
            skip(
                test,
                "the programs are not built (cargo build --workspace --bins)",
            );
            return None;
        };
        use std::os::unix::fs::PermissionsExt as _;
        #[cfg(target_os = "linux")]
        let run = PathBuf::from(format!("/run/{}-two-accounts", crabitty_brand::DIR_NAME));
        #[cfg(target_os = "macos")]
        let run = PathBuf::from(format!(
            "/private/var/run/{}-two-accounts",
            crabitty_brand::DIR_NAME
        ));
        for a in [&owner, &guest1, &guest2] {
            let d = run.join(a.uid.to_string());
            std::fs::create_dir_all(&d).expect("runtime folder");
            std::os::unix::fs::chown(&d, Some(a.uid), Some(a.gid)).expect("chown");
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        }
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        println!(
            "OBSERVED: accounts {} (uid {}, home {}), {} (uid {}), {} (uid {})",
            owner.name,
            owner.uid,
            owner.home.display(),
            guest1.name,
            guest1.uid,
            guest2.name,
            guest2.uid
        );
        Some(Self {
            owner,
            guest1,
            guest2,
            cli,
            session,
            run,
        })
    }

    /// `program args…` as `a`, with its own folders, the variables `extra`
    /// and nothing else of this process's environment. Linux: `setpriv`
    /// with the account's uid and gid and no other group. macOS: `sudo -n
    /// -u NAME -H -- env -i VAR=... program args…` (`sudo` drops the
    /// variables it is given, so they go on `env`'s command line), or with
    /// `<ENV_PREFIX>_TEST_ACCOUNTS_RUN_AS=setuid` the uid and gid set by
    /// this process before the program starts.
    fn run_as(
        &self,
        a: &Account,
        program: &Path,
        args: &[&str],
        extra: &[(String, String)],
    ) -> Command {
        let mut env = a.env(&self.run);
        env.extend(extra.iter().cloned());
        #[cfg(target_os = "linux")]
        let mut c = {
            let mut c = Command::new("setpriv");
            c.arg(format!("--reuid={}", a.uid))
                .arg(format!("--regid={}", a.gid))
                .arg("--clear-groups")
                .arg("--")
                .arg(program)
                .args(args)
                .env_clear()
                .envs(env);
            c
        };
        #[cfg(target_os = "macos")]
        let mut c = if through_sudo() {
            let mut c = Command::new("/usr/bin/sudo");
            c.args(["-n", "-u", &a.name, "-H", "--", "/usr/bin/env", "-i"])
                .args(env.iter().map(|(k, v)| format!("{k}={v}")))
                .arg(program)
                .args(args)
                .env_clear();
            c
        } else {
            use std::os::unix::process::CommandExt as _;
            let mut c = Command::new(program);
            // As root, setting the uid also drops every other group.
            c.args(args).env_clear().envs(env).uid(a.uid).gid(a.gid);
            c
        };
        c.current_dir(&a.home).stdin(Stdio::null());
        c
    }

    /// `program args…` as `a` (see [`Run::run_as`]).
    fn command(&self, a: &Account, program: &Path, args: &[&str]) -> Command {
        self.run_as(a, program, args, &[])
    }

    /// The private socket of `a`'s daemon. Linux: in the runtime folder of
    /// the run. macOS: the one the daemon binds with the default folders of
    /// `a`'s home (where root looks).
    fn private_socket(&self, a: &Account) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            self.run
                .join(a.uid.to_string())
                .join(crabitty_brand::DIR_NAME)
                .join("sessiond.sock")
        }
        #[cfg(target_os = "macos")]
        {
            crabitty_session_client::root::default_places(&a.home)
                .map(|(_, sock)| sock)
                .expect("the default socket of the account's home")
        }
    }

    /// The command-line client as root (this process), with root's own
    /// folders and nothing else of this process's environment.
    fn root_cli(&self, args: &[&str]) -> Output {
        Command::new(&self.cli)
            .args(args)
            .env_clear()
            .env("HOME", root_home())
            .envs([
                ("USER", "root"),
                ("LOGNAME", "root"),
                ("PATH", "/usr/local/bin:/usr/bin:/bin"),
            ])
            .current_dir("/")
            .stdin(Stdio::null())
            .output()
            .expect("the command-line client runs as root")
    }

    /// The command-line client as `a`.
    fn cli(&self, a: &Account, args: &[&str]) -> Output {
        self.command(a, &self.cli, args)
            .output()
            .expect("the command-line client runs")
    }

    /// The owner's daemon, in the foreground.
    fn start_daemon(&self) -> Child {
        let child = self
            .command(&self.owner, &self.session, &["daemon", "--foreground"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the daemon starts");
        let sock = self.private_socket(&self.owner);
        println!("OBSERVED: the owner's daemon socket {}", sock.display());
        let until = Instant::now() + T;
        while !sock.exists() {
            assert!(
                Instant::now() < until,
                "no daemon socket at {}",
                sock.display()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        child
    }

    /// This binary again as `a`, running one guest step; its result lines
    /// can be read as they come.
    fn step(&self, a: &Account, step: &str) -> Child {
        let me = std::env::current_exe().expect("this binary");
        let extra = [
            (var("_STEP"), step.to_owned()),
            (var("_OWNER"), self.owner.uid.to_string()),
            (
                var("_OWNER_SOCK"),
                self.private_socket(&self.owner).display().to_string(),
            ),
        ];
        let mut c = self.run_as(
            a,
            &me,
            &[
                "--ignored",
                "--exact",
                "guest_step",
                "--nocapture",
                "--test-threads=1",
            ],
            &extra,
        );
        c.stdout(Stdio::piped()).stderr(Stdio::inherit());
        c.spawn().expect("a guest step starts")
    }
}

/// Ends a step or daemon started by [`Run::run_as`]. On macOS through
/// `sudo`, a SIGKILL would end `sudo` alone and leave the program running,
/// so the program and `sudo` (which passes it on) get SIGTERM first, and
/// up to five seconds to end.
fn stop(child: &mut Child) {
    #[cfg(target_os = "macos")]
    {
        let pid = child.id().to_string();
        let _ = Command::new("/usr/bin/pkill")
            .args(["-TERM", "-P", &pid])
            .stdin(Stdio::null())
            .status();
        let _ = Command::new("/bin/kill")
            .args(["-TERM", &pid])
            .stdin(Stdio::null())
            .status();
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// What a step's result line says after its mark. The mark is not always
/// first on its line: the test harness of the step prints `test guest_step
/// ... ` without a line end before the step runs, so the step's first
/// result follows it on the same line (a run showed the first result never
/// seen).
fn marked(line: &str) -> Option<&str> {
    line.find(MARK).map(|at| &line[at + MARK.len()..])
}

/// The next line a step printed, read one byte at a time, so that nothing
/// after that line is taken from the pipe: a buffered reader made for one
/// call would read ahead and lose, when it is dropped, the lines the next
/// call waits for. `None` at the end of the output.
fn next_line(out: &mut ChildStdout) -> Option<String> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match out.read(&mut b) {
            Ok(1) if b[0] == b'\n' => break,
            Ok(1) => line.push(b[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            // The end, or a pipe that cannot be read.
            _ if line.is_empty() => return None,
            _ => break,
        }
    }
    // A line that came through a terminal (should `sudo` give the program
    // one) ends in a carriage return as well.
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Some(String::from_utf8_lossy(&line).into_owned())
}

/// Every result line a step still prints until it ends, as `(key, value)`.
fn rest(child: &mut Child) -> Vec<(String, String)> {
    let Some(out) = child.stdout.as_mut() else {
        return Vec::new();
    };
    let mut seen = Vec::new();
    while let Some(l) = next_line(out) {
        if let Some(rest) = marked(&l) {
            let (k, v) = rest.split_once(' ').unwrap_or((rest, ""));
            seen.push((k.to_owned(), v.to_owned()));
        }
    }
    seen
}

/// Reads a step's result lines until one equals `want`.
fn wait_line(child: &mut Child, want: &str) -> BTreeMap<String, String> {
    let out = child.stdout.as_mut().expect("piped");
    let mut seen = BTreeMap::new();
    while let Some(line) = next_line(out) {
        let Some(rest) = marked(&line) else {
            continue;
        };
        let (k, v) = rest.split_once(' ').unwrap_or((rest, ""));
        seen.insert(k.to_owned(), v.to_owned());
        if k == want {
            return seen;
        }
    }
    panic!("the guest step ended before {want}; it said {seen:?}");
}

fn ok(o: &Output) -> bool {
    o.status.success()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// The one test that drives the whole run, in order (the steps share one
/// daemon and one `/tmp`).
#[test]
#[ignore = "needs three real accounts and root on a build machine (scripts/two-accounts.sh, scripts/two-accounts-macos.sh)"]
fn sharing_between_real_accounts() {
    let Some(r) = Run::get("sharing_between_real_accounts") else {
        return;
    };
    let (o, g1, g2) = (&r.owner, &r.guest1, &r.guest2);
    let share_dir = crabitty_session_transport::share::dir_for(
        &crabitty_session_transport::share::base(),
        o.uid,
    );
    println!(
        "OBSERVED: the owner's shared folder {}",
        share_dir.display()
    );

    // A folder made first by another account: sharing fails, the daemon
    // runs on, and the guest never uses what that account serves there.
    let mut squat = r.step(g2, "squat");
    wait_line(&mut squat, "serving");
    let mut daemon = r.start_daemon();
    for n in ["work", "secret"] {
        let out = r.cli(o, &["new", "-s", n, "-d"]);
        assert!(ok(&out), "new -s {n}: {}", text(&out));
    }
    // The command waits two seconds for the daemon to apply the list and
    // says so when it has not. This is the daemon's first change, right
    // after its start and two new sessions; on a slow machine that took
    // longer once, and the answer about the folder never came. What is
    // asked here is what the daemon says about the folder, not how fast:
    // the same list is given again until the daemon has applied it. The
    // later steps keep their own checks that a change is applied in time.
    let t0 = Instant::now();
    let mut tries = 0;
    let out = loop {
        tries += 1;
        let out = r.cli(o, &["access", "allow", &g1.name, "-t", "work"]);
        assert!(ok(&out), "{}", text(&out));
        if !text(&out).contains("has not applied") || t0.elapsed() > T {
            break out;
        }
    };
    println!(
        "OBSERVED: the first access change was applied after {tries} command(s), {:?}",
        t0.elapsed()
    );
    assert!(
        text(&out).contains("sharing is not working"),
        "the squatted folder: {}",
        text(&out)
    );
    let out = r.cli(g1, &["ls", "--of", &o.name]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("cannot reach"), "{}", text(&out));
    let out = r.cli(o, &["ls"]);
    assert!(ok(&out), "the daemon runs on: {}", text(&out));
    stop(&mut squat);
    std::fs::remove_dir_all(&share_dir).expect("the squatted folder goes");

    // The list changes (read-write for one session, then read-only, then
    // empty, then one session again), so the socket is made now that the
    // name is free. Each `access` command returns once the daemon has
    // applied its list, so no two changes are read as one (which would
    // leave no record of the first); the state of the shared socket is
    // still waited for where `access ls` shows it.
    let socket_says = |want: &str| {
        let until = Instant::now() + T;
        loop {
            let out = r.cli(o, &["access", "ls"]);
            if text(&out).contains(want) {
                return;
            }
            assert!(
                Instant::now() < until,
                "access ls never said {want:?}: {}",
                text(&out)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let out = r.cli(
        o,
        &["access", "allow", &g1.name, "--rw", "--yes", "-t", "work"],
    );
    assert!(ok(&out), "{}", text(&out));
    socket_says("Shared socket: listening");
    let out = r.cli(o, &["access", "allow", &g1.name, "--ro"]);
    assert!(ok(&out), "{}", text(&out));
    assert!(!text(&out).contains("has not applied"), "{}", text(&out));
    let out = r.cli(o, &["access", "deny", &g1.name]);
    assert!(ok(&out), "{}", text(&out));
    socket_says("Shared socket: off");
    let out = r.cli(o, &["access", "allow", &g1.name, "-t", "work"]);
    assert!(ok(&out), "{}", text(&out));
    socket_says("Shared socket: listening");
    assert!(share_dir.join("s").exists(), "the shared socket");

    // 1. An account that is not listed.
    let out = r.cli(g2, &["ls", "--of", &o.name]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("cannot reach"), "{}", text(&out));
    let mut s = r.step(g2, "unlisted");
    wait_line(&mut s, "refused");
    assert!(s.wait().expect("step").success());

    // 2. A listed read-only account.
    let out = r.cli(g1, &["ls", "--of", &o.name]);
    assert!(ok(&out), "{}", text(&out));
    assert!(
        text(&out).contains("work") && !text(&out).contains("secret"),
        "{}",
        text(&out)
    );
    let mut s = r.step(g1, "read-only");
    wait_line(&mut s, "typed");
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        !Path::new(&format!("/tmp/two-accounts-ro-{}", g1.uid)).exists(),
        "a read-only account's keys reached the shell"
    );
    stop(&mut s);

    // 3. A listed read-write account.
    let out = r.cli(o, &["access", "allow", &g1.name, "--rw", "--yes"]);
    assert!(ok(&out), "{}", text(&out));
    assert!(!text(&out).contains("has not applied"), "{}", text(&out));
    let mut s = r.step(g1, "read-write");
    wait_line(&mut s, "typed");
    let marker = PathBuf::from(format!("/tmp/two-accounts-rw-{}", g1.uid));
    let until = Instant::now() + T;
    while !marker.exists() {
        assert!(
            Instant::now() < until,
            "what the read-write account typed did not run"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(
            std::fs::metadata(&marker).expect("marker").uid(),
            o.uid,
            "it ran as the owner"
        );
    }
    let seen = wait_line(&mut s, "done");
    assert_eq!(
        seen.get("split").map(String::as_str),
        Some("applied"),
        "{seen:?}"
    );
    assert_eq!(
        seen.get("close").map(String::as_str),
        Some("applied"),
        "{seen:?}"
    );
    assert!(s.wait().expect("step").success());

    // 9. The rosters name each other (the owner's status line is built from
    // the same list: `[shared: guest1]`).
    let mut guest = r.step(g1, "stay");
    wait_line(&mut guest, "attached");
    let mut owner = r.step(o, "roster");
    let seen = wait_line(&mut owner, "done");
    assert_eq!(
        seen.get("account").map(String::as_str),
        Some(g1.name.as_str()),
        "{seen:?}"
    );
    let _ = owner.wait();
    let seen = wait_line(&mut guest, "roster");
    assert_eq!(
        seen.get("roster").map(String::as_str),
        Some(o.name.as_str()),
        "{seen:?}"
    );

    // 5. Lowered while attached: disconnected within a second.
    let t0 = Instant::now();
    let out = r.cli(o, &["access", "allow", &g1.name, "--ro"]);
    assert!(ok(&out), "{}", text(&out));
    wait_line(&mut guest, "gone");
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    let _ = guest.wait();

    // 4. Removed while attached: disconnected within a second.
    let mut guest = r.step(g1, "stay");
    wait_line(&mut guest, "attached");
    let t0 = Instant::now();
    let out = r.cli(o, &["access", "deny", &g1.name]);
    assert!(ok(&out), "{}", text(&out));
    assert!(text(&out).contains("1 connection"), "{}", text(&out));
    wait_line(&mut guest, "gone");
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    let _ = guest.wait();

    // 8. Twenty connections of listed accounts that never say hello: the
    // owner still comes in.
    let out = r.cli(o, &["access", "allow", &g1.name]);
    assert!(ok(&out), "{}", text(&out));
    let out = r.cli(o, &["access", "allow", &g2.name]);
    assert!(ok(&out), "{}", text(&out));
    let mut holders = vec![r.step(g1, "hold"), r.step(g2, "hold")];
    for h in &mut holders {
        wait_line(h, "holding");
    }
    let out = r.cli(o, &["ls"]);
    assert!(ok(&out), "the owner is kept out: {}", text(&out));
    for mut h in holders {
        stop(&mut h);
    }

    // 12. Root. It lists every account's sessions, the owner's among them;
    // nobody else may ask for that. Meanwhile a link named like a run
    // folder in the owner's state folder points at a folder where the
    // third account serves a socket of the daemon's name: root never
    // connects there (on macOS root lists the run folders there; on Linux
    // the socket is in the kernel's list, under another owner).
    let mut plant = r.step(g2, "plant");
    let planted = wait_line(&mut plant, "serving")
        .remove("serving")
        .map(PathBuf::from)
        .expect("the planted folder");
    let link = crabitty_session_client::root::default_places(&o.home)
        .map(|(state, _)| state.join("run-x"));
    if let Some(link) = &link {
        std::os::unix::fs::symlink(&planted, link).expect("the planted link");
        std::os::unix::fs::lchown(link, Some(o.uid), Some(o.gid)).expect("lchown");
        println!(
            "OBSERVED: planted {} -> {}",
            link.display(),
            planted.display()
        );
    } else {
        println!("OBSERVED: no default state folder for the owner; no link planted");
    }
    let out = r.root_cli(&["ls", "--users"]);
    assert!(ok(&out), "{}", text(&out));
    let listed = text(&out);
    assert!(
        listed
            .lines()
            .any(|l| l.starts_with(&format!("{} ", o.name)) && l.contains(" work ")),
        "{listed}"
    );
    assert!(!listed.contains("does not admit root"), "{listed}");
    let out = r.root_cli(&["ls", "--users", "--json"]);
    assert!(ok(&out), "{}", text(&out));
    assert!(
        text(&out).contains(&format!("\"uid\":{},\"state\":\"answered\"", o.uid)),
        "{}",
        text(&out)
    );
    println!("OBSERVED: root's ls --users --json: {}", text(&out).trim());
    stop(&mut plant);
    let after = rest(&mut plant);
    if let Some(link) = &link {
        let _ = std::fs::remove_file(link);
    }
    let _ = std::fs::remove_dir_all(&planted);
    assert!(
        !after.iter().any(|(k, _)| k == "accepted"),
        "root connected to the planted socket: {after:?}"
    );
    let out = r.cli(g1, &["ls", "--users"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("only as root"), "{}", text(&out));
    // Root types into the owner's session and reads its screen with the
    // commands an automation program uses; what it typed runs as the
    // owner.
    let sent = PathBuf::from(format!("/tmp/two-accounts-sent-{}", o.uid));
    let typed = format!("touch {}", sent.display());
    let out = r.root_cli(&[
        "send", "--of", &o.name, "-t", "work", "--enter", "--", &typed,
    ]);
    println!("OBSERVED: root's send --of: exit {:?}", out.status.code());
    assert!(ok(&out), "send --of: {}", text(&out));
    let until = Instant::now() + T;
    while !sent.exists() {
        assert!(Instant::now() < until, "what root sent did not run");
        std::thread::sleep(Duration::from_millis(50));
    }
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(
            std::fs::metadata(&sent).expect("marker").uid(),
            o.uid,
            "what root sent ran as the owner"
        );
    }
    let out = r.root_cli(&["capture", "--of", &o.name, "-t", "work"]);
    println!(
        "OBSERVED: root's capture --of: exit {:?}",
        out.status.code()
    );
    assert!(ok(&out), "capture --of: {}", text(&out));
    assert!(
        text(&out).contains("two-accounts-sent"),
        "the screen root read: {}",
        text(&out)
    );
    // It reaches the owner's private socket as a guest named root: no
    // admin, read-write, refused what is the owner's alone; it types, and
    // what it typed runs as the owner.
    let dialer = crabitty_session_client::guest::GuestDialer::new(
        &o.name,
        crabitty_session_transport::share::base(),
        &crabitty_config::sharing::Lookup::system(),
    )
    .expect("root's dialer");
    assert!(dialer.as_root());
    let mut c = crabitty_session_client::guest::connect(
        Arc::new(dialer),
        HelloOptions::new(ClientKind::Test, "0.0.0"),
        Timing::default(),
    )
    .expect("root's hello");
    assert!(!c.server().admin);
    assert_eq!(c.server().role_ceiling, Role::ReadWrite);
    assert_eq!(
        c.server().features & crabitty_session_proto::features::IMAGES,
        0,
        "root offered no images"
    );
    admin_refused(&mut c);
    let (code, _) = refused(
        &mut c,
        ControlMsg::NewSession {
            name: Some("roots".into()),
            launch: Launch::default(),
            size: None,
            attach: None,
        },
    );
    assert_eq!(code, ErrorCode::Forbidden);
    let (root_link, pane) = attach_work(c);
    let marker = PathBuf::from(format!("/tmp/two-accounts-root-{}", o.uid));
    root_link
        .input_sink(pane)
        .expect("root's input sink")
        .send(format!("touch {}\r", marker.display()).into_bytes());
    let until = Instant::now() + T;
    while !marker.exists() {
        assert!(Instant::now() < until, "what root typed did not run");
        std::thread::sleep(Duration::from_millis(50));
    }
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(
            std::fs::metadata(&marker).expect("marker").uid(),
            o.uid,
            "it ran as the owner"
        );
    }
    // The owner sees root: in the roster, and in `access ls`.
    let mut owner = r.step(o, "roster");
    let seen = wait_line(&mut owner, "done");
    assert_eq!(seen.get("account").map(String::as_str), Some("root"));
    let _ = owner.wait();
    let out = r.cli(o, &["access", "ls"]);
    assert!(ok(&out), "{}", text(&out));
    assert!(
        text(&out).contains("root is attached to: work."),
        "{}",
        text(&out)
    );
    // A third account is still refused on the private socket.
    let mut s = r.step(g2, "private");
    wait_line(&mut s, "refused");
    assert!(s.wait().expect("step").success());
    // Root is still dropped unread on the shared socket (open: the list
    // admits two accounts).
    assert!(share_dir.join("s").exists(), "the shared socket");
    if let Ok(t) = crabitty_session_transport::share::connect_shared(
        &crabitty_session_transport::share::base(),
        o.uid,
    ) {
        assert!(
            Connection::open(t, HelloOptions::new(ClientKind::Test, "0.0.0")).is_err(),
            "root had a hello on the shared socket"
        );
    }
    root_link.detach();
    // The detach is sent by the link's own thread: the daemon must have
    // taken it before the owner stops the daemon, or root's attachment
    // ends with the daemon and its record never says that root left.
    let until = Instant::now() + Duration::from_secs(5);
    'left: while Instant::now() < until {
        for u in root_link.take_updates() {
            if matches!(
                u,
                SessionUpdate::Detached { .. }
                    | SessionUpdate::Connection(crabitty_core::session::ConnectionState::Closed(_))
            ) {
                break 'left;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // 11. The log holds the run, and verifies.
    let out = r.cli(o, &["kill-server", "-y"]);
    assert!(ok(&out), "{}", text(&out));
    let _ = daemon.wait();
    let out = r.cli(o, &["sessiond", "--verify-log"]);
    assert!(ok(&out), "{}", text(&out));
    // With no daemon running the log is checked from its files, and no
    // daemon is started for it. The verdict counts the records it read
    // (`ok: N records, …`): none would mean another state folder than the
    // daemon's was checked.
    assert!(
        text(&out).contains("the session daemon is not running"),
        "{}",
        text(&out)
    );
    let records: u64 = text(&out)
        .split("ok: ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    assert!(records > 0, "no records read: {}", text(&out));
    let log = std::fs::read_to_string(o.access_log()).expect("the access log");
    for want in [
        "\"action\":\"share_allow\"",
        "\"action\":\"share_deny\"",
        "\"action\":\"share_socket\"",
        "\"action\":\"share_refused\"",
    ] {
        assert!(log.contains(want), "{want} is not in the log");
    }
    let guest_line = |action: &str| {
        log.lines().any(|l| {
            l.contains(&format!("\"action\":\"{action}\""))
                && l.contains("\"transport\":\"shared\"")
                && l.contains(&format!("\"uid\":{}", g1.uid))
        })
    };
    assert!(guest_line("attach"), "no attach of the guest");
    assert!(guest_line("detach"), "no detach of the guest");
    assert!(log.contains(&format!("{}: removed from the list", g1.name)));
    assert!(log.contains(&format!("{}: role lowered", g1.name)));
    let root_line = |action: &str, detail: &str| {
        log.lines().any(|l| {
            l.contains(&format!("\"action\":\"{action}\""))
                && l.contains("\"uid\":0")
                && l.contains(&format!("\"detail\":\"{detail}\""))
        })
    };
    assert!(root_line("attach", "root"), "no attach of root");
    assert!(root_line("detach", "root: left"), "no detach of root");
}

/// Item 7: a paired read-write device cannot do what takes an admin. No second
/// account is needed: the test kit's device peer stands for it (the same
/// check as the daemon's own tests, here so the run lists every item).
#[test]
#[ignore = "part of the two-account run (scripts/two-accounts.sh, scripts/two-accounts-macos.sh)"]
fn a_paired_read_write_device_is_not_an_admin() {
    if Run::get("a_paired_read_write_device_is_not_an_admin").is_none() {
        return;
    }
    let td = crabitty_sessiond::testing::TestDaemon::start_with(
        crabitty_sessiond::testing::TestOptions {
            scripted: true,
            ..crabitty_sessiond::testing::TestOptions::default()
        },
    )
    .expect("daemon");
    let owner = td.connect();
    owner.send(ControlMsg::NewSession {
        name: Some("work".into()),
        launch: Launch::default(),
        size: None,
        attach: None,
    });
    owner.expect("Created", |m| matches!(m, ControlMsg::Created { .. }));
    let device = td.connect_peer(
        ClientKind::Mobile,
        crabitty_session_proto::features::OFFERED,
        Role::ReadWrite,
        false,
    );
    let w = || SessionTarget::Name("work".into());
    for m in [
        ControlMsg::KillSession { target: w() },
        ControlMsg::RenameSession {
            target: w(),
            name: "other".into(),
        },
        ControlMsg::DetachClients {
            target: w(),
            all_but_me: true,
        },
        ControlMsg::SetSizePolicy {
            target: w(),
            policy: SizePolicy::Largest,
        },
        ControlMsg::KillServer { confirm: true },
    ] {
        device.send(m.clone());
        let got = device.expect("an answer", |m| matches!(m, ControlMsg::Error { .. }));
        assert!(
            matches!(
                got,
                ControlMsg::Error {
                    code: ErrorCode::Forbidden,
                    ..
                }
            ),
            "{m:?}: {got:?}"
        );
    }
}

// ------------------------------------------------------------ guest steps

struct NoWake;

impl crabitty_core::Waker for NoWake {
    fn wake(&self) {}
}

/// Root's own service, started with a guest's `HOME`, `XDG_CONFIG_HOME`,
/// `XDG_STATE_HOME` and `XDG_RUNTIME_DIR` (as `sudo -E` would leave them),
/// where the guest's home holds a config that turns on what a root service
/// refuses: the service starts (it never read that file), uses root's own
/// folders, says which variables it ignored, and makes nothing in the
/// guest's home. A root client in the same environment finds it.
#[test]
#[ignore = "needs three real accounts and root on a build machine (scripts/two-accounts.sh, scripts/two-accounts-macos.sh)"]
fn a_root_service_ignores_a_guests_folders() {
    use std::os::unix::fs::MetadataExt as _;
    let Some(r) = Run::get("a_root_service_ignores_a_guests_folders") else {
        return;
    };
    let g = &r.guest1;
    let root = Account::lookup("root").expect("root's entry");
    let dir = crabitty_brand::DIR_NAME;
    // The hostile config, the guest's own file in the guest's own folders.
    let config_dir = g.home.join(".config").join(dir);
    std::fs::create_dir_all(&config_dir).expect("the guest's config folder");
    let hostile = config_dir.join("config.toml");
    std::fs::write(
        &hostile,
        "[sessiond]\nplugins = true\n[sessiond.listen]\nenabled = true\n",
    )
    .expect("the hostile config");
    for p in [g.home.join(".config"), config_dir.clone(), hostile.clone()] {
        std::os::unix::fs::chown(&p, Some(g.uid), Some(g.gid)).expect("chown");
    }
    let state = g.home.join(".local").join("state");
    let guest_env = |c: &mut Command| {
        c.env_clear()
            .env("HOME", &g.home)
            .env("XDG_CONFIG_HOME", g.home.join(".config"))
            .env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", r.run.join(g.uid.to_string()))
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .current_dir("/")
            .stdin(Stdio::null());
    };
    let mut daemon = Command::new(&r.session);
    guest_env(&mut daemon);
    let mut daemon = daemon
        .args(["daemon", "--foreground"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("root's service starts");
    let root_cli = |args: &[&str]| {
        let mut c = Command::new(&r.cli);
        guest_env(&mut c);
        c.args(args).output().expect("the client runs")
    };
    // The client lists only; it never starts a service.
    let until = Instant::now() + T;
    loop {
        if let Ok(Some(st)) = daemon.try_wait() {
            let mut err = String::new();
            if let Some(e) = daemon.stderr.as_mut() {
                let _ = std::io::Read::read_to_string(e, &mut err);
            }
            panic!("root's service stopped ({st}): {err}");
        }
        if ok(&root_cli(&["ls"])) {
            break;
        }
        assert!(Instant::now() < until, "root's service never answered");
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = root_cli(&["new", "-s", "root-own", "-d"]);
    assert!(ok(&out), "{}", text(&out));
    let out = root_cli(&["ls"]);
    assert!(text(&out).contains("root-own"), "{}", text(&out));
    // Root's own state folder holds it; the guest's home got nothing.
    assert!(
        root.home
            .join(".local/state")
            .join(dir)
            .join("sessiond")
            .is_dir(),
        "root's state folder"
    );
    let mut stack = vec![g.home.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let m = std::fs::symlink_metadata(e.path()).expect("lstat");
            assert_ne!(
                m.uid(),
                0,
                "root made {} in the guest's home",
                e.path().display()
            );
            if m.is_dir() {
                stack.push(e.path());
            }
        }
    }
    let out = root_cli(&["kill-server", "-y"]);
    assert!(ok(&out), "{}", text(&out));
    let _ = daemon.wait();
    let mut err = String::new();
    if let Some(e) = daemon.stderr.as_mut() {
        let _ = std::io::Read::read_to_string(e, &mut err);
    }
    for v in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
    ] {
        assert!(
            err.contains(&format!("{v} is set to ")),
            "no line for {v}: {err}"
        );
    }
    let _ = std::fs::remove_file(&hostile);
}

/// The owner's private socket, as the run gave it to a step.
fn owner_socket() -> PathBuf {
    PathBuf::from(std::env::var_os(var("_OWNER_SOCK")).expect("the owner's socket"))
}

fn say(k: &str, v: &str) {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{MARK}{k} {v}");
    let _ = out.flush();
}

/// The owner's daemon over the shared socket, as this account.
fn shared(owner: u32) -> Result<Connection, ClientError> {
    let base = crabitty_session_transport::share::base();
    let t = crabitty_session_transport::share::connect_shared(&base, owner)
        .map_err(ClientError::Transport)?;
    Connection::open(t, HelloOptions::new(ClientKind::Test, "0.0.0"))
}

/// What the daemon answers a request, as `(code, message)`.
fn refused(c: &mut Connection, m: ControlMsg) -> (ErrorCode, String) {
    match c.control(m.clone()) {
        Err(ClientError::Daemon { code, message }) => (code, message),
        other => panic!("{m:?} was not refused: {other:?}"),
    }
}

/// What the daemon answers an attach to `name` on a new connection.
fn attach_error(owner: u32, name: &str) -> (ErrorCode, String) {
    let c = shared(owner).expect("hello");
    match c.attach(
        AttachRequest {
            kind: AttachKind::Existing(SessionTarget::Name(name.into())),
            params: attach_params(80, 24),
            detach_others: false,
        },
        Arc::new(NoWake),
    ) {
        Err(ClientError::Daemon { code, message }) => (code, message),
        Err(e) => panic!("attach {name}: {e:?}"),
        Ok(_) => panic!("attach {name} was let in"),
    }
}

/// The admin operations, each refused.
fn admin_refused(c: &mut Connection) {
    let w = || SessionTarget::Name("work".into());
    for m in [
        ControlMsg::KillSession { target: w() },
        ControlMsg::RenameSession {
            target: w(),
            name: "other".into(),
        },
        ControlMsg::DetachClients {
            target: w(),
            all_but_me: true,
        },
        ControlMsg::SetSizePolicy {
            target: w(),
            policy: SizePolicy::Largest,
        },
        ControlMsg::KillServer { confirm: true },
    ] {
        let (code, _) = refused(c, m);
        assert_eq!(code, ErrorCode::Forbidden);
    }
}

/// Attaches to `work` asking for read-write; the link and the first
/// layout's focused pane.
fn attach_work(
    c: Connection,
) -> (
    crabitty_session_client::AttachedSession,
    crabitty_core::layout::PaneId,
) {
    let link = c
        .attach(
            AttachRequest {
                kind: AttachKind::Existing(SessionTarget::Name("work".into())),
                params: attach_params(80, 24),
                detach_others: false,
            },
            Arc::new(NoWake),
        )
        .expect("attach");
    let until = Instant::now() + T;
    loop {
        for u in link.take_updates() {
            if let SessionUpdate::Layout(v) = u
                && let Some(p) = v.layout.focused_pane()
            {
                return (link, p);
            }
        }
        assert!(Instant::now() < until, "no layout");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits for an intent's outcome.
fn outcome(
    link: &crabitty_session_client::AttachedSession,
    id: crabitty_core::session::IntentId,
) -> IntentOutcome {
    let until = Instant::now() + T;
    loop {
        for u in link.take_updates() {
            if let SessionUpdate::IntentResult { id: got, outcome } = u
                && got == id
            {
                return outcome;
            }
        }
        assert!(Instant::now() < until, "no outcome");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn word(o: &IntentOutcome) -> &'static str {
    match o {
        IntentOutcome::Applied { .. } => "applied",
        IntentOutcome::Forbidden => "forbidden",
        _ => "other",
    }
}

/// One step of the run, as the account this binary runs as (see the
/// module's comment). Without the step variable it does nothing.
#[test]
#[ignore = "run by sharing_between_real_accounts as another account"]
fn guest_step() {
    let (Ok(step), Some(owner)) = (
        std::env::var(var("_STEP")),
        std::env::var(var("_OWNER"))
            .ok()
            .and_then(|u| u.parse().ok()),
    ) else {
        return;
    };
    let me = crabitty_sessiond::hardening::current_euid().unwrap_or(0);
    let _ = std::io::Write::flush(&mut std::io::stdout());
    match step.as_str() {
        // Serves a socket in the owner's folder name, made first.
        "squat" => {
            let base = crabitty_session_transport::share::base();
            let dir = crabitty_session_transport::share::dir_for(&base, owner);
            std::fs::create_dir(&dir).expect("the folder is free");
            let l = std::os::unix::net::UnixListener::bind(dir.join("s")).expect("bind");
            say("serving", "");
            for s in l.incoming() {
                drop(s);
            }
        }
        "unlisted" => {
            assert!(shared(owner).is_err(), "an unlisted account had a hello");
            say("refused", "");
        }
        "read-only" => {
            let mut c = shared(owner).expect("hello");
            assert!(!c.server().admin);
            assert_eq!(c.server().role_ceiling, Role::ReadOnly);
            let names: Vec<String> = c
                .list(false)
                .expect("list")
                .into_iter()
                .map(|s| s.name)
                .collect();
            assert_eq!(names, ["work"]);
            admin_refused(&mut c);
            let outside = attach_error(owner, "secret");
            let missing = attach_error(owner, "missing");
            assert_eq!(outside, missing, "outside the scope and missing differ");
            let (link, pane) = attach_work(c);
            if let Some(sink) = link.input_sink(pane) {
                sink.send(format!("touch /tmp/two-accounts-ro-{me}\r").into_bytes());
            }
            say("typed", "");
            std::thread::sleep(T);
        }
        "read-write" => {
            // One hello: `access allow --rw` returned only once the daemon
            // had applied the raised role, so the first connection after it
            // is read-write. Broken, the hello still says read-only (a run
            // on macOS showed it while the command answered before the
            // daemon had read the change).
            let mut c = shared(owner).expect("hello");
            assert_eq!(
                c.server().role_ceiling,
                Role::ReadWrite,
                "the hello right after `access allow --rw`"
            );
            assert!(!c.server().admin);
            admin_refused(&mut c);
            let (code, _) = refused(
                &mut c,
                ControlMsg::NewSession {
                    name: Some("mine".into()),
                    launch: Launch::default(),
                    size: None,
                    attach: None,
                },
            );
            assert_eq!(code, ErrorCode::Forbidden);
            let (link, pane) = attach_work(c);
            link.input_sink(pane)
                .expect("an input sink")
                .send(format!("touch /tmp/two-accounts-rw-{me}\r").into_bytes());
            say("typed", "");
            let id = link.send_intent(Intent::Split {
                pane: crabitty_session_proto::ids::PaneId(pane.0),
                axis: Axis::Horizontal,
                launch: Launch::default(),
            });
            // The split's outcome and the layout that shows the new pane
            // (the focused one) come in either order, so both are looked
            // for each time updates are taken: a wait for the outcome alone
            // drops a layout that came with it (a run showed this step
            // waiting for a second layout that never came).
            let until = Instant::now() + T;
            let (mut split, mut new) = (None, None);
            while split.is_none() || new.is_none() {
                for u in link.take_updates() {
                    match u {
                        SessionUpdate::IntentResult { id: got, outcome } if got == id => {
                            split = Some(outcome);
                        }
                        SessionUpdate::Layout(v) => {
                            if let Some(p) = v.layout.focused_pane()
                                && p != pane
                            {
                                new = Some(p);
                            }
                        }
                        _ => {}
                    }
                }
                assert!(
                    Instant::now() < until,
                    "the split's outcome: {:?}; a second pane: {}",
                    split.as_ref().map(word),
                    new.is_some()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let split = split.expect("the split's outcome");
            let new = new.expect("the new pane");
            say("split", word(&split));
            let id = link.send_intent(Intent::ClosePane {
                pane: crabitty_session_proto::ids::PaneId(new.0),
                confirmed: true,
            });
            say("close", word(&outcome(&link, id)));
            link.detach();
            say("done", "");
        }
        // Attached until the owner ends the access; says what the roster
        // names and when it is gone.
        "stay" => {
            let c = shared(owner).expect("hello");
            let (link, _) = attach_work(c);
            say("attached", "");
            let until = Instant::now() + T;
            let mut named = false;
            loop {
                for u in link.take_updates() {
                    match u {
                        SessionUpdate::Roster(members) if !named => {
                            if let Some(m) = members.iter().find(|m| m.who == RosterWho::Owner) {
                                say("roster", &m.label);
                                named = true;
                            }
                        }
                        SessionUpdate::Detached { .. } | SessionUpdate::Ended { .. } => {
                            say("gone", "");
                            return;
                        }
                        SessionUpdate::Connection(
                            crabitty_core::session::ConnectionState::Closed(_),
                        ) => {
                            say("gone", "");
                            return;
                        }
                        _ => {}
                    }
                }
                assert!(Instant::now() < until, "still attached");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // As the owner, on the private socket: whom the roster names.
        "roster" => {
            let ep = crabitty_session_transport::Endpoint {
                path: owner_socket(),
            };
            let t = crabitty_session_transport::connect_local(
                &ep,
                crabitty_session_transport::Autostart::Never,
            )
            .expect("the owner's socket");
            let c =
                Connection::open(t, HelloOptions::new(ClientKind::Test, "0.0.0")).expect("hello");
            let (link, _) = attach_work(c);
            let until = Instant::now() + T;
            loop {
                for u in link.take_updates() {
                    if let SessionUpdate::Roster(members) = u
                        && let Some(m) = members.iter().find(|m| m.who == RosterWho::Account)
                    {
                        say("account", &m.label);
                        // Attached a little longer than the daemon's
                        // second between two rosters to one client: a
                        // guest that had one less than a second ago is
                        // sent the next at the end of that second, made
                        // then, and the owner must still be in it.
                        std::thread::sleep(Duration::from_secs(2));
                        link.detach();
                        say("done", "");
                        return;
                    }
                }
                assert!(Instant::now() < until, "no other account in the roster");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // Another account at the owner's private socket: closed before a
        // hello, whatever root may do there.
        "private" => {
            let path = owner_socket();
            match std::os::unix::net::UnixStream::connect(&path) {
                Err(_) => say("refused", "connect"),
                Ok(st) => {
                    let peer = crabitty_session_transport::PeerInfo::root_guest(None);
                    let t = crabitty_session_transport::share::guest_transport(st, peer);
                    assert!(
                        Connection::open(t, HelloOptions::new(ClientKind::Test, "0.0.0")).is_err(),
                        "a third account had a hello on the private socket"
                    );
                    say("refused", "hello");
                }
            }
        }
        // Serves a socket of the daemon's name in a folder of this account's
        // own, and says when anything connects.
        "plant" => {
            let dir = PathBuf::from(format!("/tmp/two-accounts-plant-{me}"));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).expect("the planted folder");
            let l = std::os::unix::net::UnixListener::bind(
                dir.join(crabitty_session_client::root::socket_file_name()),
            )
            .expect("bind");
            say("serving", &dir.display().to_string());
            for s in l.incoming() {
                say("accepted", "");
                drop(s);
            }
        }
        // Ten connections that never say hello.
        "hold" => {
            let base = crabitty_session_transport::share::base();
            let held: Vec<_> = (0..10)
                .filter_map(|_| {
                    crabitty_session_transport::share::connect_shared(&base, owner).ok()
                })
                .collect();
            say("holding", &held.len().to_string());
            std::thread::sleep(T);
            drop(held);
        }
        other => panic!("no step {other}"),
    }
}
