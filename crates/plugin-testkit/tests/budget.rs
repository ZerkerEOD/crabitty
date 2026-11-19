//! The installed-but-inactive budget (plugins spec 13.2, 4.1): with two
//! service plugins and twenty component plugins installed and none
//! activated, nothing starts before the first frame, and after it no
//! process is spawned, no plugin thread runs and nothing is compiled until
//! an activation event; the event then starts exactly that plugin.
//!
//! One test in its own binary: it reads this process's threads and
//! children, and sets the process-wide first-frame mark itself.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::events::CommandLog;
use crabitty_core::plugins::{BridgeError, BridgeStart, Invocation, PluginBridge, PluginState};
use crabitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};
use crabitty_plugin_api::{Manifest, TrustLevel};
use crabitty_plugin_host::{HostOptions, HostServices, PluginHost, ServiceOptions};
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_testkit::{CountingCompiler, FakePanes, fixtures_dir};

fn bin(name: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let p = exe.parent().and_then(Path::parent).unwrap().join(name);
    assert!(
        p.is_file(),
        "{} is missing: build the workspace binaries first",
        p.display()
    );
    p
}

/// Processes whose parent is this process.
fn children() -> Vec<u32> {
    let me = std::process::id();
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        // `pid (comm) state ppid ...`; comm may contain spaces.
        let Some(rest) = stat.rsplit_once(") ").map(|(_, r)| r) else {
            continue;
        };
        if rest.split(' ').nth(1).and_then(|p| p.parse::<u32>().ok()) == Some(me) {
            out.push(pid);
        }
    }
    out
}

/// Names of this process's threads.
fn threads() -> Vec<String> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("comm")).ok())
        .map(|s| s.trim().to_owned())
        .collect()
}

fn plugin_threads() -> Vec<String> {
    threads()
        .into_iter()
        .filter(|t| {
            (t.starts_with("plugin-") && t != "plugin-host")
                || t.starts_with("service")
                || t.starts_with("epoch")
        })
        .collect()
}

fn install(layout: &Layout, text: &str, file: &str, bytes: &[u8]) -> IndexEntry {
    let manifest = Manifest::parse(text.as_bytes()).unwrap();
    let dir = layout.version_dir(&manifest.id, &manifest.version);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(dir.join("plugin.toml"), text).unwrap();
    let entry = dir.join(file);
    std::fs::write(&entry, bytes).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    IndexEntry {
        manifest_stamp: FileStamp::of(&dir.join("plugin.toml")).unwrap_or_default(),
        entry_sha256: crabitty_plugin_host::aot::sha256(bytes),
        trust: TrustLevel::Bundled,
        enabled: true,
        dir,
        palette: Vec::new(),
        profiles: Vec::new(),
        manifest,
    }
}

