//! Service plugins end to end on Linux and macOS (spec 14.4, 8.2): the real
//! supervisor starts the real `sandbox-exec` launcher, which sandboxes and
//! executes the small native test service (`plugin-rpc-test-service`),
//! which speaks the protocol. Every file and directory lives in a fixture
//! tree under the temporary directory; nothing touches the user's home.
//! Linux's box is Landlock and seccomp; macOS's is the system sandbox and
//! a parent watcher, with the memory limit kept by the supervisor.
//!
//! Needs the workspace binaries (`just test` builds them first).

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_plugin_api::{Capability, TrustLevel};
use crabitty_plugin_host::activation::Failure;
use crabitty_plugin_host::service::{
    CallError, LaunchPlan, SERVICE_MEMORY, ServiceContext, ServiceError, ServiceHandle,
    ServiceProcess, ServiceSlot, Timing, launch_with,
};
use crabitty_plugin_host::service_broker::{Broker, BrokerConfig, MemoryAudit};
use crabitty_plugin_rpc::api::{ActionContext, Activation};

fn bin_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    // target/<profile>/deps/<test> -> target/<profile>
    exe.parent().and_then(Path::parent).unwrap().to_path_buf()
}

fn bin(name: &str) -> PathBuf {
    let p = bin_dir().join(name);
    assert!(
        p.is_file(),
        "{} is missing: build the workspace binaries first \
         (`cargo build --workspace --all-features --bins`, as `just test` does)",
        p.display()
    );
    p
}

fn launcher() -> PathBuf {
    bin(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)
}

