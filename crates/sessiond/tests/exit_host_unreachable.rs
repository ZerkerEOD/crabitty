//! Exit tests 5 and 6 of spec 23.5: `host.unreachable` through a REAL relay
//! (the services repository's Go relay, built offline), between two REAL
//! daemons (the session executable's `daemon --foreground`, each in its
//! own private root with `<P>_SESSIOND_SOCKET`, a cleared environment and
//! the `test` channel), set up through their sockets with the real client
//! library: the host daemon enrols, the watcher daemon receives a watch
//! (`IdentityRequest` on the watcher, `WatchRequest` on the host,
//! `WatchInstall` on the watcher), heartbeats run every 1 s with a 3 s
//! deadline (`[relay]`, with `relay.allow_http_private` set for this test
//! only) and the watcher's long poll is shortened to 1 s
//! (`<P>_RELAY_POLL_WAIT`).
//!
//! - Test 5, `the_network_cut_raises_host_unreachable_then_recovered`: the
//!   host daemon runs in its own network namespace (an unprivileged user
//!   namespace mapped to root, so `ip link` works, with a nested user
//!   namespace mapping our own uid back, because the daemon refuses uid
//!   0). Its only way to the relay is a forwarder in that namespace (TCP
//!   on the namespace's loopback to the relay's Unix socket, which crosses
//!   network namespaces as a path); the watcher, outside, polls the relay
//!   over the host's loopback on the same port number. Taking the
//!   namespace's loopback down and killing the forwarder is the network
//!   failure. Skips with a message where unprivileged user namespaces,
//!   `ip` or `unshare --map-user` are not available (the CI container
//!   forbids them); test 6 then still runs.
//! - Test 6, `a_stopped_host_raises_host_unreachable_then_recovered` (the
//!   reduced variant, no namespaces): the host daemon is stopped with
//!   `SIGSTOP` (its heartbeats stop, the process stays) and continued with
//!   `SIGCONT`. This does NOT exercise a network failure.
//!
//! Both: the watcher's `test` channel receives `host.unreachable` within
//! deadline + poll + 2 s of the failure, `host.recovered` after it ends,
//! and nothing after a clean stop (`SIGTERM`: the daemon says `bye`).
//!
//! Needs the workspace binaries (`cargo build --workspace --bins`: the
//! session executable and the plugin tool, whose `net-fetch` helper makes
//! every relay exchange), a Go toolchain and the services repository
//! (`<P>_SERVICES_REPO`, else the sibling checkout) with its modules
//! vendored or in the Go cache; without them each test skips with a
//! `skipping:` line (and an entry in `<P>_TEST_SKIP_LOG`). Nothing leaves
//! this machine: the relay listens on 127.0.0.1 and a private Unix socket,
//! and the build runs with `GOPROXY=off`.

#![cfg(target_os = "linux")]

mod support;

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crabitty_session_client::{Connection, HelloOptions};
use crabitty_session_proto::msg::{ClientKind, ControlMsg, HeartbeatResult, WatchRequest};
use crabitty_session_transport::{Autostart, Endpoint, connect_local};
use crabitty_sessiond::testing::{built_binary, private_root};

/// Heartbeat interval and deadline of the host (seconds), and the
/// watcher's long-poll wait.
const INTERVAL_S: u64 = 1;
const DEADLINE_S: u64 = 3;
const POLL_S: u64 = 1;
/// Spec 23.5 item 5: `host.unreachable` within deadline + poll + 2 s.
const ALERT_WITHIN: Duration = Duration::from_secs(DEADLINE_S + POLL_S + 2);
/// Starting processes and the first exchanges on a loaded CI host.
const SLOW: Duration = Duration::from_secs(60);

const FORWARD_TEST: &str = "forwarder_child_process";

fn forward_variable() -> String {
    format!("{}_EXIT_FORWARD", crabitty_brand::ENV_PREFIX)
}

// ---------------------------------------------------------------- binaries

