//! Hooks end to end (remote-sessions spec 16.1 to 16.3, 8.1 `ctl hook`,
//! 12.2 `plugin:<id>/<name>` events): the session executable's real
//! `ctl hook` command, a test daemon with its own services (the headless
//! plugin host, the event bus with a `test` channel) and a real plugin
//! component (`tests/fixtures/hook-plugin`, committed as `hook.wasm`).
//!
//! The plugin is installed the way the plugin tool installs a local
//! package (the installer, untrusted allowed, `events.emit` granted at
//! install), so the daemon finds it by scanning its data directory. The
//! component is compiled in this process (the daemon would run the plugin
//! tool beside its executable, which a test build does not have).
//!
//! The executable runs in two places: typed into a real `/bin/sh` pane of
//! the daemon (its environment names the daemon and the pane; the daemon
//! verifies the caller's parent chain), and spawned by this test outside
//! any pane with the socket override. Every directory is private to the
//! test; nothing reaches the user's daemon, bus or keyring.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_plugin_host::seams::Compiler;
use hermitty_session_proto::ids::PaneId;
use hermitty_session_proto::intent::Launch;
use hermitty_session_proto::msg::{ClientKind, ControlMsg, Role};
use hermitty_sessiond::msg::{ActorMsg, HookCall, HookReplyTx};
use hermitty_sessiond::testing::{TestConn, TestDaemon, TestOptions, attach_params, private_root};

const PLUGIN: &str = "dev.example.hooktest";

/// Largest hook payload and reply (spec 16.3).
const MAX: usize = 1 << 20;

/// How long a hook may take at most here: the first call activates the
/// plugin, which compiles the component (Cranelift, in a debug build).
const SLOW: Duration = Duration::from_secs(180);

/// Rules sending plugin events (only) to the `test` channel `t`.
const NOTIFY: &str = r#"
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.rule]]
name = "plugins"
events = ["plugin:*"]
channels = ["t"]
"#;

// ------------------------------------------------------------------ setup

/// Compiles components in this process with the plugin host's engine
/// configuration; each distinct component once per test process.
struct InProcess;

impl Compiler for InProcess {
    fn compile(&self, input: &Path, output: &Path) -> Result<(), String> {
        static MEMO: Mutex<Option<HashMap<Vec<u8>, Vec<u8>>>> = Mutex::new(None);
        let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
        let mut memo = MEMO
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let memo = memo.get_or_insert_default();
        let out = match memo.get(&bytes) {
            Some(o) => o.clone(),
            None => {
                let engine = wasmtime::Engine::new(&hermitty_plugin_host::runtime::engine_config())
                    .map_err(|e| e.to_string())?;
                let o = engine
                    .precompile_component(&bytes)
                    .map_err(|e| format!("{e:?}"))?;
                memo.insert(bytes, o.clone());
                o
            }
        };
        let tmp = output.with_extension("tmp");
        std::fs::write(&tmp, out).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, output).map_err(|e| e.to_string())
    }
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hook-plugin")
}

/// The session executable cargo built for these tests (`target/<profile>/`,
/// beside the `deps/` directory this test runs from).
fn session_exe() -> PathBuf {
    let me = std::env::current_exe().unwrap();
    let dir = me.parent().unwrap();
    let dir = if dir.ends_with("deps") {
        dir.parent().unwrap()
    } else {
        dir
    };
    let exe = dir.join(format!(
        "{}{}",
        hermitty_brand::SESSION_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ));
    assert!(exe.is_file(), "no session executable at {}", exe.display());
    exe
}

fn env_name(name: &str) -> String {
    format!("{}_{name}", hermitty_brand::ENV_PREFIX)
}