#[test]
fn installed_plugins_cost_nothing_until_activated() {
    let root = std::env::temp_dir().join(format!("plugin-budget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let layout = Layout {
        data: root.join("data"),
        state: root.join("state"),
        cache: root.join("cache"),
        config: root.join("config"),
        bundled: None,
    };
    let probe = std::fs::read_to_string(fixtures_dir().join("probe/plugin.toml")).unwrap();
    let wasm = std::fs::read(fixtures_dir().join("probe.wasm")).unwrap();
    let mut entries = Vec::new();
    for i in 0..20 {
        let text = probe.replace(
            "id = \"dev.test.probe\"",
            &format!("id = \"dev.test.p{i:02}\""),
        );
        entries.push(install(&layout, &text, "probe.wasm", &wasm));
    }
    let service = std::fs::read(bin("plugin-rpc-test-service")).unwrap();
    for i in 0..2 {
        let text = format!(
            "manifest = 1\nid = \"dev.test.s{i}\"\nname = \"S{i}\"\nversion = \"1.0.0\"\n\
             api = \"1.0.0-draft.1\"\nkind = \"service\"\npriority = \"on-demand\"\n\
             capabilities = []\n\n[entry]\nlinux = \"bin/svc\"\nwindows = \"bin/svc.exe\"\n\n\
             [[actions]]\nname = \"pid\"\ntitle = \"pid\"\n"
        );
        entries.push(install(&layout, &text, "bin/svc", &service));
    }
    crabitty_plugin_host::indexio::write(
        &layout,
        &ManifestIndex {
            api_version: crabitty_plugin_api::API_VERSION.into(),
            entries,
        },
    )
    .unwrap();

    let compiler = Arc::new(CountingCompiler::default());
    let mut services = HostServices {
        compiler: compiler.clone(),
        service: ServiceOptions {
            tool: Some(bin(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)),
            home: Some(root.join("home")),
            program_dirs: Some(vec![root.join("bin")]),
            runtime_dir: Some(root.join("run")),
            agent: false,
            ..ServiceOptions::default()
        },
        ..HostServices::default()
    };
    services.secrets = Arc::new(crabitty_plugin_testkit::FakeSecrets::default());
    let mut options = HostOptions::new(layout.clone(), crabitty_config::model::Plugins::default());
    options.services = services;
    let panes = Arc::new(FakePanes::default());
    let start = || BridgeStart {
        waker: Arc::new(NoWake),
        panes: panes.clone(),
        commands: Arc::new(CommandLog::new()),
    };
    let base_threads = threads().len();

    // Before the first frame: refused, nothing started.
    let mut host = PluginHost::new(options);
    if !crabitty_core::trace::first_frame_presented() {
        assert_eq!(host.start(start()), Err(BridgeError::BeforeFirstFrame));
        assert!(!threads().iter().any(|t| t == "plugin-host"));
        assert_eq!(threads().len(), base_threads);
        crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "budget");
    }
    assert!(children().is_empty());

    // After it: the index is read and published; nothing else runs.
    host.start(start()).unwrap();
    host.ui_idle();
    let end = Instant::now() + Duration::from_secs(10);
    while host.contributions().plugins.len() < 22 {
        assert!(Instant::now() < end, "the index was not published");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(host.wait_idle(Duration::from_secs(10)));
    // Longer than the idle band would wait for a window's report.
    std::thread::sleep(Duration::from_millis(600));
    let c = host.contributions();
    assert!(
        c.plugins.iter().all(|p| p.state == PluginState::Idle),
        "{:?}",
        c.plugins
            .iter()
            .map(|p| (&p.id, &p.state))
            .collect::<Vec<_>>()
    );
    assert!(
        children().is_empty(),
        "a process was spawned: {:?}",
        children()
    );
    assert!(plugin_threads().is_empty(), "{:?}", plugin_threads());
    assert_eq!(compiler.count.load(Ordering::SeqCst), 0, "nothing compiled");
    assert!(
        !layout.aot_dir().exists()
            || std::fs::read_dir(layout.aot_dir())
                .unwrap()
                .next()
                .is_none()
    );

    // An activation event starts exactly that plugin.
    host.run_action(
        &ActionRef::parse("dev.test.s0.pid").unwrap(),
        Invocation::default(),
    )
    .unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while host.state("dev.test.s0") != Some(PluginState::Active) {
        assert!(Instant::now() < end, "{:?}", host.plugin_log("dev.test.s0"));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(host.wait_idle(Duration::from_secs(10)));
    assert_eq!(children().len(), 1, "one service process");
    assert_eq!(host.state("dev.test.s1"), Some(PluginState::Idle));
    assert_eq!(compiler.count.load(Ordering::SeqCst), 0);
    host.shutdown();
    let end = Instant::now() + Duration::from_secs(10);
    while !children().is_empty() {
        assert!(Instant::now() < end, "the service outlived the host");
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = std::fs::remove_dir_all(&root);
}

struct NoWake;
impl crabitty_core::Waker for NoWake {
    fn wake(&self) {}
}
