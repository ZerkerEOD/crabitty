//! The host binds world `plugin-ext` (remote-sessions spec 16.2): every
//! 1.0-draft component still loads and runs, and the 1.1 exports are found
//! when a component has them. The components are the committed ones: the
//! test kit's 1.0 fixtures (built by the Phase 4 SDKs) and the Rust SDK's
//! 1.1 template (`crates/plugin-api/tests/fixtures/sdk-1.1-template.wasm`).
//! The host now binds `plugin-ext2` (API 1.2), which includes `plugin-ext`:
//! the same components load unchanged, and so does the template built by
//! the 1.2 SDK (`sdk-1.2-template.wasm`), which exports `windows-guest`.
//! Since API 1.3 the host binds `plugin-ext3`, which includes
//! `plugin-ext2`: the same components load unchanged again.
//! Each instance runs on a real plugin worker, so a hook call
//! goes through the same path as in the session daemon.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::plugins::{HookReplier, NoPanes};
use crabitty_plugin_api::{Manifest, TrustLevel};
use crabitty_plugin_host::HostMode;
use crabitty_plugin_host::activation::Failure;
use crabitty_plugin_host::aot::{AotCache, sha256};
use crabitty_plugin_host::caps::GrantSet;
use crabitty_plugin_host::env::{HostEnv, HostServices, PluginShared, RequestQueue};
use crabitty_plugin_host::hostloop::HostMsg;
use crabitty_plugin_host::pluginlog::PluginLog;
use crabitty_plugin_host::remote::PendingHook;
use crabitty_plugin_host::runtime::{Limits, Runtime, engine_config};
use crabitty_plugin_host::seams::Compiler;
use crabitty_plugin_host::worker::{self, Call, PreCache, Spec, WorkerEvent, WorkerMsg};
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_rpc::remote as rr;

struct Cranelift;

