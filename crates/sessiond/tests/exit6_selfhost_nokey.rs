//! Exit test 3, `exit_selfhost_nokey` (supporter-services 1.2 and 23.5):
//! the self-hosted path works with no key.
//!
//! The Go relay, sync server and broker run on 127.0.0.1 with the `none`
//! authorizer (`self_hosted_with_the_none_authorizer`) and then with
//! `static` and an operator-issued credential from each service's
//! `credential new` (`self_hosted_with_the_static_authorizer`); no
//! entitlement URL is configured and no fake entitlement server runs.
//! Each run:
//!
//! - pairing over TLS (a test daemon's loopback listener) and through the
//!   broker (the daemon's broker link registered; under `static` with the
//!   tunnel grant obtained with the operator credential and deposited),
//!   attach and type on both paths;
//! - a sync round trip: two device sync agents (the daemon library's
//!   `SyncService`) against the Go sync server, the second joining through
//!   the first's mailbox invitation; an edit on each reaches the other
//!   (under `static` each agent's device grant comes from the sync
//!   server's grant endpoint with the operator credential);
//! - a dead-man's-switch alert by `SIGSTOP` (the Phase 5 reduced variant,
//!   remote-sessions 23.5 test 6): two real daemon processes (the session
//!   executable), the host enrolled with the relay by an enrolment token,
//!   the watcher's `test` channel gets `host.unreachable` within deadline
//!   + poll + 2 s of the stop and `host.recovered` after `SIGCONT`;
//! - then every state directory of the run (test daemon, daemon
//!   processes, sync agents, the Go services) and the environment of every
//!   process of the test is searched for the `TESTKEY-` prefix: nothing.
//!
//! Needs the workspace binaries (`cargo build --workspace --bins`: the
//! session executable and the plugin tool beside it) and the services
//! checkout with Go; skips with a message otherwise.
//!
//! Not here: relay enrolment with a relay grant (the relay part enrols by
//! the Phase 5 token, which a relay with an authorizer still accepts);
//! the network-namespace variant of the alert (Phase 5 test 5).

#![cfg(target_os = "linux")]
// Both helper modules load the sync suite's loopback HTTP client (each is
// also used alone by other exit tests), so this binary has it twice.
#![allow(clippy::duplicate_mod)]

mod exit6_common;
mod exit6_go;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_crypto::{Identity, KeySigner, MemoryKeyStore};
use crabitty_grant::{Grant, GrantOutcome, Service, ServiceUrl, Subject, SubjectClass};
use crabitty_relay_client::{Exchange, RelayUrl};
use crabitty_session_client::{Connection, HelloOptions};
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, HeartbeatResult, SessionTarget, WatchRequest,
};
use crabitty_session_tls::PinnedKeys;
use crabitty_session_transport::{Autostart, Endpoint, connect_local};
use crabitty_sessiond::sync::{Renewal, SyncGrants, SyncOptions, SyncService};
use crabitty_sessiond::testing::{attach_params, built_binary, private_root};
use exit6_go::{Authorizer, Dev, Dir, GoService, Proc, SLOW, files_under, wait_for};

/// Heartbeat interval and deadline of the host (seconds), and the
/// watcher's long-poll wait (as the Phase 5 test).
const INTERVAL_S: u64 = 1;
const DEADLINE_S: u64 = 3;
const POLL_S: u64 = 1;
/// `host.unreachable` within deadline + poll + 2 s (remote-sessions 23.5).
const ALERT_WITHIN: Duration = Duration::from_secs(DEADLINE_S + POLL_S + 2);
const TOKEN: &str = "exit6-selfhost-token-1";
const NEEDLE: &[u8] = b"TESTKEY-";

struct Bins {
    broker: PathBuf,
    sync: PathBuf,
    relay: PathBuf,
    session: PathBuf,
}

fn bins() -> Result<Bins, String> {
    let session = built_binary(crabitty_brand::SESSION_BINARY_NAME).ok_or_else(|| {
        format!(
            "{} is not built (`cargo build --workspace --bins` first)",
            crabitty_brand::SESSION_BINARY_NAME
        )
    })?;
    let tool = session
        .parent()
        .map(|d| d.join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME));
    if !tool.as_deref().is_some_and(Path::is_file) {
        return Err(format!(
            "{} is not built beside the session executable (its net-fetch helper makes the relay exchanges)",
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME
        ));
    }
    Ok(Bins {
        broker: exit6_go::broker_bin(false)?,
        sync: exit6_go::sync_bin()?,
        relay: exit6_go::relay_bin()?,
        session,
    })
}