/// Installs the test plugin into the store of a test daemon rooted at
/// `root` (the daemon's data, state and cache directories), as `+plugin
/// install --allow-untrusted FILE` does, with `events.emit` granted.
fn install(root: &Path) {
    use hermitty_plugin_package::archive::{PackEntry, pack};
    use hermitty_plugin_package::store::{Installer as _, Layout};
    let mut private = std::fs::DirBuilder::new();
    {
        use std::os::unix::fs::DirBuilderExt as _;
        private.mode(0o700).recursive(true);
    }
    private.create(root.join("state")).unwrap();
    let file = |p: &str| std::fs::read(fixture().join(p)).unwrap();
    let package = pack(&[
        PackEntry {
            path: "plugin.toml".into(),
            data: file("plugin.toml"),
            executable: false,
        },
        PackEntry {
            path: "hook.wasm".into(),
            data: file("hook.wasm"),
            executable: false,
        },
    ])
    .unwrap();
    let layout = Layout {
        data: root.join("data"),
        state: root.join("state"),
        cache: root.join("cache"),
        config: root.to_path_buf(),
        bundled: None,
    };
    let mut installer = hermitty_plugin_package::installer::FsInstaller::open(layout).unwrap();
    installer.set_allow_untrusted(true);
    let staged = installer.stage(&package, None).unwrap();
    installer
        .commit(
            staged,
            &[hermitty_plugin_api::Capability::parse("events.emit").unwrap()],
        )
        .unwrap();
}