/// The session executable and the plugin tool beside it, or why not.
fn binaries() -> Result<PathBuf, String> {
    let exe = built_binary(crabitty_brand::SESSION_BINARY_NAME).ok_or_else(|| {
        format!(
            "{} is not built (`cargo build --workspace --bins` first)",
            crabitty_brand::SESSION_BINARY_NAME
        )
    })?;
    let tool = exe
        .parent()
        .map(|d| d.join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME));
    if !tool.as_deref().is_some_and(Path::is_file) {
        return Err(format!(
            "{} is not built beside {} (its net-fetch helper makes the relay exchanges)",
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
            exe.display()
        ));
    }
    Ok(exe)
}

/// `<ENV_PREFIX>_SERVICES_REPO`, else the sibling checkout
/// `<repository>/../<binary>-services`.
fn services_repo() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(format!("{}_SERVICES_REPO", crabitty_brand::ENV_PREFIX)) {
        let p = PathBuf::from(p);
        return p.join("cmd/relay").is_dir().then_some(p);
    }
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .parent()?
        .parent()?
        .join(format!("{}-services", crabitty_brand::BINARY_NAME));
    p.join("cmd/relay").is_dir().then_some(p)
}

/// Builds the Go relay offline once per test process, into the profile
/// directory beside the session executable (renamed into place, so
/// concurrent test processes never see a half-written file).
fn relay_binary(session_exe: &Path) -> Result<PathBuf, String> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let repo = services_repo().ok_or(
                "the services repository is not checked out beside this one \
                 (or <P>_SERVICES_REPO names no checkout with cmd/relay)",
            )?;
            let dir = session_exe
                .parent()
                .ok_or("no profile directory")?
                .join("phase5-relay");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let out = dir.join(format!(
                "{}.{}",
                crabitty_brand::RELAY_BINARY_NAME,
                std::process::id()
            ));
            let status = Command::new("go")
                .args(["build", "-trimpath", "-o"])
                .arg(&out)
                .arg("./cmd/relay")
                .current_dir(&repo)
                .env("GOPROXY", "off")
                .env("GOFLAGS", "")
                .env("GOTOOLCHAIN", "local")
                .env("CGO_ENABLED", "0")
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| format!("no Go toolchain ({e})"))?;
            if !status.status.success() || !out.is_file() {
                let _ = std::fs::remove_file(&out);
                let err = String::from_utf8_lossy(&status.stderr);
                return Err(format!(
                    "the relay did not build offline (modules not vendored or in the Go cache?): {}",
                    err.lines().take(3).collect::<Vec<_>>().join(" | ")
                ));
            }
            let fin = dir.join(crabitty_brand::RELAY_BINARY_NAME);
            std::fs::rename(&out, &fin).map_err(|e| e.to_string())?;
            Ok(fin)
        })
        .clone()
}

/// Everything a test needs, or the reason it skips.
fn prerequisites() -> Result<(PathBuf, PathBuf), String> {
    let exe = binaries()?;
    let relay = relay_binary(&exe)?;
    Ok((exe, relay))
}

// --------------------------------------------------------------- processes

/// A child process killed when dropped.
struct Proc(Child);

