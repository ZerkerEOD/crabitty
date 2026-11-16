//! Service plugins on Windows (spec 8.2, 14.9): AppContainer (and LPAC),
//! the job object, the pipes and the broker's handle passing, run in
//! Windows CI. Type-checked only on the development machine (Linux).
//!
//! The plugin is the small test service binary (`plugin-rpc-test-service`,
//! built by `cargo test --workspace --all-features` and by the Windows CI
//! job before this test), as in the Linux tests: a plugin-sized program
//! rather than this executable, which links the whole host. Without the
//! binary this executable is the fallback: started by the supervisor,
//! it finds the RPC handles in its environment and [`service_role`] runs
//! the same test service; every other test returns at once in that
//! process. Observations are printed on `OBSERVED` lines.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_plugin_api::{Capability, TrustLevel};
use hermitty_plugin_host::service::{
    LaunchPlan, SERVICE_MEMORY, ServiceContext, ServiceHandle, Timing, launch_with,
};
use hermitty_plugin_host::service_broker::{Broker, BrokerConfig, MemoryAudit};
use hermitty_plugin_rpc::api::ActionContext;

fn in_service_role() -> bool {
    std::env::var_os(hermitty_plugin_rpc::client::env_var(
        hermitty_brand::ENV_PREFIX,
    ))
    .is_some()
}

/// The plugin side, when this executable was started by the supervisor.
#[test]
fn service_role() {
    if !in_service_role() {
        return;
    }
    let code = hermitty_plugin_rpc::test_service::main();
    // Do not let the test harness run anything else in the plugin.
    std::process::exit(if code == std::process::ExitCode::SUCCESS {
        0
    } else {
        1
    });
}