impl Compiler for Cranelift {
    fn compile(&self, input: &Path, output: &Path) -> Result<(), String> {
        let engine = wasmtime::Engine::new(&engine_config()).map_err(|e| e.to_string())?;
        let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
        let out = engine
            .precompile_component(&bytes)
            .map_err(|e| format!("{e:?}"))?;
        std::fs::write(output, out).map_err(|e| e.to_string())
    }
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn manifest() -> Manifest {
    let text = "manifest = 1\nid = \"dev.example.compat\"\nname = \"Compat\"\n\
                version = \"1.0.0\"\napi = \"1.0.0-draft.1\"\nkind = \"component\"\n\
                hosts = [\"gui\", \"daemon\"]\ncapabilities = [\"ui.notify\", \"ui.status\", \"ui.prompt\", \"ui.panel\", \"ui.file-dialog\", \"clipboard.write\", \"terminal.info\", \"pane.open\", \"profiles\", \"secrets\"]\n[entry]\ncomponent = \"x.wasm\"\n\
                [[hook]]\nname = \"claude\"\n";
    Manifest::parse(text.as_bytes()).unwrap()
}

struct Running {
    tx: std::sync::mpsc::Sender<WorkerMsg>,
    rx: Receiver<HostMsg>,
    shared: Arc<PluginShared>,
    _dir: TempDir,
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp(name: &str) -> TempDir {
    // A counter, not `Instant`'s `Debug` text: on Windows that holds `:`,
    // which no file name may.
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "plugin-api11-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&d).unwrap();
    TempDir(d)
}

/// Activates `component` on a worker of a headless host.
fn start(component: &Path, name: &str, mode: HostMode) -> Result<Running, Failure> {
    start_as(component, name, mode, manifest())
}

/// [`start`] with the component's own manifest.
fn start_as(
    component: &Path,
    name: &str,
    mode: HostMode,
    manifest: Manifest,
) -> Result<Running, Failure> {
    let dir = temp(name);
    let (htx, hrx) = channel();
    let mut env = HostEnv::new(
        Arc::new(RequestQueue::default()),
        Arc::new(NoPanes),
        HostServices::default(),
        htx,
        Layout {
            data: dir.0.join("data"),
            state: dir.0.join("state"),
            cache: dir.0.join("cache"),
            config: dir.0.join("config"),
            bundled: None,
        },
    );
    env.mode = mode;
    let env = Arc::new(env);
    let m = Arc::new(manifest);
    let grants = Arc::new(GrantSet::compute(&m, TrustLevel::Bundled, &[]));
    let shared = Arc::new(PluginShared::new(
        m,
        TrustLevel::Bundled,
        grants,
        Arc::new(PluginLog::default()),
        Limits::default(),
        1,
        env,
    ));
    // A GUI-mode environment, so the fixtures' UI calls work as they did
    // (the worker path of hook calls is the same in both modes).
    if mode == HostMode::Gui {
        crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "test");
    }
    let rt = Runtime::for_mode(mode).expect("engine");
    let bytes = std::fs::read(component).unwrap();
    let (tx, rx) = worker::channel();
    let spec = Spec {
        shared: shared.clone(),
        engine: rt.engine().clone(),
        linker: rt.linker().expect("linker of plugin-ext"),
        ticker: rt.ticker().clone(),
        component: component.to_owned(),
        sha256: sha256(&bytes),
        aot: AotCache::new(dir.0.join("aot")),
        compiler: Arc::new(Cranelift),
        pre: PreCache::default(),
        reason: "onHook:claude".into(),
        restored: None,
        generation: 1,
    };
    worker::spawn(spec, rx).unwrap();
    // Keep the runtime (engine, ticker) alive with the worker.
    std::mem::forget(rt);
    loop {
        match hrx
            .recv_timeout(Duration::from_secs(120))
            .expect("worker report")
        {
            HostMsg::Worker {
                event: WorkerEvent::Activated { .. },
                ..
            } => break,
            HostMsg::Worker {
                event: WorkerEvent::Failed(f),
                ..
            } => return Err(f),
            _ => {}
        }
    }
    Ok(Running {
        tx,
        rx: hrx,
        shared,
        _dir: dir,
    })
}

/// Runs a hook call through the worker and returns the caller's answer.
fn hook(r: &Running, call_id: u64) -> Option<Vec<u8>> {
    let got: Arc<Mutex<Option<Option<Vec<u8>>>>> = Arc::new(Mutex::new(None));
    let g = got.clone();
    r.shared.ext.hooks.lock().unwrap().insert(
        call_id,
        PendingHook {
            reply: HookReplier::new(move |a| *g.lock().unwrap() = Some(a)),
            deadline: Instant::now() + Duration::from_secs(30),
        },
    );
    r.tx.send(WorkerMsg::Call(Call::Hook(rr::HookCall {
        call_id,
        hook: "claude".into(),
        args: vec!["PreToolUse".into()],
        payload: b"{}".to_vec(),
        pane: Some(7),
        verified: false,
    })))
    .unwrap();
    loop {
        match r.rx.recv_timeout(Duration::from_secs(30)).expect("report") {
            HostMsg::Worker {
                event: WorkerEvent::Done { .. },
                ..
            } => break,
            HostMsg::Worker {
                event: WorkerEvent::Failed(f),
                ..
            } => panic!("the instance failed: {}", f.message()),
            _ => {}
        }
    }
    let answer = got.lock().unwrap().take();
    answer.expect("the hook call was answered")
}

/// A fixture's own manifest (the worker runs a hook call whether or not
/// the manifest declares the hook; the host's routing checks that).
fn own_manifest(path: &Path) -> Manifest {
    let text = std::fs::read(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    Manifest::parse(&text).unwrap_or_else(|e| panic!("{path:?}: {e}"))
}

#[test]
fn every_1_0_component_still_loads_and_a_hook_gets_no_decision() {
    // Each component with the manifest it was written for, so its own
    // `activate` accepts it: every one must link, instantiate and
    // activate on `plugin-ext` (a refusal of any kind fails the test).
    let fixtures = root().join("plugin-testkit/fixtures");
    let sdk = root().join("../sdk/rust");
    for (name, manifest) in [
        ("hello", sdk.join("template/plugin.toml")),
        ("notes", sdk.join("examples/notes/plugin.toml")),
        ("probe", fixtures.join("probe/plugin.toml")),
        ("probe-without-links", fixtures.join("probe/plugin.toml")),
        ("conformance-rust", fixtures.join("conformance.toml")),
    ] {
        let path = fixtures.join(format!("{name}.wasm"));
        let r = start_as(&path, name, HostMode::Gui, own_manifest(&manifest))
            .unwrap_or_else(|f| panic!("{name} does not load on plugin-ext: {}", f.message()));
        // No `hooks-guest` export: fail open, at once.
        assert_eq!(hook(&r, 1), None, "{name}");
        let _ = r.tx.send(WorkerMsg::Stop {
            save_state: false,
            quitting: false,
        });
    }
}

#[test]
fn the_1_1_template_loads_and_its_default_hook_answer_is_none() {
    let path = root().join("plugin-api/tests/fixtures/sdk-1.1-template.wasm");
    let r = start(&path, "template", HostMode::Gui).unwrap_or_else(|f| panic!("{}", f.message()));
    assert_eq!(hook(&r, 2), None);
    assert!(
        r.shared.ext.hooks.lock().unwrap().is_empty(),
        "answered calls leave nothing pending"
    );
    let _ = r.tx.send(WorkerMsg::Stop {
        save_state: false,
        quitting: false,
    });
}

#[test]
fn the_1_2_template_loads_and_runs_as_the_older_ones_do() {
    let path = root().join("plugin-api/tests/fixtures/sdk-1.2-template.wasm");
    let r = start(&path, "template12", HostMode::Gui).unwrap_or_else(|f| panic!("{}", f.message()));
    assert_eq!(hook(&r, 3), None);
    let _ = r.tx.send(WorkerMsg::Stop {
        save_state: false,
        quitting: false,
    });
}
