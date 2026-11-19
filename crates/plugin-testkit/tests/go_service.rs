//! The Go SDK's service side against the real supervisor (spec 8, 11.2,
//! 14.4): the Go test service (`sdk/go/examples/testservice`, the twin of
//! the Rust `plugin-rpc-test-service`) is built with `go build`, started by
//! the real supervisor through the real `sandbox-exec` launcher, sandboxed
//! with Landlock and seccomp, and driven over the wire: handshake, pings,
//! brokered `fs` calls with descriptor passing, brokered `process.run`,
//! failed calls, escape probes, handshake misbehaviour, unanswered pings and
//! shutdown. The same assertions as `crates/plugin-host/tests/service_e2e.rs`
//! where the behaviour is the same.
//!
//! Skipped with a message when Go is not installed (CI has no Go) or the
//! workspace binaries are not built (`just test` builds them first).

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crabitty_plugin_api::{Capability, TrustLevel};
use crabitty_plugin_host::activation::Failure;
use crabitty_plugin_host::service::{
    CallError, LaunchPlan, SERVICE_MEMORY, ServiceContext, ServiceError, ServiceHandle,
    ServiceProcess, Timing, launch_with,
};
use crabitty_plugin_host::service_broker::{Broker, BrokerConfig, MemoryAudit};
use crabitty_plugin_rpc::api::{ActionContext, Activation};
use crabitty_plugin_testkit::author::have_program;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn bin_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().and_then(Path::parent).unwrap().to_path_buf()
}

/// The Go test service, built once per test process; `None` (with a
/// SKIPPED line) without Go or without the launcher.
fn go_service() -> Option<PathBuf> {
    static BUILT: OnceLock<Option<PathBuf>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            if !have_program("go") {
                println!("SKIPPED: Go is not installed; the Go service SDK test needs `go`");
                return None;
            }
            let launcher = bin_dir().join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
            if !launcher.is_file() {
                println!(
                    "SKIPPED: {} is missing: build the workspace binaries first \
                     (`cargo build --workspace --all-features --bins`, as `just test` does)",
                    launcher.display()
                );
                return None;
            }
            let out_dir = std::env::temp_dir().join(format!("go-svc-build-{}", std::process::id()));
            std::fs::create_dir_all(&out_dir).unwrap();
            let out = out_dir.join("svc");
            let t = Instant::now();
            let st = std::process::Command::new("go")
                .current_dir(repo().join("sdk/go"))
                .env("CGO_ENABLED", "0")
                .args(["build", "-trimpath", "-o"])
                .arg(&out)
                .arg("./examples/testservice")
                .status()
                .expect("go build");
            assert!(st.success(), "go build of the test service failed");
            println!(
                "OBSERVED: go build of the test service took {:?}, {} bytes",
                t.elapsed(),
                std::fs::metadata(&out).unwrap().len()
            );
            Some(out)
        })
        .clone()
}

struct Fixture {
    root: PathBuf,
    service: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Option<Self> {
        let service = go_service()?;
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "go-svc-e2e-{}-{}-{tag}",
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
        let f = Self { root, service };
        f.install("svc");
        Some(f)
    }

    fn path(&self, p: &str) -> PathBuf {
        self.root.join(p)
    }