// ------------------------------------------------------------ sync

/// A device's sync grant from the sync server's grant endpoint with the
/// operator credential (`static`), as the grant agent would get it.
struct OperatorGrants {
    sync: String,
    addr: String,
    credential: String,
    key: Arc<Identity>,
    current: Mutex<Option<Grant>>,
}

impl OperatorGrants {
    fn fetch(&self) -> Result<Grant, String> {
        let url = ServiceUrl::parse(
            &format!("http://{}@{}", self.credential, self.addr),
            Service::Sync,
        )
        .map_err(|e| e.to_string())?;
        let out = crabitty_grant::request_grants(
            &exit6_go::http::Http {
                addr: self.addr.clone(),
            },
            &url,
            &[Subject {
                key: self.key.public(),
                class: SubjectClass::Device,
                platform: crabitty_grant::Platform::Linux,
                install_id: crabitty_crypto::random().map_err(|e| e.to_string())?,
                name: None,
            }],
        )
        .map_err(|e| format!("{e} ({})", self.sync))?;
        match out.as_slice() {
            [GrantOutcome::Granted(g)] => Ok(g.clone()),
            o => Err(format!("{o:?}")),
        }
    }
}

impl SyncGrants for OperatorGrants {
    fn current(&self) -> Option<Grant> {
        self.current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn renew(&self) -> Renewal {
        match self.fetch() {
            Ok(g) => {
                *self
                    .current
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(g.clone());
                Renewal::Renewed(g)
            }
            Err(e) => Renewal::Unavailable(e),
        }
    }
}

/// Exchanges onto the loopback HTTP client.
struct Loopback(String);

impl crabitty_sessiond::relay::exchange::Exchanges for Loopback {
    fn pinned(&self, _origin: &RelayUrl, _t: Duration) -> Arc<dyn Exchange> {
        Arc::new(exit6_go::http::Http {
            addr: self.0.clone(),
        })
    }
}

/// One device's sync agent with its own directory and key store.
struct SyncDevice {
    dir: Dir,
    svc: Arc<SyncService>,
}

impl SyncDevice {
    fn new(sync: &GoService, credential: Option<&str>) -> Self {
        let dir = Dir::new();
        let cfg = dir.path("config");
        std::fs::create_dir_all(&cfg).expect("config dir");
        let user = cfg.join("config.toml");
        std::fs::write(
            &user,
            format!(
                "[sync]\nenabled = true\n\n[services]\nsync = \"{}\"\n",
                sync.url()
            ),
        )
        .expect("config");
        let sources = crabitty_config::Sources {
            system: None,
            user: Some(user),
            overrides: Vec::new(),
            prefers_dark: None,
        };
        let config = crabitty_config::load(&sources).expect("config").config;
        let key = Arc::new(Identity::generate().expect("key"));
        let mut so = SyncOptions::new(
            dir.path("state"),
            sources,
            config,
            Some(Arc::new(MemoryKeyStore::default()) as Arc<dyn crabitty_crypto::KeyStore>),
        );
        so.device_key = Some(key.clone() as Arc<dyn KeySigner>);
        so.exchanges = Some(Arc::new(Loopback(sync.addr.to_string())));
        so.background = false;
        if let Some(c) = credential {
            let g = OperatorGrants {
                sync: sync.url(),
                addr: sync.addr.to_string(),
                credential: c.to_owned(),
                key,
                current: Mutex::new(None),
            };
            let first = g.fetch().unwrap_or_else(|e| panic!("sync grant: {e}"));
            *g.current.lock().expect("lock") = Some(first);
            so.grants = Some(Arc::new(g));
        }
        Self {
            svc: SyncService::start(so),
            dir,
        }
    }

    fn config(&self) -> PathBuf {
        self.dir.path("config").join("config.toml")
    }