/// A fixture tree: `home/` (with a secret and an `.ssh`), `plugin/` (the
/// service executable), `data/` (its data directory), `bin/` (fake
/// programs for the broker), `app/` (the application's own directories).
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = canonical_temp_dir().join(format!(
            "svc-e2e-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "home/.ssh",
            "plugin",
            "data",
            "bin",
            "app/data",
            "app/state",
            "app/cache",
            "app/config",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("home/secret.txt"), "top secret").unwrap();
        std::fs::write(root.join("home/.ssh/config"), "Host web1\n").unwrap();
        std::fs::write(root.join("data/own.txt"), "mine").unwrap();
        let f = Self { root };
        f.install_service("svc");
        f
    }

    fn path(&self, p: &str) -> PathBuf {
        self.root.join(p)
    }

    /// Copies the test service into `plugin/` under `name` (its name
    /// selects handshake misbehaviour).
    fn install_service(&self, name: &str) -> PathBuf {
        let dst = self.path("plugin").join(name);
        std::fs::copy(bin("plugin-rpc-test-service"), &dst).unwrap();
        dst
    }

    fn fake_program(&self, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = self.path("bin").join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn plan(&self, program: &str) -> LaunchPlan {
        LaunchPlan {
            program: self.path("plugin").join(program),
            read_exec: vec![self.path("plugin")],
            read_write: vec![self.path("data")],
            memory: SERVICE_MEMORY,
            deny_network: true,
            plugin_id: "dev.example.svc".into(),
            launcher: launcher(),
            require_strong_sandbox: true,
            lpac: false,
        }
    }

    fn broker(&self, trust: TrustLevel, granted: &[&str], audit: Arc<MemoryAudit>) -> Arc<Broker> {
        let caps = granted
            .iter()
            .map(|s| Capability::parse(s).unwrap())
            .collect();
        let layout = crabitty_plugin_package::store::Layout {
            data: self.path("app/data"),
            state: self.path("app/state"),
            cache: self.path("app/cache"),
            config: self.path("app/config"),
            bundled: None,
        };
        let mut cfg = BrokerConfig::new("dev.example.svc", trust, caps, &layout, audit);
        cfg.home = self.path("home");
        cfg.program_dirs = vec![self.path("bin")];
        cfg.agent_socket = None;
        cfg.flatpak = false;
        Arc::new(Broker::new(cfg))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn fast_timing() -> Timing {
    Timing {
        ping_interval: Duration::from_millis(200),
        ping_deadline: Duration::from_millis(500),
        shutdown_grace: Duration::from_millis(500),
        handshake: Duration::from_secs(5),
    }
}

fn start(f: &Fixture, granted: &[&str], audit: Arc<MemoryAudit>) -> ServiceHandle {
    let ctx = ServiceContext {
        broker: Some(f.broker(TrustLevel::Bundled, granted, audit)),
        timing: fast_timing(),
        ..ServiceContext::default()
    };
    let g: Vec<String> = granted.iter().map(|s| (*s).to_owned()).collect();
    match launch_with(&f.plan("svc"), &g, ctx) {
        Ok(h) => h,
        Err(e) => panic!("launch failed: {e}"),
    }
}

/// Runs an action of the test service and returns its report.
fn act(h: &ServiceHandle, id: &str, arg: &str) -> String {
    match h.run_action(id, Some(arg), ActionContext::default()) {
        Ok(Err(report)) => report,
        other => panic!("{id}({arg}): {other:?}"),
    }
}

/// The same probe without any sandbox: the control experiment.
fn control(what: &str, arg: &str) -> String {
    let out = std::process::Command::new(bin("plugin-rpc-test-service"))
        .args(["probe", what, arg])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// What the launcher reports once the box is closed: Landlock's line on
/// Linux, the system sandbox's on macOS.
const BOX_LINE: &str = if cfg!(target_os = "macos") {
    "sandbox-exec: seatbelt applied"
} else {
    "sandbox-exec: landlock"
};

/// The launcher's report, once the log thread has read it.
fn landlock_line(h: &ServiceHandle) -> String {
    let t = Instant::now();
    loop {
        let line = h.log().lines().into_iter().find(|l| l.contains(BOX_LINE));
        match line {
            Some(l) => return l,
            None if t.elapsed() > Duration::from_secs(5) => return String::new(),
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[test]
fn sandboxed_service_end_to_end() {
    let f = Fixture::new("e2e");
    f.fake_program("ssh-keygen", "echo \"keygen $*\"");
    let audit = Arc::new(MemoryAudit::default());
    let granted = [
        "fs.read:~/.ssh/config",
        "fs.write:~/.ssh/config.d/*",
        "process.spawn:ssh-keygen",
    ];
    let mut h = start(&f, &granted, audit.clone());
    assert_eq!(h.sdk(), "rust-test/0");
    assert!(h.alive());
    let line = landlock_line(&h);
    println!("OBSERVED {line}");
    if cfg!(target_os = "linux") {
        // "fully" where the kernel offers the ABI the launcher asks for (9),
        // "partially" on older kernels; never "not enforced" here.
        assert!(
            line.contains("enforced") && !line.contains("not enforced"),
            "{line}"
        );
        assert!(line.contains("seccomp on"), "{line}");
    } else {
        assert!(line.contains("parent watcher"), "{line}");
    }

    let info = Activation {
        reason: "onStartupFinished".into(),
        api_version: crabitty_plugin_api::API_VERSION.into(),
        host_version: "0.0.0".into(),
        granted: granted.iter().map(|s| (*s).to_owned()).collect(),
        restored_state: None,
    };
    assert_eq!(h.activate(&info), Ok(Ok(())));

    // Brokered reads pass the descriptor; the plugin itself could not open
    // the file.
    let home = f.path("home");
    let cfg = format!("{}/.ssh/config", home.display());
    assert_eq!(act(&h, "fs-open", &format!("read:{cfg}")), "ok:Host web1\n");
    assert_eq!(
        act(&h, "probe", &format!("read:{cfg}")),
        "err:PermissionDenied"
    );
    assert_eq!(act(&h, "fs-open", "read:~/.ssh/config"), "ok:Host web1\n");
    // Not granted: denied by the broker.
    let secret = format!("{}/secret.txt", home.display());
    assert_eq!(
        act(&h, "fs-open", &format!("read:{secret}")),
        "wit:denied: needs fs.read"
    );
    assert!(act(&h, "fs-stat", "~/.ssh/config").starts_with("ok:10:false"));
    // Brokered write and atomic replace.
    std::fs::create_dir_all(home.join(".ssh/config.d")).unwrap();
    assert_eq!(act(&h, "fs-open", "write:~/.ssh/config.d/a.conf"), "ok");
    assert_eq!(
        std::fs::read_to_string(home.join(".ssh/config.d/a.conf")).unwrap(),
        "via broker"
    );
    assert_eq!(
        act(&h, "fs-replace", "~/.ssh/config.d/b.conf|Host b\n"),
        "ok"
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".ssh/config.d/b.conf")).unwrap(),
        "Host b\n"
    );
    assert_eq!(
        act(&h, "fs-replace", "~/.ssh/config|evil"),
        "wit:denied: needs fs.write"
    );
    // Brokered process with checked arguments.
    let out = act(
        &h,
        "process",
        "ssh-keygen\u{1f}-l\u{1f}-f\u{1f}~/.ssh/config",
    );
    // The checked path reaches the program with `~` expanded.
    assert_eq!(
        out,
        format!(
            "ok:Some(0):keygen -l -f {}",
            std::fs::canonicalize(&home)
                .unwrap()
                .join(".ssh/config")
                .display()
        )
    );
    assert!(act(&h, "process", "ssh-keygen\u{1f}-D\u{1f}/x.so").starts_with("wit:invalid"));
    assert_eq!(
        act(&h, "process", "ssh\u{1f}-V"),
        "wit:denied: needs process.spawn"
    );
    assert!(act(&h, "unknown-call", "").starts_with("failed:unknown function"));

    let entries = audit.entries();
    assert!(
        entries
            .iter()
            .any(|e| e.capability == "fs.read" && e.allowed)
    );
    assert!(
        entries
            .iter()
            .any(|e| e.capability == "fs.read" && !e.allowed)
    );
    assert!(
        entries
            .iter()
            .any(|e| e.capability == "process.spawn" && e.allowed)
    );
    assert!(entries.iter().all(|e| e.plugin == "dev.example.svc"));

    let exit = h.shutdown().unwrap();
    assert_eq!(exit.code, Some(0), "{exit:?}");
    assert!(!h.alive());
    assert!(h.failure().is_none());
}

#[test]
fn escape_attempts_are_contained() {
    let f = Fixture::new("escape");
    let audit = Arc::new(MemoryAudit::default());
    // A file this process holds open without close-on-exec, as a careless
    // part of the host might: the launcher must not hand it on.
    let leak_path = f.path("home/leak.txt");
    std::fs::write(&leak_path, "held by the host").unwrap();
    let leak = std::fs::File::open(&leak_path).unwrap();
    rustix::io::fcntl_setfd(&leak, rustix::io::FdFlags::empty()).unwrap();
    let mut h = start(&f, &[], audit);
    drop(leak);
    let secret = f.path("home/secret.txt");
    let secret = secret.to_str().unwrap();
    let home = f.path("home");
    let outside = f.path("home/planted.txt");
    let own = f.path("data/own.txt");
    // A listening socket of this account (an agent, a session bus, another
    // program's control socket stand in for it).
    let sock = f.path("home/agent.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let sock = sock.to_str().unwrap();
    let data = f.path("data");
    let data = data.to_str().unwrap();

    // Control: unsandboxed, every probe works (or fails for an ordinary
    // reason), so a sandboxed failure is the sandbox's doing.
    assert_eq!(control("read", secret), "ok:top secret");
    assert_eq!(control("tcp", ""), "err:ConnectionRefused");
    // This process reaches the socket; a separate unboxed program should
    // too. On macOS 15.8 the separate program got `NotFound` (run
    // 47272836536); it is shown here, and the boxed attempt below must be
    // refused either way.
    assert!(std::os::unix::net::UnixStream::connect(sock).is_ok());
    let unboxed = control("unix", sock);
    println!("OBSERVED unboxed connect to {sock}: {unboxed}");
    if cfg!(target_os = "linux") {
        assert_eq!(unboxed, "ok");
    }
    assert_eq!(control("spawn", "/bin/true"), "ok");
    assert_eq!(control("listen", ""), "ok");
    assert!(control("processes", "").starts_with("ok"));
    assert_eq!(control("parent-environment", ""), "ok");

    // Sandboxed.
    let probe = |what: &str, arg: &str| act(&h, "probe", &format!("{what}:{arg}"));
    // What the launcher sets up before the plugin runs: no inherited
    // descriptor, a session of its own, no core files and 256 open files,
    // and an environment with nothing but the channel's number.
    assert_eq!(
        probe("held", leak_path.to_str().unwrap()),
        "ok:not held",
        "a descriptor the host held reached the plugin"
    );
    assert_eq!(probe("session", ""), "ok:leader");
    assert_eq!(probe("limits", ""), "ok:core 0 files 256");
    assert_eq!(
        probe("environment", ""),
        format!(
            "ok:{}{}",
            crabitty_brand::ENV_PREFIX,
            crabitty_plugin_rpc::RPC_FD_ENV_SUFFIX
        )
    );
    assert_eq!(
        probe("read", secret),
        "err:PermissionDenied",
        "read outside grants"
    );
    assert_eq!(
        probe("list", home.to_str().unwrap()),
        "err:PermissionDenied"
    );
    assert_eq!(
        probe("write", outside.to_str().unwrap()),
        "err:PermissionDenied"
    );
    assert!(!outside.exists());
    assert_eq!(
        probe("read", own.to_str().unwrap()),
        "ok:mine",
        "own data directory"
    );
    assert_eq!(
        probe("write", f.path("data/new.txt").to_str().unwrap()),
        "ok"
    );
    assert_eq!(probe("read", "/etc/passwd"), "err:PermissionDenied");
    // Linux refuses the socket itself; macOS creates it and refuses the
    // connection.
    assert_eq!(probe("tcp", ""), "err:PermissionDenied", "tcp");
    assert_eq!(probe("unix", sock), "err:PermissionDenied", "unix socket");
    assert_eq!(probe("listen", ""), "err:PermissionDenied", "listen");
    #[cfg(target_os = "linux")]
    assert_eq!(probe("ptrace", ""), "err:PermissionDenied");
    assert_eq!(probe("spawn", "/bin/true"), "err:PermissionDenied", "fork");
    assert_eq!(
        probe("exec", "/usr/bin/true"),
        "err:PermissionDenied",
        "execve"
    );
    assert_eq!(probe("exec", "/bin/sh"), "err:PermissionDenied", "execve");
    // A program written into the data folder never runs.
    assert_eq!(
        probe("exec-copy", data),
        "err:PermissionDenied",
        "exec from the data folder"
    );
    // The host's own environment (secrets in variables) and command line.
    assert_eq!(
        probe("parent-environment", ""),
        "err:PermissionDenied",
        "the host's environment"
    );
    // Signals to the host: Linux scopes signals from Landlock ABI 6 on.
    let line = landlock_line(&h);
    let abi = line
        .split("enforced ABI ")
        .nth(1)
        .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(0);
    if cfg!(target_os = "macos") || abi >= 6 {
        assert_eq!(probe("signal-parent", ""), "err:PermissionDenied", "signal");
    } else {
        println!("OBSERVED Landlock ABI {abi} does not scope signals: {line}");
    }
    assert_eq!(
        probe("processes", ""),
        "err:PermissionDenied",
        "the process list"
    );
    // Over the 256 MiB memory limit: Linux refuses the allocation
    // (`RLIMIT_DATA`); macOS has no such limit, and the supervisor stops
    // the plugin when its footprint passes the limit.
    if cfg!(target_os = "linux") {
        assert_eq!(probe("memory", ""), "err:OutOfMemory");
        assert!(h.alive());
        let exit = h.shutdown().unwrap();
        assert_eq!(exit.code, Some(0));
    } else {
        let r = h.run_action("probe", Some("memory:"), ActionContext::default());
        assert!(matches!(r, Err(CallError::Dead)), "{r:?}");
        match h.failure() {
            Some(Failure::Service(m)) => assert!(m.contains("memory"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(!h.alive());
        let _ = h.shutdown();
    }
}

#[test]
fn unanswered_pings_kill_the_plugin() {
    let f = Fixture::new("ping");
    let mut h = start(&f, &[], Arc::new(MemoryAudit::default()));
    let pid = act(&h, "pid", "");
    // The service stops pumping its channel for a minute.
    let r = h.call(
        crabitty_plugin_rpc::api::names::GUEST_RUN_ACTION,
        &crabitty_plugin_rpc::value::Value::to_bytes(&(
            "stop-answering".to_owned(),
            None::<String>,
            ActionContext::default(),
        )),
        Duration::from_secs(5),
    );
    assert_eq!(r, Err(CallError::Dead));
    let t = Instant::now();
    while h.alive() && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!h.alive());
    match h.failure() {
        Some(Failure::Service(m)) => assert!(m.contains("ping"), "{m}"),
        other => panic!("{other:?}"),
    }
    let exit = h.shutdown().unwrap();
    assert_eq!(exit.code, None, "killed by a signal: {exit:?}");
    assert!(!process_alive(
        pid.trim_start_matches("ok:").parse().unwrap()
    ));
}

#[test]
fn shutdown_kills_after_the_grace_period() {
    let f = Fixture::new("grace");
    let mut h = start(&f, &[], Arc::new(MemoryAudit::default()));
    assert_eq!(act(&h, "ignore-shutdown", ""), "ok");
    let t = Instant::now();
    let exit = h.shutdown().unwrap();
    assert!(
        t.elapsed() >= Duration::from_millis(450),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(exit.code, None, "killed: {exit:?}");
    assert!(h.log().lines().iter().any(|l| l.contains("killing")));
}

#[test]
fn handshake_failures_are_refused() {
    let f = Fixture::new("handshake");
    for name in [
        "svc-silent",
        "svc-bad-nonce",
        "svc-old-protocol",
        "svc-garbage",
    ] {
        f.install_service(name);
        let ctx = ServiceContext {
            timing: Timing {
                handshake: Duration::from_millis(1500),
                ..fast_timing()
            },
            ..ServiceContext::default()
        };
        let t = Instant::now();
        let r = launch_with(&f.plan(name), &[], ctx);
        assert!(
            matches!(r, Err(ServiceError::Protocol(_))),
            "{name}: {:?}",
            r.map(|_| ())
        );
        assert!(t.elapsed() < Duration::from_secs(10));
    }
    // A program that does not exist: the launcher fails before exec.
    let r = launch_with(&f.plan("missing"), &[], ServiceContext::default());
    assert!(
        matches!(r, Err(ServiceError::Exited(_))),
        "{:?}",
        r.map(|_| ())
    );
}

#[test]
fn crashes_restart_until_suspended() {
    let f = Fixture::new("crash");
    let failures = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = failures.clone();
    let ctx = ServiceContext {
        timing: fast_timing(),
        on_failure: Some(Arc::new(move |e| seen.lock().unwrap().push(e))),
        ..ServiceContext::default()
    };
    let mut slot = ServiceSlot::new(f.plan("svc"), Vec::new(), ctx);
    let now = Instant::now();
    for round in 0..3 {
        let h = slot
            .ensure(now)
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
        // `exit` ends the process without a reply.
        let _ = h.run_action("exit", None, ActionContext::default());
        let t = Instant::now();
        while slot.current().is_some_and(ServiceProcess::alive)
            && t.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    assert!(matches!(slot.ensure(now), Err(ServiceError::Suspended)));
    assert!(slot.suspended());
    assert_eq!(failures.lock().unwrap().len(), 3);
    slot.resume();
    assert!(slot.ensure(now).is_ok());
    slot.stop();
}

/// Whether `pid` runs: `ps` lists it and it is not a zombie (which is
/// dead and only waits for its new parent to reap it). `ps` answers the
/// same way on Linux and macOS.
fn process_alive(pid: i32) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&out.stdout);
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}

const FAKE_GUI_ENV: &str = "SVC_E2E_FAKE_GUI_DIR";

/// The "GUI" of [`no_orphan_when_the_gui_dies`]: a separate process (this
/// test binary run again) that launches a service, reports the plugin's pid
/// and waits to be killed. Does nothing in a normal test run.
#[test]
fn fake_gui_role() {
    let Some(dir) = std::env::var_os(FAKE_GUI_ENV) else {
        return;
    };
    let f = Fixture {
        root: PathBuf::from(dir),
    };
    let h = start(&f, &[], Arc::new(MemoryAudit::default()));
    std::fs::write(f.path("plugin.pid"), h.pid().to_string()).unwrap();
    std::thread::sleep(Duration::from_secs(60));
    std::mem::forget(f);
    drop(h);
}

#[test]
fn no_orphan_when_the_gui_dies() {
    let f = Fixture::new("orphan");
    let mut gui = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "fake_gui_role",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(FAKE_GUI_ENV, &f.root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid_file = f.path("plugin.pid");
    let t = Instant::now();
    let pid: i32 = loop {
        if let Some(p) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            break p;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the fake GUI did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(process_alive(pid));
    // SIGKILL: no destructor, no shutdown message; only the kernel's
    // parent-death signal (Linux) or the launcher's watcher (macOS) can
    // end the plugin.
    gui.kill().unwrap();
    gui.wait().unwrap();
    let t = Instant::now();
    while process_alive(pid) && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!process_alive(pid), "plugin {pid} outlived its GUI");
}

/// The temporary folder as the system resolves it (the broker and the
/// sandbox compare resolved paths). macOS: `/tmp` (really `/private/tmp`),
/// not the per-user `TMPDIR` under `/var/folders`, whose length leaves no
/// room under macOS's 103-byte socket path limit for the sockets the
/// fixtures make (the askpass endpoint among them).
fn canonical_temp_dir() -> std::path::PathBuf {
    let t = if cfg!(target_os = "macos") {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    std::fs::canonicalize(&t).unwrap_or(t)
}