/// A test daemon with services, the plugin installed and the plugin rules;
/// its root is removed on drop.
struct Fixture {
    td: Option<TestDaemon>,
    root: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.td.take());
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn start() -> Self {
        let root = private_root().unwrap();
        install(&root);
        let td = TestDaemon::start_with(TestOptions {
            services: true,
            config_toml: NOTIFY.into(),
            root: Some(root.clone()),
            plugin_compiler: Some(Arc::new(InProcess)),
            ..TestOptions::default()
        })
        .unwrap();
        Self { td: Some(td), root }
    }

    fn td(&self) -> &TestDaemon {
        self.td.as_ref().unwrap()
    }

    /// A private working directory for files the pane reads and writes.
    fn work(&self) -> PathBuf {
        let w = self.root.join("w");
        std::fs::create_dir_all(&w).unwrap();
        w
    }

    /// The `plugin:<id>/x` events the test channel received, as JSON lines.
    fn events(&self) -> Vec<String> {
        std::fs::read_to_string(
            self.td()
                .state_dir()
                .join("sessiond")
                .join("test-channels")
                .join("t.jsonl"),
        )
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&format!("plugin:{PLUGIN}/x")))
        .map(str::to_owned)
        .collect()
    }

    /// Waits for `n` events at least.
    fn wait_events(&self, n: usize) -> Vec<String> {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let e = self.events();
            if e.len() >= n || Instant::now() > until {
                return e;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A new attached session with a real `/bin/sh` pane.
fn session(c: &TestConn) -> PaneId {
    c.send(ControlMsg::NewSession {
        name: Some("hooks".into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    let ControlMsg::Attached { panes, .. } =
        c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    panes[0].pane
}

fn quote(p: &Path) -> String {
    let s = p.to_str().unwrap();
    assert!(!s.contains('\''), "{s}");
    format!("'{s}'")
}

/// Waits for a file the pane writes last (renamed into place).
fn wait_file(p: &Path, timeout: Duration) -> Option<String> {
    let until = Instant::now() + timeout;
    while Instant::now() < until {
        if let Ok(s) = std::fs::read_to_string(p) {
            return Some(s);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

/// Runs `ctl hook PLUGIN <args>` with `payload` on standard input inside
/// the pane's shell: its exit code and standard output.
fn hook_in_pane(
    f: &Fixture,
    c: &TestConn,
    pane: PaneId,
    tag: &str,
    args: &str,
    payload: &[u8],
) -> (i32, Vec<u8>) {
    let w = f.work();
    let (input, out, rc) = (
        w.join(format!("{tag}.in")),
        w.join(format!("{tag}.out")),
        w.join(format!("{tag}.rc")),
    );
    std::fs::write(&input, payload).unwrap();
    let line = format!(
        "{exe} ctl hook {PLUGIN} {args} <{i} >{o} 2>/dev/null; echo $? >{r}.t; mv {r}.t {r}\n",
        exe = quote(&session_exe()),
        i = quote(&input),
        o = quote(&out),
        r = quote(&rc),
    );
    c.input(pane, line.as_bytes()).unwrap();
    let code = wait_file(&rc, SLOW).unwrap_or_else(|| panic!("{tag}: the hook never ended"));
    (code.trim().parse().unwrap(), std::fs::read(&out).unwrap())
}

/// The session executable outside any pane: `ctl hook PLUGIN echo` with
/// `payload`, the daemon named by the socket override (`socket`) and
/// `<P>_PANE` set to `pane` when given. Exit code, standard output and how
/// long it took.
fn hook_outside(
    socket: &Path,
    pane: Option<PaneId>,
    payload: &[u8],
) -> (Option<i32>, Vec<u8>, Duration) {
    use std::io::Write as _;
    let mut cmd = Command::new(session_exe());
    cmd.args(["ctl", "hook", PLUGIN, "echo"])
        .env_remove(env_name("SESSION"))
        .env_remove(env_name("PANE"))
        .env(env_name("SESSIOND_SOCKET"), socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(p) = pane {
        cmd.env(env_name("PANE"), p.0.to_string());
    }
    let start = Instant::now();
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let payload = payload.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&payload);
    });
    let out = child.wait_with_output().unwrap();
    let _ = writer.join();
    (out.status.code(), out.stdout, start.elapsed())
}

/// A hook call posted to the daemon as a connection reader posts it:
/// the reply, or `None` for "no decision".
fn post_hook(td: &TestDaemon, c: &TestConn, pane: PaneId, pid: u32) -> Option<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    td.handle().post(ActorMsg::Hook(
        HookCall {
            conn: c.id,
            plugin: PLUGIN.into(),
            args: vec!["echo".into()],
            payload: b"direct".to_vec(),
            pane: Some(pane),
            verified: false,
            pid: Some(pid),
        },
        HookReplyTx(tx),
    ));
    rx.recv_timeout(SLOW).ok().flatten()
}

// ------------------------------------------------------------------ tests

#[test]
fn a_hook_from_a_pane_gets_the_plugins_reply_and_raises_its_event() {
    let f = Fixture::start();
    let c = f.td().connect();
    let pane = session(&c);
    let payload = br#"{"hook_event_name":"Stop","cwd":"/tmp"}"#;
    let (code, out) = hook_in_pane(&f, &c, pane, "a", "echo", payload);
    assert_eq!(code, 0);
    assert_eq!(out, [b"reply:".as_slice(), payload].concat());
    // The plugin's `events2.emit` reached the bus as `plugin:<id>/x`, and
    // the rule `plugin:*` sent it to the test channel (spec 12.2, 14.1).
    let events = f.wait_events(1);
    assert_eq!(events.len(), 1, "{events:?}");
    let e = &events[0];
    assert!(e.contains("\"verified\":true"), "{e}");
    assert!(e.contains(&format!("\"plugin:{PLUGIN}\"")), "origin: {e}");
    // An argument the plugin reads: a reply of exactly 1 MiB comes back.
    let (code, out) = hook_in_pane(&f, &c, pane, "full", "echo full", b"{}");
    assert_eq!(code, 0);
    assert_eq!(out.len(), MAX, "a 1 MiB reply fits");
    assert!(out.starts_with(b"reply:rrr"));
}

#[test]
fn payloads_up_to_the_cap_reach_the_plugin_and_larger_ones_fail_open() {
    let f = Fixture::start();
    let c = f.td().connect();
    let pane = session(&c);
    // Exactly 1 MiB: spec 16.3 allows it, so the whole call must fit the
    // protocol's caps (the message carries more than the payload).
    let mut big = vec![b'p'; MAX];
    big[MAX - 16..].copy_from_slice(b"0123456789abcdef");
    let (code, out) = hook_in_pane(&f, &c, pane, "max", "echo", &big);
    assert_eq!(code, 0);
    assert_eq!(out, format!("reply:{MAX}:0123456789abcdef").into_bytes());
    // Just under: the same.
    let (code, out) = hook_in_pane(&f, &c, pane, "under", "echo", &big[1..]);
    assert_eq!(code, 0);
    assert_eq!(
        out,
        format!("reply:{}:0123456789abcdef", MAX - 1).into_bytes()
    );
    // One byte over: no decision, nothing printed, exit 0; the plugin is
    // never called (no third event).
    big.push(b'!');
    let (code, out) = hook_in_pane(&f, &c, pane, "over", "echo", &big);
    assert_eq!((code, out.as_slice()), (0, b"".as_slice()));
    // A small call afterwards still works (the daemon serves on).
    let (code, out) = hook_in_pane(&f, &c, pane, "after", "echo", b"ok");
    assert_eq!((code, out.as_slice()), (0, b"reply:ok".as_slice()));
    let events = f.wait_events(3);
    assert_eq!(events.len(), 3, "{events:?}");
}

#[test]
fn outside_a_pane_there_is_no_decision() {
    let f = Fixture::start();
    let c = f.td().connect();
    let pane = session(&c);
    // No pane named: unverified, the plugin declines.
    let (code, out, _) = hook_outside(&f.td().socket, None, b"{}");
    assert_eq!((code, out.as_slice()), (Some(0), b"".as_slice()));
    // A pane named that this process does not run in: the parent walk
    // does not reach its shell, so the call is unverified too.
    let (code, out, _) = hook_outside(&f.td().socket, Some(pane), b"{}");
    assert_eq!((code, out.as_slice()), (Some(0), b"".as_slice()));
    // Both calls reached the plugin, marked unverified (its events say so):
    // the decision was the plugin's, the flag the daemon's.
    let events = f.wait_events(2);
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(
        events.iter().all(|e| e.contains("\"verified\":false")),
        "{events:?}"
    );
}

#[test]
fn read_only_callers_get_no_decision() {
    let f = Fixture::start();
    let td = f.td();
    let c = td.connect();
    let pane = session(&c);
    // The pane's shell's pid (the call below names the shell itself, which
    // verifies: the walk starts at the shell).
    let w = f.work();
    let pidfile = w.join("pid");
    c.input(
        pane,
        format!("echo $$ >{p}.t; mv {p}.t {p}\n", p = quote(&pidfile)).as_bytes(),
    )
    .unwrap();
    let pid: u32 = wait_file(&pidfile, Duration::from_secs(30))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // A read-write caller gets the plugin's answer (the control case).
    assert_eq!(post_hook(td, &c, pane, pid), Some(b"reply:direct".to_vec()));
    // A read-only ceiling (spec 7.3, 16.3): no decision, and the plugin is
    // never asked.
    let ro = td.connect_as(
        ClientKind::Ctl,
        hermitty_session_proto::features::OFFERED,
        Role::ReadOnly,
    );
    assert_eq!(post_hook(td, &ro, pane, pid), None);
    // A read-write ceiling attached read-only: the same.
    let viewer = td.connect();
    let mut params = attach_params(80, 24);
    params.role = Role::ReadOnly;
    viewer.send(ControlMsg::Attach {
        target: hermitty_session_proto::msg::SessionTarget::Name("hooks".into()),
        params,
    });
    viewer.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    assert_eq!(post_hook(td, &viewer, pane, pid), None);
    // Only the read-write call raised an event.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.wait_events(1).len(), 1);
}

#[test]
fn a_stopped_daemon_means_no_decision_at_once() {
    let mut f = Fixture::start();
    let socket = f.td().socket.clone();
    let td = f.td.take().unwrap();
    td.stop();
    let (code, out, took) = hook_outside(&socket, None, b"{}");
    assert_eq!((code, out.as_slice()), (Some(0), b"".as_slice()));
    assert!(took < Duration::from_secs(5), "{took:?}");
    // `<P>_SESSION` naming the stopped daemon (a pane of it): the same.
    let session = OsString::from(format!("{},1,1", socket.display()));
    let start = Instant::now();
    let out = Command::new(session_exe())
        .args(["ctl", "hook", PLUGIN, "echo"])
        .env_remove(env_name("SESSIOND_SOCKET"))
        .env(env_name("SESSION"), session)
        .env(env_name("PANE"), "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        (out.status.code(), out.stdout.as_slice()),
        (Some(0), b"".as_slice())
    );
    assert!(start.elapsed() < Duration::from_secs(5));
}