    fn append(&self, text: &str) {
        let t = std::fs::read_to_string(self.config()).expect("config");
        std::fs::write(self.config(), format!("{t}{text}")).expect("config");
    }
}

fn sync_round_trip(sync: &GoService, credential: Option<&str>) -> Vec<Dir> {
    let a = SyncDevice::new(sync, credential);
    let b = SyncDevice::new(sync, credential);
    a.append("\n[notify]\nlog_text = true\n");
    a.svc
        .round()
        .unwrap_or_else(|e| panic!("A's round: {e}\n{}", sync.log_text()));
    let uri = a.svc.invite().expect("invitation");
    b.svc.join(&uri).expect("join");
    b.svc
        .round()
        .unwrap_or_else(|e| panic!("B's round: {e}\n{}", sync.log_text()));
    assert!(
        std::fs::read_to_string(b.config())
            .expect("config")
            .contains("log_text = true"),
        "A's edit reached B"
    );
    b.append("default_rules = false\n");
    b.svc.round().expect("B's second round");
    a.svc.round().expect("A's second round");
    assert!(
        std::fs::read_to_string(a.config())
            .expect("config")
            .contains("default_rules = false"),
        "B's edit reached A"
    );
    let SyncDevice { dir: da, svc: sa } = a;
    let SyncDevice { dir: db, svc: sb } = b;
    drop((sa, sb));
    vec![da, db]
}

// ------------------------------------------------------------ pairing

/// Pairing over TLS and through the broker, attach and type on both.
fn pair_and_attach(
    broker: &GoService,
    credential: Option<&str>,
) -> crabitty_sessiond::testing::TestDaemon {
    let td = exit6_go::broker_daemon(broker, true);
    let admin = td.connect();
    if let Some(c) = credential {
        exit6_go::grant_and_deposit(&admin, broker, Service::Tunnel, Some(c));
    }
    exit6_go::wait_registered(&td, broker);
    let sid = exit6_common::session(&admin, "selfhost");
    let p = *td.scripts().started().last().expect("a pane");

    // Over TLS.
    let a = exit6_common::fresh_device();
    let (mut na, role) = exit6_common::pair_by_uri(
        &td,
        &exit6_common::invite(&admin, DeviceRole::ReadWrite),
        &a,
    );
    assert_eq!(role, DeviceRole::ReadWrite);
    let pane = na.attach(SessionTarget::Id(sid));
    na.type_into(pane, b"over tls\r");

    // Through the broker.
    let b = exit6_common::fresh_device();
    let uri = exit6_go::invite_broker(&admin, DeviceRole::ReadWrite, false);
    let (mut nb, role, ticket, burl) = exit6_go::pair_through_broker(&uri, &b);
    assert_eq!(role, DeviceRole::ReadWrite);
    let pane_b = nb.attach(SessionTarget::Id(sid), attach_params(80, 24));
    nb.type_into(pane_b, b"via broker\r");
    assert!(
        wait_for(SLOW, || {
            let w = td.scripts().written(p);
            exit6_go::contains(&w, b"over tls\r") && exit6_go::contains(&w, b"via broker\r")
        }),
        "both devices' input reached the program"
    );
    // The paired ticket reaches the daemon again.
    let key = td.tls_key().expect("daemon key");
    let mut again = Dev::new(
        exit6_go::through_broker(&burl, &ticket, &b, PinnedKeys::One(key)).expect("again"),
    );
    assert!(matches!(again.hello(false), ControlMsg::ServerHello { .. }));
    again.attach(SessionTarget::Id(sid), attach_params(80, 24));
    td
}

// ------------------------------------------------------------ the switch

/// A daemon process's private root: home, XDG directories, its socket.
struct Root {
    dir: Dir,
    socket: PathBuf,
}

impl Root {
    fn new() -> Self {
        let dir = Dir(private_root().expect("private root"));
        for sub in ["home", "config", "state", "data", "cache", "run", "s"] {
            mkdir_private(&dir.path(sub));
        }
        let cfg = dir.path("config").join(crabitty_brand::DIR_NAME);
        mkdir_private(&cfg);
        std::fs::write(
            cfg.join("config.toml"),
            format!(
                r#"shell.program = "/bin/sh"
shell_integration.enabled = false

[relay]
interval = "{INTERVAL_S}s"
deadline = "{DEADLINE_S}s"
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
            ),
        )
        .expect("config");
        Self {
            socket: dir
                .path("s")
                .join(format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME)),
            dir,
        }
    }

    fn env(&self) -> Vec<(String, String)> {
        let d = |s: &str| self.dir.path(s).display().to_string();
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
        std::fs::read_to_string(self.dir.path("daemon.log")).unwrap_or_default()
    }

