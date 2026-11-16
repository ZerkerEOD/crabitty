//! One directory layout (plugins spec 7.6): a plugin the `hermitty-plugin`
//! tool installs is found, with its grants, by the plugin host the GUI
//! creates (`platform::PlatformFactory`, the factory the GUI binary and the
//! Windows shell install), when both resolve their directories from the
//! same environment through the one resolver (`hermitty_config::dirs`).
//!
//! The tool runs as a child process with only that environment; the host
//! side resolves the same environment explicitly (a test never changes its
//! own process environment).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_config::ActionRef;
use hermitty_config::dirs::AppDirs;
use hermitty_core::plugins::{
    BridgeFactory, BridgeStart, Invocation, PluginRequest, PluginsConfig,
};
use hermitty_plugin_host::platform::PlatformFactory;
use hermitty_plugin_host::seams::ToolCompiler;
use hermitty_plugin_package::store::Layout;

fn tool() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().and_then(Path::parent).unwrap().join(format!(
        "{}{}",
        hermitty_brand::PLUGIN_TOOL_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin-testkit/fixtures")
}

struct NoWake;
impl hermitty_core::Waker for NoWake {
    fn wake(&self) {}
}

#[test]
fn the_host_finds_what_the_tool_installed_with_its_grants() {
    let root = std::env::temp_dir().join(format!("hplug-layout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut env: BTreeMap<&str, OsString> = BTreeMap::new();
    for (k, v) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_CACHE_HOME", "cache"),
        ("LOCALAPPDATA", "local"),
        ("APPDATA", "config"),
    ] {
        env.insert(k, root.join(v).into_os_string());
    }

    // The SDK template's manifest and component, packed and installed by
    // the tool (unsigned: `ui.notify` is an install-time grant).
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/rust/template/plugin.toml"),
        src.join("plugin.toml"),
    )
    .unwrap();
    std::fs::copy(fixtures().join("hello.wasm"), src.join("hello_plugin.wasm")).unwrap();
    let pkg = root.join("hello.pkg");
    let run = |args: &[&std::ffi::OsStr]| {
        let mut c = Command::new(tool());
        c.args(args).env_clear();
        c.env("PATH", std::env::var_os("PATH").unwrap_or_default());
        if let Some(v) = std::env::var_os("SYSTEMROOT") {
            c.env("SYSTEMROOT", v);
        }
        for (k, v) in &env {
            c.env(k, v);
        }
        let o = c.output().unwrap();
        assert!(
            o.status.success(),
            "{args:?}:\n{}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    run(&["pack".as_ref(), src.as_os_str(), pkg.as_os_str()]);
    let out = run(&["install".as_ref(), pkg.as_os_str(), "--yes".as_ref()]);
    assert!(out.contains("installed dev.example.hello 0.1.0"), "{out}");

    // The host the GUI creates, over the same environment.
    let dirs = AppDirs::resolve(cfg!(windows), &|k| env.get(k).cloned(), Some(&tool()))
        .expect("directories");
    let layout = Layout::from_dirs(dirs);
    assert!(
        layout.grants_file().is_file(),
        "grants where the host looks"
    );
    // The install compiled the component into the host's AOT cache.
    let sealed = std::fs::read_dir(layout.aot_dir())
        .map(|d| {
            d.filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().ends_with(".sha256"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(sealed, 1, "one sealed artefact after install");
    let capability_log = layout.capability_log();
    let factory = PlatformFactory::new()
        .with_layout(layout)
        .with_compiler(Arc::new(ToolCompiler { tool: tool() }));
    if !hermitty_core::trace::first_frame_presented() {
        hermitty_core::trace::mark_at(hermitty_core::trace::FIRST_FRAME_MARK, 1, "test");
    }
    let mut host = factory.create(&PluginsConfig::default());
    host.start(BridgeStart {
        waker: Arc::new(NoWake),
        panes: Arc::new(hermitty_core::plugins::NoPanes),
        commands: Arc::new(hermitty_core::instance::CommandLog::new()),
    })
    .expect("host starts");

    let greet = ActionRef::parse("dev.example.hello.greet").unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let c = host.contributions();
        if c.palette.iter().any(|e| e.action == greet) {
            let s = c
                .plugins
                .iter()
                .find(|p| p.id == "dev.example.hello")
                .unwrap();
            assert_eq!(s.trust, "unsigned");
            break;
        }
        assert!(Instant::now() < end, "the host never listed the plugin");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Running it needs the `ui.notify` grant the install recorded.
    host.run_action(&greet, Invocation::default()).unwrap();
    let mut seen = Vec::new();
    let notified = loop {
        seen.extend(host.take_requests());
        if let Some(n) = seen.iter().find_map(|r| match r {
            PluginRequest::Notify { title, body, .. } => Some(format!("{title} {body}")),
            _ => None,
        }) {
            break n;
        }
        assert!(Instant::now() < end, "no notification: {seen:?}");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(!notified.is_empty());
    // The use went to the store's capability log, in the package format.
    let log = std::fs::read_to_string(&capability_log).unwrap_or_default();
    assert!(
        log.lines()
            .any(|l| l.contains("\"plugin\":\"dev.example.hello\"")
                && l.contains("\"cap\":\"ui.notify\"")),
        "{log}"
    );
    host.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}
