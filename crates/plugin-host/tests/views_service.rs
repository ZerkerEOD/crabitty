//! Views end to end through a real host thread (`docs/specs/plugins.md`
//! 25.2): a window's request starts a plugin that is not running and gets
//! its answer back unchanged; a plugin without the `views-guest` export
//! answers with a sentence. The service case runs the test service through
//! the real launcher (Linux); the component case runs the committed probe
//! component of the test kit, which was built before views and so has no
//! `views-guest` export. Every directory is inside a temporary root;
//! nothing touches the user's home.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::events::CommandLog;
use crabitty_core::plugins::{Contributions, PluginRequest, PluginState};
#[cfg(target_os = "linux")]
use crabitty_core::views::{Body, Hits};
use crabitty_core::views::{ViewAnswer, ViewRequest};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};
use crabitty_plugin_host::env::{HostEnv, HostServices, RequestQueue};
use crabitty_plugin_host::hostloop::{HostLoop, HostMsg, LoopConfig};
use crabitty_plugin_host::pluginlog::PluginLog;
use crabitty_plugin_host::runtime::engine_config;
use crabitty_plugin_host::seams::Compiler;
use crabitty_plugin_host::view_calls::ViewMsg;
use crabitty_plugin_package::store::Layout;

/// How long a step may take (the first activation compiles the component).
const WAIT: Duration = Duration::from_secs(300);

/// Compiles components in this process.
struct Cranelift;

impl Compiler for Cranelift {
    fn compile(&self, input: &Path, output: &Path) -> Result<(), String> {
        let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
        let engine = wasmtime::Engine::new(&engine_config()).map_err(|e| e.to_string())?;
        let out = engine
            .precompile_component(&bytes)
            .map_err(|e| format!("{e:?}"))?;
        std::fs::write(output, out).map_err(|e| e.to_string())
    }
}