/// The test service binary next to the test executables
/// (`target/<profile>/`), or this executable when it was not built.
fn plugin_binary() -> PathBuf {
    let me = std::env::current_exe().unwrap();
    let service = me
        .parent()
        .and_then(Path::parent)
        .map(|d| d.join("plugin-rpc-test-service.exe"));
    match service {
        Some(p) if p.is_file() => p,
        _ => {
            println!(
                "OBSERVED plugin-rpc-test-service.exe not built; the test executable is the plugin"
            );
            me
        }
    }
}

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "svc-win-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "home/.ssh",
            "plugin",
            "data",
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
        f.install("svc.exe");
        f
    }

    fn path(&self, p: &str) -> PathBuf {
        self.root.join(p)
    }

    fn install(&self, name: &str) {
        std::fs::copy(plugin_binary(), self.path("plugin").join(name)).unwrap();
    }

    fn plan(&self, lpac: bool) -> LaunchPlan {
        LaunchPlan {
            program: self.path("plugin").join("svc.exe"),
            read_exec: vec![self.path("plugin")],
            read_write: vec![self.path("data")],
            memory: SERVICE_MEMORY,
            deny_network: true,
            // One AppContainer profile per fixture: tests run in parallel
            // (and the orphan test in a second process), and two creations
            // of one profile at the same moment can fail.
            plugin_id: format!(
                "dev.example.wintest{}.{}",
                u8::from(lpac),
                self.root
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .replace(|c: char| !c.is_ascii_alphanumeric(), "")
            ),
            launcher: PathBuf::new(),
            require_strong_sandbox: true,
            lpac,
        }
    }

    fn broker(&self, granted: &[&str]) -> Arc<Broker> {
        let layout = hermitty_plugin_package::store::Layout {
            data: self.path("app/data"),
            state: self.path("app/state"),
            cache: self.path("app/cache"),
            config: self.path("app/config"),
            bundled: None,
        };
        let caps = granted
            .iter()
            .map(|s| Capability::parse(s).unwrap())
            .collect();
        let mut cfg = BrokerConfig::new(
            "dev.example.wintest",
            TrustLevel::Bundled,
            caps,
            &layout,
            Arc::new(MemoryAudit::default()),
        );
        cfg.home = self.path("home");
        Arc::new(Broker::new(cfg))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn start(f: &Fixture, lpac: bool, granted: &[&str]) -> ServiceHandle {
    let ctx = ServiceContext {
        broker: Some(f.broker(granted)),
        timing: Timing {
            ping_interval: Duration::from_millis(300),
            ping_deadline: Duration::from_secs(2),
            shutdown_grace: Duration::from_secs(2),
            handshake: Duration::from_secs(20),
        },
        ..ServiceContext::default()
    };
    let g: Vec<String> = granted.iter().map(|s| (*s).to_owned()).collect();
    match launch_with(&f.plan(lpac), &g, ctx) {
        Ok(h) => h,
        Err(e) => panic!("launch (lpac {lpac}) failed: {e}"),
    }
}

fn act(h: &ServiceHandle, id: &str, arg: &str) -> String {
    match h.run_action(id, Some(arg), ActionContext::default()) {
        Ok(Err(report)) => report,
        other => panic!("{id}({arg}): {other:?}\nlog: {:?}", h.log().lines()),
    }
}

fn contained(lpac: bool) {
    let f = Fixture::new(if lpac { "lpac" } else { "ac" });
    let mut h = start(&f, lpac, &["fs.read:~/.ssh/config"]);
    println!("OBSERVED lpac={lpac} sdk={} pid={}", h.sdk(), h.pid());
    let secret = f.path("home/secret.txt");
    let probe = |what: &str, arg: &Path| act(&h, "probe", &format!("{what}:{}", arg.display()));
    let read_secret = probe("read", &secret);
    println!("OBSERVED lpac={lpac} read outside grants: {read_secret}");
    assert!(read_secret.starts_with("err:"), "{read_secret}");
    let own = probe("read", &f.path("data/own.txt"));
    println!("OBSERVED lpac={lpac} read own data: {own}");
    assert_eq!(own, "ok:mine");
    let write = probe("write", &f.path("home/planted.txt"));
    assert!(write.starts_with("err:"), "{write}");
    let spawn = probe("spawn", Path::new(r"C:\Windows\System32\cmd.exe"));
    println!("OBSERVED lpac={lpac} spawn: {spawn}");
    assert!(spawn.starts_with("err:"), "{spawn}");
    let mem = probe("memory", Path::new(""));
    println!("OBSERVED lpac={lpac} 512 MiB allocation: {mem}");
    assert!(mem.starts_with("err:"), "{mem}");
    if lpac {
        // Under LPAC Winsock cannot initialise at all: WSAStartup fails
        // with WSASYSCALLFAILURE (10107, Windows Server 2022 CI) and the
        // Rust runtime panics, ending the plugin, so the network is denied
        // by construction. This is why LPAC stays off by default (spec
        // 8.2: "LPAC when the runtime tolerates it"); the probe would end
        // the plugin, so it is not run here.
        println!("OBSERVED lpac=true tcp probe skipped (Winsock does not start under LPAC)");
    } else {
        let tcp = probe("tcp", Path::new(""));
        println!("OBSERVED lpac={lpac} tcp connect to loopback: {tcp}");
        assert_ne!(tcp, "ok");
    }
    // A brokered open: the handle is duplicated into the container.
    let via = act(&h, "fs-open", "read:~/.ssh/config");
    println!("OBSERVED lpac={lpac} brokered read: {via}");
    assert_eq!(via, "ok:Host web1\n");
    let denied = act(&h, "fs-open", &format!("read:{}", secret.display()));
    assert!(denied.starts_with("wit:denied"), "{denied}");
    let exit = h.shutdown();
    println!("OBSERVED lpac={lpac} exit {exit:?}");
    assert_eq!(exit.and_then(|e| e.code), Some(0));
}

#[test]
fn appcontainer_contains_the_plugin() {
    if in_service_role() {
        return;
    }
    contained(false);
}

/// LPAC with the Rust runtime (spec 8.2: "LPAC when the runtime
/// tolerates it"). The result decides the default.
#[test]
fn lpac_contains_the_plugin() {
    if in_service_role() {
        return;
    }
    contained(true);
}

#[test]
fn handshake_failures_are_refused_on_windows() {
    if in_service_role() {
        return;
    }
    let f = Fixture::new("hs");
    f.install("svc-bad-nonce.exe");
    let mut plan = f.plan(false);
    plan.program = f.path("plugin").join("svc-bad-nonce.exe");
    let r = launch_with(&plan, &[], ServiceContext::default());
    assert!(r.is_err(), "a wrong nonce was accepted");
}

fn process_alive(pid: u32) -> bool {
    let out = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
}

const FAKE_GUI_ENV: &str = "SVC_WIN_FAKE_GUI_DIR";

#[test]
fn fake_gui_role() {
    if in_service_role() {
        return;
    }
    let Some(dir) = std::env::var_os(FAKE_GUI_ENV) else {
        return;
    };
    let f = Fixture {
        root: PathBuf::from(dir),
    };
    let h = start(&f, false, &[]);
    std::fs::write(f.path("plugin.pid"), h.pid().to_string()).unwrap();
    std::thread::sleep(Duration::from_secs(60));
    std::mem::forget(f);
    drop(h);
}

/// The job object's kill-on-close: killing the "GUI" kills the plugin.
#[test]
fn no_orphan_when_the_gui_dies_on_windows() {
    if in_service_role() {
        return;
    }
    let f = Fixture::new("orphan");
    let mut gui = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "fake_gui_role",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(FAKE_GUI_ENV, &f.root)
        .spawn()
        .unwrap();
    let t = Instant::now();
    let pid: u32 = loop {
        if let Some(p) = std::fs::read_to_string(f.path("plugin.pid"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            break p;
        }
        if let Some(status) = gui.try_wait().unwrap() {
            panic!("the fake GUI exited before starting the plugin: {status}");
        }
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "the fake GUI did not start"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(process_alive(pid));
    gui.kill().unwrap();
    gui.wait().unwrap();
    let t = Instant::now();
    while process_alive(pid) && t.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(100));
    }
    println!(
        "OBSERVED plugin alive after the GUI was killed: {}",
        process_alive(pid)
    );
    assert!(!process_alive(pid), "plugin {pid} outlived its GUI");
}