    fn spawn(&self, exe: &Path) -> Proc {
        let log = std::fs::File::create(self.dir.path("daemon.log")).expect("daemon log");
        Proc(
            Command::new(exe)
                .args(["daemon", "--foreground"])
                .env_clear()
                .envs(self.env())
                .current_dir(self.dir.path("home"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .expect("start a daemon"),
        )
    }

    fn wait_ready(&self, logs: &dyn Fn() -> String) -> Connection {
        let mut c = None;
        assert!(
            wait_for(SLOW, || {
                c = connect_local(
                    &Endpoint {
                        path: self.socket.clone(),
                    },
                    Autostart::Never,
                )
                .ok()
                .and_then(|t| {
                    Connection::open(t, HelloOptions::new(ClientKind::Ctl, "0.0.0")).ok()
                });
                c.is_some()
            }),
            "the daemon did not answer\n{}",
            logs()
        );
        c.expect("a connection")
    }

    fn deliveries(&self, ty: &str) -> usize {
        let needle = format!("\"type\":\"{ty}\"");
        std::fs::read_to_string(
            self.dir
                .path("state")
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

fn mkdir_private(p: &Path) {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .expect("private directory");
}

fn control(c: &mut Connection, m: ControlMsg) -> ControlMsg {
    let what = format!("{m:?}");
    c.control(m)
        .unwrap_or_else(|e| panic!("{}: {e}", what.split(['{', '(']).next().unwrap_or("")))
}

/// The host enrols with the relay, the watcher watches it; `SIGSTOP` of
/// the host raises `host.unreachable` on the watcher, `SIGCONT`
/// `host.recovered`. Returns the roots and the daemon processes.
fn dead_mans_switch(exe: &Path, relay: &GoService) -> (Vec<Root>, Vec<Proc>) {
    let host = Root::new();
    let watcher = Root::new();
    let host_proc = host.spawn(exe);
    let watcher_proc = watcher.spawn(exe);
    let logs = || {
        format!(
            "host daemon log:\n{}\nwatcher daemon log:\n{}\nrelay log:\n{}",
            host.log(),
            watcher.log(),
            relay.log_text()
        )
    };
    let mut h = host.wait_ready(&logs);
    let r = control(
        &mut h,
        ControlMsg::RelayEnroll {
            url: relay.url(),
            token: TOKEN.into(),
        },
    );
    assert_eq!(r, ControlMsg::Done, "{r:?}\n{}", logs());
    assert!(
        wait_for(SLOW, || matches!(
            control(&mut h, ControlMsg::RelayStatus),
            ControlMsg::RelayStatusReply(s)
                if matches!(s.enrollment.as_ref().map(|e| &e.last), Some(HeartbeatResult::Ok { .. }))
        )),
        "no heartbeat accepted\n{}",
        logs()
    );
    let mut w = watcher.wait_ready(&logs);
    let ControlMsg::IdentityKey { public, .. } = control(&mut w, ControlMsg::IdentityRequest)
    else {
        panic!("no identity from the watcher");
    };
    let ControlMsg::WatchGranted(g) = control(
        &mut h,
        ControlMsg::WatchRequest(WatchRequest {
            device_key: public,
            watcher_label: "exit6-watcher".into(),
        }),
    ) else {
        panic!("no watch granted\n{}", logs());
    };
    assert_eq!(
        control(&mut w, ControlMsg::WatchInstall { granted: g }),
        ControlMsg::Done
    );
    let pid = rustix::process::Pid::from_child(&host_proc.0);
    rustix::process::kill_process(pid, rustix::process::Signal::STOP).expect("SIGSTOP");
    let stopped = Instant::now();
    assert!(
        wait_for(ALERT_WITHIN, || watcher.deliveries("host.unreachable") >= 1),
        "no host.unreachable within {ALERT_WITHIN:?} of SIGSTOP\n{}",
        logs()
    );
    eprintln!(
        "host.unreachable {:?} after SIGSTOP (bound {ALERT_WITHIN:?})",
        stopped.elapsed()
    );
    rustix::process::kill_process(pid, rustix::process::Signal::CONT).expect("SIGCONT");
    assert!(
        wait_for(SLOW, || watcher.deliveries("host.recovered") >= 1),
        "no host.recovered after SIGCONT\n{}",
        logs()
    );
    drop((h, w));
    (vec![host, watcher], vec![host_proc, watcher_proc])
}

// ------------------------------------------------------------ the search

/// Every file under `dirs`, the environment of `pids` (read from
/// `/proc`), the environments `envs` the test gave the daemon processes
/// (a daemon makes itself non-dumpable, so its `/proc/<pid>/environ` is
/// not readable by the test), and this process's environment: no
/// `TESTKEY-`.
fn assert_no_test_key(dirs: &[&Path], pids: &[u32], envs: &[Vec<(String, String)>]) {
    let mut found = Vec::new();
    let mut files = 0usize;
    for d in dirs {
        for f in files_under(d) {
            files += 1;
            if let Ok(b) = std::fs::read(&f)
                && exit6_go::contains(&b, NEEDLE)
            {
                found.push(f.display().to_string());
            }
        }
    }
    for pid in pids {
        let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        assert!(!env.is_empty(), "process {pid}'s environment was readable");
        if exit6_go::contains(&env, NEEDLE) {
            found.push(format!("the environment of process {pid}"));
        }
    }
    for (k, v) in envs.iter().flatten() {
        if exit6_go::contains(k.as_bytes(), NEEDLE) || exit6_go::contains(v.as_bytes(), NEEDLE) {
            found.push("a daemon process's environment".into());
        }
    }
    for (k, v) in std::env::vars_os() {
        if exit6_go::contains(k.as_encoded_bytes(), NEEDLE)
            || exit6_go::contains(v.as_encoded_bytes(), NEEDLE)
        {
            found.push("this test's environment".into());
        }
    }
    assert!(files > 20, "the search saw the state ({files} files)");
    assert!(
        found.is_empty(),
        "a supporter key format was found: {found:?}"
    );
    // The search finds a planted key (so an empty result means something).
    let planted = Dir::new();
    std::fs::create_dir_all(planted.path("a/b")).expect("dir");
    std::fs::write(planted.path("a/b/f"), format!("x{}y", exit6_go::test_key())).expect("file");
    assert!(
        files_under(&planted.0)
            .iter()
            .any(|f| std::fs::read(f).is_ok_and(|b| exit6_go::contains(&b, NEEDLE))),
        "the search finds a planted key"
    );
}

// ------------------------------------------------------------ the runs

fn run(test: &str, operator: bool) {
    // One run at a time: the alert's bound is timing (deadline + poll +
    // 2 s), so the two runs do not share the host's CPUs.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let b = match bins() {
        Ok(b) => b,
        Err(why) => {
            crabitty_sessiond::testing::skip(test, &why);
            return;
        }
    };
    let (broker_auth, broker_cred, sync_auth, sync_cred, relay_auth) = if operator {
        let (bc, bh) = exit6_go::credential_new(&b.broker);
        let (sc, sh) = exit6_go::credential_new(&b.sync);
        let (_, rh) = exit6_go::credential_new(&b.relay);
        for c in [&bc, &sc] {
            assert!(!c.starts_with("TESTKEY-"), "an operator credential");
        }
        (
            Authorizer::Static(vec![bh]),
            Some(bc),
            Authorizer::Static(vec![sh]),
            Some(sc),
            Authorizer::Static(vec![rh]),
        )
    } else {
        (
            Authorizer::None,
            None,
            Authorizer::None,
            None,
            Authorizer::None,
        )
    };
    let broker = exit6_go::start_broker(&b.broker, &broker_auth, false);
    let sync = exit6_go::start_sync(&b.sync, &sync_auth);
    let relay = exit6_go::start_relay(&b.relay, Some(&relay_auth), &[TOKEN]);

    let td = pair_and_attach(&broker, broker_cred.as_deref());
    let sync_dirs = sync_round_trip(&sync, sync_cred.as_deref());
    let (roots, procs) = dead_mans_switch(&b.session, &relay);

    let mut dirs: Vec<&Path> = vec![
        td.root.as_path(),
        broker.dir.0.as_path(),
        sync.dir.0.as_path(),
        relay.dir.0.as_path(),
    ];
    dirs.extend(sync_dirs.iter().map(|d| d.0.as_path()));
    dirs.extend(roots.iter().map(|r| r.dir.0.as_path()));
    let pids: Vec<u32> = vec![broker.proc.pid(), sync.proc.pid(), relay.proc.pid()];
    let envs: Vec<Vec<(String, String)>> = roots.iter().map(Root::env).collect();
    assert_no_test_key(&dirs, &pids, &envs);
    drop(procs);
}

#[test]
fn self_hosted_with_the_none_authorizer() {
    run("exit6_selfhost_nokey (none)", false);
}

#[test]
fn self_hosted_with_the_static_authorizer() {
    run("exit6_selfhost_nokey (static)", true);
}
