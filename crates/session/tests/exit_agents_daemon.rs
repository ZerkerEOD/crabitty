//! `exit_agents` in a full daemon (remote-sessions spec 23.5 item 8,
//! fixture mode, no real agent; spec 16.3 and 17.4): the bundled agents
//! service plugin, staged as the bundled plugins are
//! (`<bundled>/<plugin id>/plugin.toml` and its entry), started by a real
//! test daemon's headless plugin host through the real supervisor, the
//! plugin tool's sandbox launcher and the broker, with a private `~`.
//!
//! The session executable's `ctl hook` runs inside a real `/bin/sh` pane
//! of that daemon, so the daemon's walk up the parents of the calling
//! process (`/proc` on Linux, the kernel's process facts on macOS) verifies
//! it. Plugin
//! channels are opened through the daemon's own channel routing
//! (`PluginsPort::channel`, what a connection reader calls) with the
//! client's attachment role.
//!
//! Covered: a permission request held while a read-write client watches
//! and answered allow and deny; a read-only client's answer dropped by the
//! daemon (counted, never reaching the plugin) and no request offered to
//! it; a permission request timing out to "no decision"; Codex's `notify`
//! with its event JSON over 4 KiB as an argument and the pane's terminal as
//! standard input (`ctl hook` must neither read the terminal nor refuse
//! the argument).
//!
//! Needs the workspace binaries (`just test` builds them: the plugin tool
//! and the plugin's executable); without them, or where the sandbox cannot
//! start a service plugin, the tests skip with a `skipping:` message.
//! Every directory is private to the test; nothing reaches the user's
//! daemon, home, agent directories, bus or keyring.
//!
//! On macOS what would be broken here is the same: a permission request
//! answered by nobody or by the wrong client, or a hook whose caller the
//! daemon cannot place in its pane.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_plugin_agents::schema::{ClientMsg, Outcome, ServerMsg, State};
use crabitty_session_proto::ids::{ClientId, PaneId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{
    AttachParams, ControlMsg, Message, PluginMsg, Role, SessionTarget,
};
use crabitty_sessiond::msg::{ChannelMsg, PluginsPort};
use crabitty_sessiond::testing::{
    TestConn, TestDaemon, TestEvent, TestOptions, attach_params, built_binary, private_root,
};

const ID: &str = "io.zerkersec.agents";
const SID: &str = "5f2c1d7e-8a9b-4c3d-9e0f-1a2b3c4d5e6f";
const KEY: &str = "claude:5f2c1d7e-8a9b-4c3d-9e0f-1a2b3c4d5e6f";
const CODEX_SID: &str = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
const SESSION: &str = "agents";

/// Starting a sandboxed process and a hook's round trip on a loaded CI
/// host: generous, and only ever reached on failure.
const SLOW: Duration = Duration::from_secs(120);

/// Plugin events (only) to the `test` channel `t`.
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

fn plugin_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/agents")
}

fn fixture(p: &str) -> Vec<u8> {
    std::fs::read(plugin_dir().join("tests/fixtures").join(p)).unwrap()
}