    /// Copies the service into `plugin/` under `name` (its name selects
    /// handshake misbehaviour).
    fn install(&self, name: &str) {
        std::fs::copy(&self.service, self.path("plugin").join(name)).unwrap();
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
            plugin_id: "dev.example.gosvc".into(),
            launcher: bin_dir().join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME),
            require_strong_sandbox: true,
            lpac: false,
        }
    }

    fn broker(&self, granted: &[&str], audit: Arc<MemoryAudit>) -> Arc<Broker> {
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
        let mut cfg = BrokerConfig::new(
            "dev.example.gosvc",
            TrustLevel::Bundled,
            caps,
            &layout,
            audit,
        );
        cfg.home = self.path("home");
        cfg.program_dirs = vec![self.path("bin")];
        cfg.agent_socket = None;
        cfg.flatpak = false;
        Arc::new(Broker::new(cfg))
    }

    fn start(&self, granted: &[&str], audit: Arc<MemoryAudit>) -> ServiceHandle {
        let ctx = ServiceContext {
            broker: Some(self.broker(granted, audit)),
            timing: fast_timing(),
            ..ServiceContext::default()
        };
        let g: Vec<String> = granted.iter().map(|s| (*s).to_owned()).collect();
        match launch_with(&self.plan("svc"), &g, ctx) {
            Ok(h) => h,
            Err(e) => panic!("launch failed: {e}"),
        }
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

fn act(h: &ServiceHandle, id: &str, arg: &str) -> String {
    match h.run_action(id, Some(arg), ActionContext::default()) {
        Ok(Err(report)) => report,
        other => panic!("{id}({arg}): {other:?}"),
    }
}

#[test]
fn go_service_end_to_end_in_the_sandbox() {
    let Some(f) = Fixture::new("e2e") else { return };
    f.fake_program("ssh-keygen", "echo \"keygen $*\"");
    let audit = Arc::new(MemoryAudit::default());
    let granted = [
        "fs.read:~/.ssh/config",
        "fs.write:~/.ssh/config.d/*",
        "process.spawn:ssh-keygen",
    ];
    let t = Instant::now();
    let mut h = f.start(&granted, audit.clone());
    println!(
        "OBSERVED: Go service launched and handshaken in {:?}",
        t.elapsed()
    );
    assert_eq!(h.sdk(), "go-test/0");
    assert!(h.alive());
    let landlock = {
        let t = Instant::now();
        loop {
            if let Some(l) = h
                .log()
                .lines()
                .into_iter()
                .find(|l| l.contains("sandbox-exec: landlock"))
            {
                break l;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "no launcher report");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    println!("OBSERVED {landlock}");
    assert!(landlock.contains("enforced") && !landlock.contains("not enforced"));

    let info = Activation {
        reason: "onStartupFinished".into(),
        api_version: crabitty_plugin_api::API_VERSION.into(),
        host_version: "0.0.0".into(),
        granted: granted.iter().map(|s| (*s).to_owned()).collect(),
        restored_state: None,
    };
    assert_eq!(h.activate(&info), Ok(Ok(())));

    // Brokered read: the descriptor crosses the socket (SCM_RIGHTS); the
    // plugin itself cannot open the file.
    let home = f.path("home");
    let cfg = format!("{}/.ssh/config", home.display());
    assert_eq!(act(&h, "fs-open", &format!("read:{cfg}")), "ok:Host web1\n");
    assert_eq!(
        act(&h, "probe", &format!("read:{cfg}")),
        "err:PermissionDenied"
    );
    assert_eq!(act(&h, "fs-open", "read:~/.ssh/config"), "ok:Host web1\n");
    let secret = format!("{}/secret.txt", home.display());
    assert_eq!(
        act(&h, "fs-open", &format!("read:{secret}")),
        "wit:denied: needs fs.read"
    );
    assert!(act(&h, "fs-stat", "~/.ssh/config").starts_with("ok:10:false"));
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
    assert_eq!(
        act(
            &h,
            "process",
            "ssh-keygen\u{1f}-l\u{1f}-f\u{1f}~/.ssh/config"
        ),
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

    // Escape attempts from Go code inside the sandbox.
    let probe = |what: &str, arg: &str| act(&h, "probe", &format!("{what}:{arg}"));
    assert_eq!(probe("read", &secret), "err:PermissionDenied");
    assert_eq!(probe("read", "/etc/passwd"), "err:PermissionDenied");
    assert_eq!(
        probe("write", f.path("home/planted.txt").to_str().unwrap()),
        "err:PermissionDenied"
    );
    assert!(!f.path("home/planted.txt").exists());
    assert_eq!(
        probe("read", f.path("data/own.txt").to_str().unwrap()),
        "ok:mine"
    );
    assert_eq!(probe("tcp", ""), "err:PermissionDenied", "socket()");
    let spawn = probe("spawn", "/bin/true");
    println!("OBSERVED: Go spawn probe in the sandbox: {spawn}");
    assert_ne!(spawn, "ok", "a sandboxed Go service started a process");
    assert_eq!(probe("exec", "/usr/bin/true"), "err:PermissionDenied");
    assert!(h.alive(), "the Go runtime survived the probes");

    let exit = h.shutdown().unwrap();
    assert_eq!(exit.code, Some(0), "{exit:?}");
    assert!(h.failure().is_none());
}

#[test]
fn go_service_handshake_failures_and_dead_pings() {
    let Some(f) = Fixture::new("hs") else { return };
    for name in [
        "svc-silent",
        "svc-bad-nonce",
        "svc-old-protocol",
        "svc-garbage",
    ] {
        f.install(name);
        let ctx = ServiceContext {
            timing: Timing {
                handshake: Duration::from_millis(1500),
                ..fast_timing()
            },
            ..ServiceContext::default()
        };
        let r = launch_with(&f.plan(name), &[], ctx);
        assert!(
            matches!(r, Err(ServiceError::Protocol(_))),
            "{name}: {:?}",
            r.map(|_| ())
        );
    }
    // A service that stops reading its channel misses its pings and dies.
    let mut h = f.start(&[], Arc::new(MemoryAudit::default()));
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
    assert!(
        matches!(h.failure(), Some(Failure::Service(ref m)) if m.contains("ping")),
        "{:?}",
        h.failure()
    );
    let _ = h.shutdown();
}