/// A host thread on its own directories, and the requests it files for
/// the UI thread.
struct Fx {
    root: PathBuf,
    tx: Sender<HostMsg>,
    requests: Arc<RequestQueue>,
    seen: Mutex<Vec<PluginRequest>>,
    contributions: Arc<Mutex<Arc<Contributions>>>,
    logs: Arc<Mutex<HashMap<String, Arc<PluginLog>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Fx {
    fn root(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("plugin-views-e2e-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn layout(root: &Path) -> Layout {
        Layout {
            data: root.join("data"),
            state: root.join("state"),
            cache: root.join("cache"),
            config: root.join("config"),
            bundled: None,
        }
    }

    /// Installs `manifest` with `entry` (a file) as `entry_name` and
    /// writes an index that lists it.
    fn install(root: &Path, manifest: &str, entry: &Path, entry_name: &str) {
        let layout = Self::layout(root);
        let m = crabitty_plugin_api::Manifest::parse(manifest.as_bytes()).unwrap();
        let dir = layout.version_dir(&m.id, &m.version);
        let target = dir.join(entry_name);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(dir.join("plugin.toml"), manifest).unwrap();
        std::fs::copy(entry, &target).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let bytes = std::fs::read(&target).unwrap();
        let e = IndexEntry {
            manifest: m,
            trust: TrustLevel::Bundled,
            enabled: true,
            dir: dir.clone(),
            manifest_stamp: FileStamp::of(&dir.join("plugin.toml")).unwrap(),
            entry_sha256: crabitty_plugin_host::aot::sha256(&bytes),
            palette: Vec::new(),
            profiles: Vec::new(),
        };
        crabitty_plugin_host::indexio::write(
            &layout,
            &ManifestIndex {
                api_version: crabitty_plugin_api::API_VERSION.into(),
                entries: vec![e],
            },
        )
        .unwrap();
    }

    fn start(root: PathBuf, services: HostServices) -> Self {
        crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "test");
        let (tx, rx) = channel();
        let requests = Arc::new(RequestQueue::default());
        let env = HostEnv::new(
            requests.clone(),
            Arc::new(crabitty_core::plugins::NoPanes),
            services,
            tx.clone(),
            Self::layout(&root),
        );
        let contributions = Arc::new(Mutex::new(Arc::new(Contributions::default())));
        let logs = Arc::new(Mutex::new(HashMap::new()));
        let cfg = LoopConfig {
            env: Arc::new(env),
            config: crabitty_config::model::Plugins::default(),
            commands: Arc::new(CommandLog::new()),
            contributions: contributions.clone(),
            logs: logs.clone(),
            published: Arc::default(),
        };
        let thread = std::thread::spawn(move || HostLoop::new(cfg).run(rx));
        let _ = tx.send(HostMsg::UiIdle);
        Self {
            root,
            tx,
            requests,
            seen: Mutex::new(Vec::new()),
            contributions,
            logs,
            thread: Some(thread),
        }
    }

    fn ask(&self, plugin: &str, view: &str, id: u64, request: ViewRequest) {
        self.tx
            .send(HostMsg::View(ViewMsg::Request {
                plugin: plugin.into(),
                view: view.into(),
                id,
                request,
            }))
            .unwrap();
    }

    /// The answer to request `id`, waiting for it.
    fn answer(&self, id: u64) -> ViewAnswer {
        let end = Instant::now() + WAIT;
        loop {
            {
                let mut seen = self.seen.lock().unwrap();
                seen.extend(self.requests.take());
                if let Some(a) = seen.iter().find_map(|r| match r {
                    PluginRequest::ViewAnswer { id: i, answer, .. } if *i == id => {
                        Some(answer.clone())
                    }
                    _ => None,
                }) {
                    return a;
                }
            }
            assert!(
                Instant::now() < end,
                "no answer to {id}; logs: {:#?}",
                self.logs
                    .lock()
                    .unwrap()
                    .values()
                    .map(|l| l.lines())
                    .collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn state(&self, id: &str) -> Option<PluginState> {
        self.contributions
            .lock()
            .unwrap()
            .plugins
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.state.clone())
    }

    fn log(&self, id: &str) -> Vec<String> {
        self.logs
            .lock()
            .unwrap()
            .get(id)
            .map(|l| l.lines())
            .unwrap_or_default()
    }

    fn wait(&self, what: &str, f: impl Fn(&Self) -> bool) {
        let end = Instant::now() + WAIT;
        while !f(self) {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let (tx, rx) = channel();
        let _ = self.tx.send(HostMsg::Shutdown(tx));
        let _ = rx.recv_timeout(Duration::from_secs(20));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(target_os = "linux")]
fn search(query: &str) -> ViewRequest {
    ViewRequest::Search {
        query: query.into(),
        next: None,
        max: 50,
    }
}

/// The test service declares two views; the plugin is not running until a
/// window asks. Every answer arrives as the plugin gave it.
#[cfg(target_os = "linux")]
#[test]
fn a_view_request_activates_the_plugin_and_gets_its_answer() {
    const SVC: &str = "dev.example.svc";
    fn bin(name: &str) -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let p = exe.parent().and_then(Path::parent).unwrap().join(name);
        assert!(
            p.is_file(),
            "{} is missing: build the workspace binaries first \
             (`cargo build --workspace --all-features --bins`, as `just test` does)",
            p.display()
        );
        p
    }
    let root = Fx::root("service");
    let manifest = "manifest = 1\nid = \"dev.example.svc\"\nname = \"Service Probe\"\n\
         version = \"1.0.0\"\napi = \"1.0.0-draft.1\"\nkind = \"service\"\n\
         activation = [\"onView:history\"]\ncapabilities = [\"ui.view\"]\n\n\
         [entry]\nlinux = \"bin/svc\"\nwindows = \"bin/svc.exe\"\n\n\
         [[views]]\nid = \"history\"\ntitle = \"Command History\"\n\n\
         [[views]]\nid = \"unanswered\"\ntitle = \"Nothing\"\n";
    Fx::install(&root, manifest, &bin("plugin-rpc-test-service"), "bin/svc");
    for d in ["home", "bin", "run"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    let defaults = HostServices::default();
    let services = HostServices {
        service: crabitty_plugin_host::ServiceOptions {
            tool: Some(bin(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)),
            home: Some(root.join("home")),
            program_dirs: Some(vec![root.join("bin")]),
            runtime_dir: Some(root.join("run")),
            agent: false,
            timing: defaults.service.timing,
        },
        ..defaults
    };
    let f = Fx::start(root, services);
    f.wait("the index read", |f| f.state(SVC).is_some());
    assert_eq!(f.state(SVC), Some(PluginState::Idle), "not started yet");

    f.ask(SVC, "history", 1, search("make"));
    let ViewAnswer::Hits(Ok(Hits { hits, note, .. })) = f.answer(1) else {
        panic!("hits")
    };
    assert_eq!(note.as_deref(), Some("from the test service"));
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "make");
    assert_eq!(hits[0].detail.as_deref(), Some("history 50 None"));
    assert_eq!(f.state(SVC), Some(PluginState::Active));

    f.ask(
        SVC,
        "history",
        2,
        ViewRequest::Timeline {
            source: "pane-1".into(),
            anchor: Some("b-9".into()),
            direction: crabitty_core::views::Direction::Around,
            max: 50,
        },
    );
    let ViewAnswer::Page(Ok(page)) = f.answer(2) else {
        panic!("page")
    };
    assert_eq!(page.title, "pane-1");
    assert_eq!(page.blocks[0].id, "b-9");
    let Body::Output(o) = &page.blocks[0].body else {
        panic!("output")
    };
    assert_eq!(o.bytes, b"\x1b[31mred\x1b[0m\r\n", "stored bytes unchanged");

    f.ask(
        SVC,
        "history",
        3,
        ViewRequest::Details {
            source: "pane-1".into(),
            block: "b-9".into(),
        },
    );
    let ViewAnswer::Details(Ok(d)) = f.answer(3) else {
        panic!("details")
    };
    assert_eq!(d.title, "b-9");
    assert_eq!(d.actions, [("copy".to_owned(), "Copy".to_owned())]);

    f.ask(
        SVC,
        "history",
        4,
        ViewRequest::Action {
            source: "pane-1".into(),
            block: "b-9".into(),
            action: "copy".into(),
        },
    );
    assert_eq!(f.answer(4), ViewAnswer::Done(Err("no action copy".into())));

    // A view the plugin does not answer: a sentence instead.
    f.ask(SVC, "unanswered", 5, search("x"));
    assert_eq!(
        f.answer(5),
        ViewAnswer::Hits(Err("Service Probe does not answer this view.".into()))
    );

    // `Closed` reaches the plugin and is never answered.
    f.ask(SVC, "history", 6, ViewRequest::Closed);
    f.wait("on-view-closed", |f| {
        f.log(SVC)
            .iter()
            .any(|l| l.contains("on-view-closed history"))
    });
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../plugin-testkit/fixtures")
}

/// The probe component has no `views-guest` export: it is started for the
/// view (`onView`) and the window gets a sentence.
#[test]
fn a_plugin_without_the_export_answers_a_sentence() {
    const PROBE: &str = "dev.test.probe";
    let text = std::fs::read_to_string(fixtures().join("probe/plugin.toml")).unwrap();
    let text = text
        .replace(
            "activation = [\"onCommand:echo\"]",
            "activation = [\"onCommand:echo\", \"onView:history\"]",
        )
        .replace("  \"ui.notify\",\n", "  \"ui.notify\",\n  \"ui.view\",\n");
    let manifest = format!("{text}\n[[views]]\nid = \"history\"\ntitle = \"History\"\n");
    let root = Fx::root("component");
    Fx::install(
        &root,
        &manifest,
        &fixtures().join("probe.wasm"),
        "probe.wasm",
    );
    let f = Fx::start(
        root,
        HostServices {
            compiler: Arc::new(Cranelift),
            ..HostServices::default()
        },
    );
    f.wait("the index read", |f| f.state(PROBE).is_some());
    f.ask(
        PROBE,
        "history",
        1,
        ViewRequest::Details {
            source: "s".into(),
            block: "b".into(),
        },
    );
    assert_eq!(
        f.answer(1),
        ViewAnswer::Details(Err("Probe does not answer this view.".into()))
    );
    assert!(
        f.log(PROBE)
            .iter()
            .any(|l| l.contains("ACTIVATE reason=onView:history")),
        "{:#?}",
        f.log(PROBE)
    );
}