/// The session executable cargo built for these tests.
fn session_exe() -> PathBuf {
    let exe = built_binary(crabitty_brand::SESSION_BINARY_NAME)
        .expect("cargo builds the session executable for its own tests");
    assert!(exe.is_file());
    exe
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

/// Lays out the bundled agents plugin as the staging script does:
/// `<dir>/<id>/plugin.toml` and the manifest's entry (the same on Linux and
/// macOS).
fn stage(dir: &Path, exe: &Path) {
    let manifest = std::fs::read_to_string(plugin_dir().join("plugin.toml")).unwrap();
    let out = dir.join(ID);
    std::fs::create_dir_all(out.join("bin")).unwrap();
    std::fs::write(out.join("plugin.toml"), &manifest).unwrap();
    let entry = out.join("bin/agents");
    std::fs::copy(exe, &entry).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A hook running in the pane, its files.
struct Running {
    out: PathBuf,
    rc: PathBuf,
    started: Instant,
}

impl Running {
    fn done(&self) -> bool {
        self.rc.is_file()
    }

    /// Exit code and standard output, waiting at most `timeout`.
    fn wait(&self, timeout: Duration) -> (i32, Vec<u8>) {
        let code = wait_file(&self.rc, timeout).expect("the hook ended");
        (
            code.trim().parse().unwrap(),
            std::fs::read(&self.out).unwrap(),
        )
    }
}

struct Fixture {
    td: Option<TestDaemon>,
    root: PathBuf,
    home: PathBuf,
    /// The read-write client, attached to the session of `pane`.
    c: TestConn,
    client: ClientId,
    pane: PaneId,
    next: u32,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.td.take());
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    /// A daemon with services, the bundled agents plugin, `~` private and
    /// the permission timeout `timeout_s`; one attached read-write client
    /// with a real `/bin/sh` pane. `None` (with a message) when the
    /// binaries are not built.
    fn start(timeout_s: u32) -> Option<Self> {
        let tool = built_binary(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
        let agents = built_binary("agents");
        let (Some(tool), Some(agents)) = (tool, agents) else {
            crabitty_sessiond::testing::skip(
                "exit_agents_daemon",
                "the plugin tool or the agents plugin's executable is not built \
                 beside the tests (`cargo build --workspace --bins`, as `just test` does)",
            );
            return None;
        };
        // The real path: `/tmp` is a link on macOS, and the file broker
        // opens no folder through a link.
        let root = private_root().unwrap().canonicalize().unwrap();
        let bundled = root.join("bundled");
        stage(&bundled, &agents);
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude/projects/-home-user-parser")).unwrap();
        std::fs::create_dir_all(root.join("w")).unwrap();
        let td = TestDaemon::start_with(TestOptions {
            services: true,
            config_toml: format!("{NOTIFY}\n[plugin.\"{ID}\"]\npermission_timeout = {timeout_s}\n"),
            root: Some(root.clone()),
            plugin_tool: Some(tool),
            plugin_service_home: Some(home.clone()),
            plugin_bundled: Some(bundled),
            ..TestOptions::default()
        })
        .unwrap();
        let c = td.connect();
        c.send(ControlMsg::NewSession {
            name: Some(SESSION.into()),
            launch: Launch::default(),
            size: None,
            attach: Some(attach_params(80, 24)),
        });
        let ControlMsg::Attached {
            panes, client_id, ..
        } = c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
        else {
            unreachable!()
        };
        Some(Self {
            td: Some(td),
            root,
            home,
            c,
            client: client_id,
            pane: panes[0].pane,
            next: 0,
        })
    }

    fn td(&self) -> &TestDaemon {
        self.td.as_ref().unwrap()
    }

    fn plugins(&self) -> Arc<dyn PluginsPort> {
        self.td().ports().plugins.clone().expect("the plugin port")
    }

    /// Channel messages the daemon dropped for read-only clients.
    fn dropped(&self) -> u64 {
        self.td()
            .ports()
            .host
            .as_ref()
            .expect("the daemon's plugins")
            .dropped_channel_messages()
    }

    fn work(&self) -> PathBuf {
        self.root.join("w")
    }

    /// Types `ctl hook <ID> <args>` into the pane, in the background, with
    /// `stdin` (a file, or the pane's terminal when `None`).
    fn hook(&mut self, args: &str, stdin: Option<&[u8]>) -> Running {
        self.next += 1;
        let w = self.work();
        let tag = self.next;
        let (input, out, rc, script) = (
            w.join(format!("{tag}.in")),
            w.join(format!("{tag}.out")),
            w.join(format!("{tag}.rc")),
            w.join(format!("{tag}.sh")),
        );
        let redirect = match stdin {
            Some(p) => {
                std::fs::write(&input, p).unwrap();
                format!("<{}", quote(&input))
            }
            None => String::new(),
        };
        // A script, so a long argument never passes through the
        // terminal's line discipline (its line is at most 4 KiB); the
        // script inherits the pane's terminal as standard input.
        std::fs::write(
            &script,
            format!(
                "exec {exe} ctl hook {ID} {args} {redirect} >{o} 2>/dev/null\n",
                exe = quote(&session_exe()),
                o = quote(&out),
            ),
        )
        .unwrap();
        let line = format!(
            "{{ sh {s}; echo $? >{r}.t; mv {r}.t {r}; }} &\n",
            s = quote(&script),
            r = quote(&rc),
        );
        let started = Instant::now();
        self.c.input(self.pane, line.as_bytes()).unwrap();
        Running { out, rc, started }
    }

    /// A Claude Code hook fixture (`/HOME` is the private home).
    fn claude(&mut self, name: &str) -> Running {
        let payload = String::from_utf8(fixture(&format!("hooks/{name}")))
            .unwrap()
            .replace("/HOME", self.home.to_str().unwrap());
        self.hook("claude", Some(payload.as_bytes()))
    }

    /// Opens the `agents` channel `chan` for `conn` (`client`, `role`) as
    /// a connection reader does; waits for the plugin's greeting. `None`
    /// (with a message) when the sandbox cannot start the plugin here.
    fn open(&self, conn: &TestConn, client: ClientId, role: Role, chan: u32) -> Option<()> {
        let send = || {
            self.plugins().channel(ChannelMsg::Open {
                conn: conn.id,
                client,
                role,
                chan,
                plugin: ID.into(),
                name: "agents".into(),
            });
        };
        send();
        let until = Instant::now() + SLOW;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match conn.recv(left) {
                Some(TestEvent::Msg(Message::Plugin(PluginMsg::ChannelRefused {
                    chan: c,
                    message,
                }))) if c == chan => {
                    // The host publishes its plugins a moment after it
                    // starts (the first need starts it): ask again.
                    if message == "no such plugin" && Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(20));
                        send();
                        continue;
                    }
                    if sandbox_unavailable(&message) {
                        crabitty_sessiond::testing::skip(
                            "exit_agents_daemon",
                            &format!("the service plugin cannot start here: {message}"),
                        );
                        return None;
                    }
                    panic!("channel refused: {message}");
                }
                Some(TestEvent::Msg(Message::Plugin(PluginMsg::ChannelData {
                    chan: c,
                    bytes,
                }))) if c == chan => {
                    if let Some(ServerMsg::Hello { read_only, .. }) = ServerMsg::decode(&bytes) {
                        assert_eq!(read_only, role != Role::ReadWrite);
                        return Some(());
                    }
                }
                Some(TestEvent::Closed) => panic!("the connection closed"),
                Some(_) => {}
                None => panic!(
                    "no greeting on channel {chan} within {SLOW:?}; plugin log: {}",
                    self.plugin_log()
                ),
            }
        }
    }

    /// The plugin's log as the host keeps it (for failure messages).
    fn plugin_log(&self) -> String {
        let mut out = String::new();
        for dir in ["state", "cache", "data"] {
            for e in walk(&self.root.join(dir)) {
                if e.extension().is_some_and(|x| x == "log") {
                    out.push_str(&std::fs::read_to_string(&e).unwrap_or_default());
                }
            }
        }
        out
    }

    fn say(&self, conn: &TestConn, chan: u32, m: &ClientMsg) {
        self.plugins().channel(ChannelMsg::Data {
            conn: conn.id,
            chan,
            bytes: m.encode(),
        });
    }

    /// The `plugin:<ID>/<name>` events the test channel received (data).
    fn events(&self, name: &str) -> Vec<serde_json::Value> {
        let ty = format!("plugin:{ID}/{name}");
        std::fs::read_to_string(
            self.td()
                .state_dir()
                .join("sessiond")
                .join("test-channels")
                .join("t.jsonl"),
        )
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == ty.as_str())
        .map(|v| v["data"].clone())
        .collect()
    }

    /// Waits for a `name` event matching `f`.
    fn wait_event(&self, name: &str, f: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
        let until = Instant::now() + SLOW;
        loop {
            if let Some(e) = self.events(name).into_iter().find(|e| f(e)) {
                return e;
            }
            assert!(
                Instant::now() < until,
                "no {name} event; plugin log: {}",
                self.plugin_log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(d) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Refusals that mean this machine cannot sandbox a service plugin (no
/// unprivileged user namespaces, Landlock or seccomp in a container). Never
/// so on macOS, where every account has the system sandbox: there a refusal
/// is a fault.
fn sandbox_unavailable(message: &str) -> bool {
    if cfg!(target_os = "macos") {
        return false;
    }
    let m = message.to_ascii_lowercase();
    ["namespace", "sandbox", "landlock", "seccomp"]
        .iter()
        .any(|w| m.contains(w))
}

/// The next plugin message on `chan` of `conn` matching `f` (others
/// skipped), within [`SLOW`].
fn wait_msg(conn: &TestConn, chan: u32, what: &str, f: impl Fn(&ServerMsg) -> bool) -> ServerMsg {
    let until = Instant::now() + SLOW;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match conn.recv(left) {
            Some(TestEvent::Msg(Message::Plugin(PluginMsg::ChannelData { chan: c, bytes })))
                if c == chan =>
            {
                let m = ServerMsg::decode(&bytes).expect("schema message");
                if f(&m) {
                    return m;
                }
            }
            Some(TestEvent::Closed) => panic!("closed while waiting for {what}"),
            Some(_) => {}
            None => panic!("no {what} on channel {chan} within {SLOW:?}"),
        }
    }
}

/// The permission request offered on `chan`: its id.
fn permission(conn: &TestConn, chan: u32) -> u64 {
    match wait_msg(conn, chan, "permission", |m| {
        matches!(m, ServerMsg::Permission { .. })
    }) {
        ServerMsg::Permission {
            id,
            agent_session,
            tool,
            input_summary,
            ..
        } => {
            assert_eq!(agent_session, KEY);
            assert_eq!(tool, "Bash");
            assert_eq!(input_summary, "command: cargo test --workspace");
            id
        }
        _ => unreachable!(),
    }
}

fn behavior(reply: &[u8]) -> String {
    let v: serde_json::Value = serde_json::from_slice(reply).unwrap();
    v["hookSpecificOutput"]["decision"]["behavior"]
        .as_str()
        .unwrap_or_else(|| panic!("a decision: {v}"))
        .to_owned()
}

/// Starts the agent session through its `SessionStart` hook from the pane
/// and subscribes the read-write channel `chan` to it.
fn watch(f: &mut Fixture, chan: u32) {
    let r = f.claude("claude-session-start.json");
    assert_eq!(r.wait(SLOW), (0, Vec::new()), "status hooks never decide");
    f.say(
        &f.c,
        chan,
        &ClientMsg::Subscribe {
            agent_session: KEY.into(),
            from: None,
        },
    );
    let pane = f.pane.0;
    let st = wait_msg(
        &f.c,
        chan,
        "status",
        |m| matches!(m, ServerMsg::Status { session } if session.key == KEY && session.pane == Some(pane)),
    );
    let ServerMsg::Status { session } = st else {
        unreachable!()
    };
    // The daemon verified the caller in the pane: the hook bound it.
    assert_eq!(session.session_id, SID);
    assert_eq!(session.pane, Some(f.pane.0));
    assert!(session.session.is_some(), "the pane's session");
    assert_ne!(session.state, State::Ended);
}

#[test]
fn exit_agents_daemon_permissions_from_a_real_pane() {
    let Some(mut f) = Fixture::start(120) else {
        return;
    };
    let rw = 1;
    let client = f.client;
    if f.open(&f.c, client, Role::ReadWrite, rw).is_none() {
        return;
    }
    watch(&mut f, rw);

    // Held while a read-write client watches: allow.
    let r = f.claude("claude-permission-request.json");
    let id = permission(&f.c, rw);
    assert!(!r.done(), "held, not answered");
    f.say(&f.c, rw, &ClientMsg::Decide { id, allow: true });
    let (code, out) = r.wait(SLOW);
    assert_eq!(code, 0);
    assert_eq!(behavior(&out), "allow");
    f.wait_event("permission-decided", |d| d["outcome"] == "allow");

    // A read-only client: attached read-only, its channel opens (`agents`
    // is an `observe` channel) but it is offered nothing and what it sends
    // is dropped by the daemon before the plugin.
    let viewer = f.td().connect();
    let mut params: AttachParams = attach_params(80, 24);
    params.role = Role::ReadOnly;
    viewer.send(ControlMsg::Attach {
        target: SessionTarget::Name(SESSION.into()),
        params,
    });
    let ControlMsg::Attached {
        client_id: viewer_client,
        ..
    } = viewer.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    let ro = 1;
    f.open(&viewer, viewer_client, Role::ReadOnly, ro)
        .expect("the plugin already runs");
    let before = f.dropped();
    f.say(
        &viewer,
        ro,
        &ClientMsg::Subscribe {
            agent_session: KEY.into(),
            from: None,
        },
    );
    assert_eq!(f.dropped(), before + 1, "a read-only subscribe is dropped");
    let r = f.claude("claude-permission-request.json");
    let id = permission(&f.c, rw);
    f.say(&viewer, ro, &ClientMsg::Decide { id, allow: true });
    assert_eq!(f.dropped(), before + 2, "a read-only answer is dropped");
    assert!(!r.done(), "a read-only answer decides nothing");
    f.say(&f.c, rw, &ClientMsg::Decide { id, allow: false });
    let (code, out) = r.wait(SLOW);
    assert_eq!(code, 0);
    assert_eq!(behavior(&out), "deny");
    wait_msg(&f.c, rw, "closed", |m| {
        matches!(
            m,
            ServerMsg::PermissionClosed {
                outcome: Outcome::Deny,
                ..
            }
        )
    });
    f.wait_event("permission-decided", |d| d["outcome"] == "deny");
    // Never offered to the read-only client (anything it was sent arrived
    // before the read-write client saw the request closed).
    for e in viewer.drain(Duration::ZERO) {
        if let TestEvent::Msg(Message::Plugin(PluginMsg::ChannelData { bytes, .. })) = e {
            assert!(
                !matches!(
                    ServerMsg::decode(&bytes),
                    Some(ServerMsg::Permission { .. })
                ),
                "a read-only client is offered no permission request"
            );
        }
    }

    // Codex's `notify`: the event JSON over 4 KiB as the last argument,
    // the pane's terminal as standard input. Answered (no decision, as
    // every Codex call) and its event raised: the terminal was not read
    // and the argument became the payload.
    let json = fixture("hooks/codex-notify.json");
    let mut v: serde_json::Value = serde_json::from_slice(&json).unwrap();
    v["last-assistant-message"] = "x".repeat(6 << 10).into();
    let arg = v.to_string();
    assert!(arg.len() > 4 << 10);
    let file = f.work().join("codex.json");
    std::fs::write(&file, &arg).unwrap();
    let r = f.hook(&format!("codex \"$(cat {})\"", quote(&file)), None);
    assert_eq!(r.wait(SLOW), (0, Vec::new()));
    let d = f.wait_event("finished", |d| d["session_id"] == CODEX_SID);
    assert_eq!(d["agent"], "codex");
}

#[test]
fn exit_agents_daemon_permission_timeout_is_no_decision() {
    let Some(mut f) = Fixture::start(2) else {
        return;
    };
    let rw = 1;
    let client = f.client;
    if f.open(&f.c, client, Role::ReadWrite, rw).is_none() {
        return;
    }
    watch(&mut f, rw);
    let r = f.claude("claude-permission-request.json");
    permission(&f.c, rw);
    let (code, out) = r.wait(SLOW);
    let waited = r.started.elapsed();
    assert_eq!((code, out.as_slice()), (0, b"".as_slice()), "no decision");
    // The plugin's 2 s timeout ended it, not anything earlier.
    assert!(waited >= Duration::from_millis(1_500), "{waited:?}");
    wait_msg(&f.c, rw, "closed", |m| {
        matches!(
            m,
            ServerMsg::PermissionClosed {
                outcome: Outcome::Timeout,
                ..
            }
        )
    });
    f.wait_event("permission-decided", |d| d["outcome"] == "timeout");
}