impl Proc {
    fn pid(&self) -> rustix::process::Pid {
        rustix::process::Pid::from_child(&self.0)
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn make_private_dir(p: &Path) {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .expect("private directory");
}

/// A private directory removed when dropped.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn wait_for(what: &str, limit: Duration, mut f: impl FnMut() -> bool, log: &dyn Fn() -> String) {
    let end = Instant::now() + limit;
    while !f() {
        assert!(
            Instant::now() < end,
            "{what}: not within {limit:?}\n{}",
            log()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The Go relay on 127.0.0.1 (and on a Unix socket when asked).
struct Relay {
    _proc: Proc,
    /// `http://127.0.0.1:<port>`.
    url: String,
    port: u16,
    log: PathBuf,
}

impl Relay {
    fn start(bin: &Path, dir: &Path, unix: Option<&Path>) -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let tokens = dir.join("tokens.txt");
        std::fs::write(&tokens, "exit-token-1\n").unwrap();
        std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600)).unwrap();
        let ready = dir.join("relay.ready");
        let log = dir.join("relay.log");
        let mut c = Command::new(bin);
        c.args(["serve", "--dev", "--listen", "127.0.0.1:0", "--rate", "0"]);
        if let Some(u) = unix {
            c.arg("--listen").arg(format!("unix:{}", u.display()));
        }
        let child = c
            .arg("--db")
            .arg(dir.join("relay.db"))
            .arg("--enroll-tokens")
            .arg(&tokens)
            .arg("--ready-file")
            .arg(&ready)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .expect("start the relay");
        let proc = Proc(child);
        let want = 1 + usize::from(unix.is_some());
        let mut tcp = None;
        let log2 = log.clone();
        wait_for(
            "the relay to listen",
            SLOW,
            || {
                let s = std::fs::read_to_string(&ready).unwrap_or_default();
                let lines: Vec<&str> = s.lines().filter(|l| !l.is_empty()).collect();
                tcp = lines
                    .iter()
                    .find(|l| !l.starts_with("unix:"))
                    .map(|l| (*l).to_owned());
                lines.len() >= want && tcp.is_some()
            },
            &|| std::fs::read_to_string(&log2).unwrap_or_default(),
        );
        let addr = tcp.unwrap();
        let port = addr
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .expect("a port in the ready file");
        assert!(
            addr.starts_with("127.0.0.1:"),
            "the relay must listen on loopback only: {addr}"
        );
        Self {
            _proc: proc,
            url: format!("http://127.0.0.1:{port}"),
            port,
            log,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

/// The `test` channel `t` and a rule for every host event; the relay's
/// test timings (spec 23.5 item 5).
fn config() -> String {
    format!(
        r#"shell.program = "/bin/sh"
shell_integration.enabled = false

[relay]
interval = "{INTERVAL_S}s"
deadline = "{DEADLINE_S}s"
# This test only: the relay is on loopback, which needs no opt-in, but the
# opt-in path must not break it (spec 23.5 item 5).
allow_http_private = true

[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "1000/s"
burst = 100
[[notify.rule]]
name = "host"
events = ["host.*"]
channels = ["t"]
"#
    )
}

/// A daemon's private root: home, XDG directories, its socket, its log.
struct Root {
    dir: Dir,
    socket: PathBuf,
}

impl Root {
    fn new() -> Self {
        let dir = private_root().expect("private root");
        for sub in ["home", "config", "state", "data", "cache", "run", "s"] {
            make_private_dir(&dir.join(sub));
        }
        let cfg = dir.join("config").join(crabitty_brand::DIR_NAME);
        make_private_dir(&cfg);
        std::fs::write(cfg.join("config.toml"), config()).expect("config");
        Self {
            socket: dir
                .join("s")
                .join(format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME)),
            dir: Dir(dir),
        }
    }

    fn path(&self, s: &str) -> PathBuf {
        self.dir.0.join(s)
    }

    /// The whole environment of the daemon (never the user's home,
    /// runtime directory, session bus or keyring).
    fn env(&self) -> Vec<(String, String)> {
        let d = |s: &str| self.path(s).display().to_string();
        let p = crabitty_brand::ENV_PREFIX;
        vec![
            ("HOME".into(), d("home")),
            ("XDG_CONFIG_HOME".into(), d("config")),
            ("XDG_STATE_HOME".into(), d("state")),
            ("XDG_DATA_HOME".into(), d("data")),
            ("XDG_CACHE_HOME".into(), d("cache")),
            ("XDG_RUNTIME_DIR".into(), d("run")),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("LANG".into(), "C.UTF-8".into()),
            ("SHELL".into(), "/bin/sh".into()),
            (
                format!("{p}_SESSIOND_SOCKET"),
                self.socket.display().to_string(),
            ),
            (format!("{p}_TEST_CHANNELS"), "1".into()),
            (
                crabitty_sessiond::relay::poll_wait_variable(),
                POLL_S.to_string(),
            ),
        ]
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.path("daemon.log")).unwrap_or_default()
    }

    /// Starts `daemon --foreground` here directly.
    fn spawn(&self, exe: &Path) -> Proc {
        let log = std::fs::File::create(self.path("daemon.log")).expect("daemon log");
        Proc(
            Command::new(exe)
                .args(["daemon", "--foreground"])
                .env_clear()
                .envs(self.env())
                .current_dir(self.path("home"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .expect("start a daemon"),
        )
    }

    /// A control connection (a `Ctl` client, admin on the local socket).
    fn connect(&self) -> Option<Connection> {
        let t = connect_local(
            &Endpoint {
                path: self.socket.clone(),
            },
            Autostart::Never,
        )
        .ok()?;
        Connection::open(t, HelloOptions::new(ClientKind::Ctl, "0.0.0")).ok()
    }

    fn wait_ready(&self, extra: &dyn Fn() -> String) -> Connection {
        let end = Instant::now() + SLOW;
        loop {
            if let Some(c) = self.connect() {
                return c;
            }
            assert!(
                Instant::now() < end,
                "the daemon did not answer within {SLOW:?}\ndaemon log:\n{}\n{}",
                self.log(),
                extra()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Lines of type `ty` the `test` channel `t` received.
    fn deliveries(&self, ty: &str) -> usize {
        let needle = format!("\"type\":\"{ty}\"");
        std::fs::read_to_string(
            self.path("state")
                .join(crabitty_brand::DIR_NAME)
                .join("sessiond")
                .join("test-channels")
                .join("t.jsonl"),
        )
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&needle))
        .count()
    }
}

fn control(c: &mut Connection, m: ControlMsg) -> ControlMsg {
    let what = format!("{m:?}");
    c.control(m)
        .unwrap_or_else(|e| panic!("{}: {e}", what.split(['{', '(']).next().unwrap_or("")))
}

/// Enrols the host, waits for an accepted heartbeat, and installs a watch
/// of the host on the watcher.
fn enrol_and_watch(
    host: &Root,
    watcher: &Root,
    relay: &Relay,
    url: &str,
    logs: &dyn Fn() -> String,
) {
    let mut h = host.wait_ready(logs);
    let r = control(
        &mut h,
        ControlMsg::RelayEnroll {
            url: url.to_owned(),
            token: "exit-token-1".into(),
        },
    );
    assert_eq!(r, ControlMsg::Done, "{r:?}");
    wait_for(
        "a heartbeat accepted by the relay",
        SLOW,
        || {
            matches!(
                control(&mut h, ControlMsg::RelayStatus),
                ControlMsg::RelayStatusReply(s)
                    if matches!(s.enrollment.as_ref().map(|e| &e.last), Some(HeartbeatResult::Ok { .. }))
            )
        },
        &|| format!("{}\nrelay log:\n{}", logs(), relay.log()),
    );
    let mut w = watcher.wait_ready(logs);
    let ControlMsg::IdentityKey { public, .. } = control(&mut w, ControlMsg::IdentityRequest)
    else {
        panic!("no identity from the watcher");
    };
    let ControlMsg::WatchGranted(g) = control(
        &mut h,
        ControlMsg::WatchRequest(WatchRequest {
            device_key: public,
            watcher_label: "exit-watcher".into(),
        }),
    ) else {
        panic!("no watch granted");
    };
    assert_eq!(g.deadline_s, DEADLINE_S as u32);
    assert_eq!(
        control(&mut w, ControlMsg::WatchInstall { granted: g }),
        ControlMsg::Done
    );
    // A few polls of an empty inbox raise nothing.
    std::thread::sleep(Duration::from_secs(DEADLINE_S));
    assert_eq!(watcher.deliveries("host.unreachable"), 0, "{}", logs());
    assert_eq!(watcher.deliveries("host.recovered"), 0, "{}", logs());
}

/// Waits for the watcher's `n`-th delivery of `ty`, returning how long it
/// took from `since`.
fn delivered(
    watcher: &Root,
    ty: &str,
    n: usize,
    since: Instant,
    limit: Duration,
    logs: &dyn Fn() -> String,
) -> Duration {
    wait_for(
        &format!("the watcher's {ty} #{n}"),
        limit,
        || watcher.deliveries(ty) >= n,
        logs,
    );
    since.elapsed()
}

/// The clean stop: `SIGTERM`, the daemon says `bye`, and after the
/// deadline nothing more reaches the watcher.
fn clean_stop_raises_nothing(host: &mut Option<Proc>, watcher: &Root, logs: &dyn Fn() -> String) {
    let mut p = host.take().expect("the host daemon");
    rustix::process::kill_process(p.pid(), rustix::process::Signal::TERM).expect("SIGTERM");
    let end = Instant::now() + SLOW;
    loop {
        if let Some(s) = p.0.try_wait().expect("wait") {
            assert!(s.success(), "the host daemon stopped with {s}\n{}", logs());
            break;
        }
        assert!(
            Instant::now() < end,
            "the host daemon did not stop\n{}",
            logs()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    std::thread::sleep(Duration::from_secs(DEADLINE_S + POLL_S + 2));
    assert_eq!(watcher.deliveries("host.unreachable"), 1, "{}", logs());
    assert_eq!(watcher.deliveries("host.recovered"), 1, "{}", logs());
}

// ------------------------------------------------------------------ test 6

/// Spec 23.5 item 6, the reduced variant: `SIGSTOP` and `SIGCONT` of the
/// host daemon (no network failure is exercised).
#[test]
fn a_stopped_host_raises_host_unreachable_then_recovered() {
    const NAME: &str = "exit_host_unreachable (reduced variant 6, SIGSTOP)";
    let (exe, relay_bin) = match prerequisites() {
        Ok(p) => p,
        Err(why) => return support::skip(NAME, &why),
    };
    let rdir = Dir(private_root().expect("private root"));
    let relay = Relay::start(&relay_bin, &rdir.0, None);
    let host = Root::new();
    let watcher = Root::new();
    let mut host_proc = Some(host.spawn(&exe));
    let _watcher_proc = watcher.spawn(&exe);
    let logs = || {
        format!(
            "host daemon log:\n{}\nwatcher daemon log:\n{}\nrelay log:\n{}",
            host.log(),
            watcher.log(),
            relay.log()
        )
    };
    enrol_and_watch(&host, &watcher, &relay, &relay.url, &logs);

    let pid = host_proc.as_ref().unwrap().pid();
    rustix::process::kill_process(pid, rustix::process::Signal::STOP).expect("SIGSTOP");
    let t = delivered(
        &watcher,
        "host.unreachable",
        1,
        Instant::now(),
        ALERT_WITHIN,
        &logs,
    );
    eprintln!("host.unreachable {t:?} after SIGSTOP (bound {ALERT_WITHIN:?})");
    rustix::process::kill_process(pid, rustix::process::Signal::CONT).expect("SIGCONT");
    let t = delivered(&watcher, "host.recovered", 1, Instant::now(), SLOW, &logs);
    eprintln!("host.recovered {t:?} after SIGCONT");
    assert_eq!(watcher.deliveries("host.unreachable"), 1, "{}", logs());

    clean_stop_raises_nothing(&mut host_proc, &watcher, &logs);
}

// ------------------------------------------------------------------ test 5

/// Why the namespaces of test 5 cannot be made here, if they cannot.
fn namespaces_unavailable() -> Option<String> {
    let uid = rustix::process::getuid().as_raw();
    let gid = rustix::process::getgid().as_raw();
    let out = Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--", "sh", "-c"])
        .arg(format!(
            "ip link set lo up && unshare --map-user={uid} --map-group={gid} -- true"
        ))
        .env_clear()
        .env("PATH", "/usr/sbin:/sbin:/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    match out {
        Err(e) => Some(format!("no unshare ({e})")),
        Ok(o) if o.status.success() => None,
        Ok(o) => Some(format!(
            "`unshare --user --map-root-user --net` with `ip` and `unshare --map-user` failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        )),
    }
}

/// The script run as root of the new user and network namespace: the
/// loopback up, the forwarder, the host daemon (as our own uid again, in
/// a nested user namespace sharing the network namespace), then the cut
/// and the restore when the test asks (files `cut` and `restore`).
const NETNS_SCRIPT: &str = r#"
set -u
ip link set lo up || exit 90
start_fwd() {
    rm -f "$D/fwd.ready"
    "$TEST_EXE" --exact "$FWD_TEST" --ignored --nocapture --test-threads=1 >>"$D/fwd.log" 2>&1 &
    echo $! > "$D/fwd.pid"
}
start_fwd
unshare --map-user="$OUTER_UID" --map-group="$OUTER_GID" -- "$SESSION_EXE" daemon --foreground 2>>"$DAEMON_LOG" &
echo $! > "$D/host.pid"
while [ ! -e "$D/cut" ]; do sleep 0.05; done
ip link set lo down
kill "$(cat "$D/fwd.pid")"
echo > "$D/cut.done"
while [ ! -e "$D/restore" ]; do sleep 0.05; done
ip link set lo up
start_fwd
echo > "$D/restore.done"
wait "$(cat "$D/host.pid")"
"#;

/// Spec 23.5 item 5: the host's network namespace loses its only link.
#[test]
fn the_network_cut_raises_host_unreachable_then_recovered() {
    const NAME: &str = "exit_host_unreachable (test 5, network namespaces)";
    if let Some(why) = namespaces_unavailable() {
        return support::skip(
            NAME,
            &format!(
                "needs unprivileged user namespaces, iproute2 and util-linux 2.38 or later ({why}); \
                 the reduced variant 6 runs instead"
            ),
        );
    }
    let (exe, relay_bin) = match prerequisites() {
        Ok(p) => p,
        Err(why) => return support::skip(NAME, &why),
    };
    let d = Dir(private_root().expect("private root"));
    let sock = d.0.join("relay.sock");
    let relay = Relay::start(&relay_bin, &d.0, Some(&sock));
    let host = Root::new();
    let watcher = Root::new();
    let _watcher_proc = watcher.spawn(&exe);

    // The namespace: its environment is the host daemon's plus the
    // script's own values (paths only; nothing is interpolated).
    let test_exe = std::env::current_exe().expect("this test executable");
    let ns = Command::new("unshare")
        .args([
            "--user",
            "--map-root-user",
            "--net",
            "--",
            "sh",
            "-c",
            NETNS_SCRIPT,
        ])
        .env_clear()
        .envs(host.env())
        .env("PATH", "/usr/sbin:/sbin:/usr/bin:/bin")
        .env("D", &d.0)
        .env("TEST_EXE", &test_exe)
        .env("FWD_TEST", FORWARD_TEST)
        .env("SESSION_EXE", &exe)
        .env("DAEMON_LOG", host.path("daemon.log"))
        .env("OUTER_UID", rustix::process::getuid().as_raw().to_string())
        .env("OUTER_GID", rustix::process::getgid().as_raw().to_string())
        .env(
            forward_variable(),
            format!(
                "127.0.0.1:{}\t{}\t{}",
                relay.port,
                sock.display(),
                d.0.join("fwd.ready").display()
            ),
        )
        .current_dir(host.path("home"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(d.0.join("ns.log")).unwrap())
        .spawn()
        .expect("unshare");
    let mut ns = Some(Proc(ns));
    let logs = || {
        format!(
            "host daemon log:\n{}\nwatcher daemon log:\n{}\nrelay log:\n{}\nnamespace log:\n{}\nforwarder log:\n{}",
            host.log(),
            watcher.log(),
            relay.log(),
            std::fs::read_to_string(d.0.join("ns.log")).unwrap_or_default(),
            std::fs::read_to_string(d.0.join("fwd.log")).unwrap_or_default(),
        )
    };
    wait_for(
        "the forwarder",
        SLOW,
        || d.0.join("fwd.ready").is_file(),
        &logs,
    );
    // The host daemon is reached through its socket (a pathname Unix
    // socket crosses network namespaces) and the relay at the same port
    // number on each side's loopback.
    enrol_and_watch(&host, &watcher, &relay, &relay.url, &logs);

    std::fs::write(d.0.join("cut"), b"").unwrap();
    wait_for("the cut", SLOW, || d.0.join("cut.done").is_file(), &logs);
    let t = delivered(
        &watcher,
        "host.unreachable",
        1,
        Instant::now(),
        ALERT_WITHIN,
        &logs,
    );
    eprintln!("host.unreachable {t:?} after the cut (bound {ALERT_WITHIN:?})");
    std::fs::write(d.0.join("restore"), b"").unwrap();
    wait_for(
        "the restore",
        SLOW,
        || d.0.join("restore.done").is_file(),
        &logs,
    );
    let t = delivered(&watcher, "host.recovered", 1, Instant::now(), SLOW, &logs);
    eprintln!("host.recovered {t:?} after the restore");
    assert_eq!(watcher.deliveries("host.unreachable"), 1, "{}", logs());

    // The clean stop: the daemon (in the nested namespace; same pid
    // namespace) is stopped with SIGTERM and says `bye`.
    let pid: i32 = std::fs::read_to_string(d.0.join("host.pid"))
        .expect("the host daemon's pid")
        .trim()
        .parse()
        .expect("a pid");
    let pid = rustix::process::Pid::from_raw(pid).expect("a pid above 0");
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).expect("SIGTERM");
    let mut sh = ns.take().unwrap();
    let end = Instant::now() + SLOW;
    while sh.0.try_wait().expect("wait").is_none() {
        assert!(
            Instant::now() < end,
            "the namespace did not end\n{}",
            logs()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    std::thread::sleep(Duration::from_secs(DEADLINE_S + POLL_S + 2));
    assert_eq!(watcher.deliveries("host.unreachable"), 1, "{}", logs());
    assert_eq!(watcher.deliveries("host.recovered"), 1, "{}", logs());
    assert!(
        !host.log().contains("panicked"),
        "the host daemon panicked\n{}",
        logs()
    );
}

/// `netns-forward` (spec 23.5 item 5): run by the namespace script as this
/// test executable with `<P>_EXIT_FORWARD=<tcp addr>\t<unix path>\t<ready
/// file>`; splices every TCP connection to the Unix socket. Does nothing
/// without the variable (it is ignored in ordinary runs).
#[test]
#[ignore = "a helper process of the network-namespace exit test"]
fn forwarder_child_process() {
    let Ok(spec) = std::env::var(forward_variable()) else {
        return;
    };
    let mut parts = spec.split('\t');
    let (Some(listen), Some(target), Some(ready)) = (parts.next(), parts.next(), parts.next())
    else {
        panic!("malformed forwarder specification");
    };
    let l = TcpListener::bind(listen).expect("bind the forwarder");
    std::fs::write(ready, b"").expect("ready file");
    for s in l.incoming() {
        let Ok(tcp) = s else { continue };
        let Ok(unix) = UnixStream::connect(target) else {
            continue;
        };
        let (Ok(tcp2), Ok(unix2)) = (tcp.try_clone(), unix.try_clone()) else {
            continue;
        };
        std::thread::spawn(move || pump(tcp, unix));
        std::thread::spawn(move || pump_back(unix2, tcp2));
    }
}

fn pump(mut from: TcpStream, mut to: UnixStream) {
    let mut b = [0u8; 16 << 10];
    while let Ok(n) = from.read(&mut b) {
        if n == 0 || to.write_all(&b[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Write);
}

fn pump_back(mut from: UnixStream, mut to: TcpStream) {
    let mut b = [0u8; 16 << 10];
    while let Ok(n) = from.read(&mut b) {
        if n == 0 || to.write_all(&b[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Write);
}
