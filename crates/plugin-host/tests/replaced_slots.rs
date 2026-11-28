//! A plugin whose files change is replaced: when its instance was starting
//! or running and its new manifest starts at start-up, the new version
//! starts once the old instance has stopped; nothing the old instance
//! still sends reaches the new slot. The host thread runs for real, with
//! the committed probe component of the test kit and, for the service
//! case, the test service through the real launcher. Every directory is
//! inside a temporary root; nothing touches the user's home.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::events::CommandLog;
use crabitty_core::layout::{PaneId, TabId, WindowId};
use crabitty_core::plugins::{
    Contributions, CoreEvent, Invocation, OutputSink, PaneAccess, PaneAccessError, PaneSnapshot,
    PluginState, RecordSink,
};
use crabitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};
use crabitty_plugin_api::{Manifest, TrustLevel};
use crabitty_plugin_host::bindings::plugin::crabitty::plugin::types::Error;
use crabitty_plugin_host::env::{HostEnv, HostServices, RequestQueue};
use crabitty_plugin_host::hostloop::{HostLoop, HostMsg, LoopConfig, StatusValue};
use crabitty_plugin_host::pluginlog::PluginLog;
use crabitty_plugin_host::runtime::engine_config;
use crabitty_plugin_host::seams::Compiler;
use crabitty_plugin_package::store::Layout;

const PROBE: &str = "dev.test.probe";
/// How long a step may take (the first activation compiles the component).
const WAIT: Duration = Duration::from_secs(300);
/// How long a plugin that must not start is watched.
const QUIET: Duration = Duration::from_millis(700);
/// The pane the recording tests use.
const PANE: u64 = 7;

/// Compiles components in this process (results kept for the run).
struct Cranelift;

impl Compiler for Cranelift {
    fn compile(&self, input: &Path, output: &Path) -> Result<(), String> {
        static MEMO: Mutex<Option<HashMap<Vec<u8>, Vec<u8>>>> = Mutex::new(None);
        let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
        let cached = MEMO
            .lock()
            .unwrap()
            .get_or_insert_default()
            .get(&bytes)
            .cloned();
        let out = match cached {
            Some(o) => o,
            None => {
                let engine = wasmtime::Engine::new(&engine_config()).map_err(|e| e.to_string())?;
                let o = engine
                    .precompile_component(&bytes)
                    .map_err(|e| format!("{e:?}"))?;
                MEMO.lock()
                    .unwrap()
                    .get_or_insert_default()
                    .insert(bytes, o.clone());
                o
            }
        };
        std::fs::write(output, out).map_err(|e| e.to_string())
    }
}

/// One pane, whose recordings are counted.
#[derive(Default)]
struct Panes {
    /// `true` for each recording switched on, `false` for each off.
    records: Mutex<Vec<bool>>,
}

impl PaneAccess for Panes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        vec![PaneSnapshot {
            pane: PaneId(PANE),
            tab: TabId(1),
            window: WindowId(1),
            title: String::new(),
            cwd: None,
            foreground: None,
            profile: None,
            rows: 24,
            cols: 80,
            focused: true,
            integrated: false,
        }]
    }
    fn read_rows(
        &self,
        _: PaneId,
        _: u32,
        _: u32,
        _: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Ok(Vec::new())
    }
    fn subscribe_output(&self, _: PaneId, _: Option<Arc<dyn OutputSink>>) -> bool {
        true
    }
    fn record_output(&self, pane: PaneId, sink: Option<Arc<dyn RecordSink>>) -> bool {
        if pane != PaneId(PANE) {
            return false;
        }
        self.records.lock().unwrap().push(sink.is_some());
        true
    }
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../plugin-testkit/fixtures")
}

/// The probe's manifest at `version`, started at start-up when `startup`.
fn probe_manifest(version: &str, startup: bool) -> String {
    let text = std::fs::read_to_string(fixtures().join("probe/plugin.toml")).unwrap();
    let text = text.replace("version = \"0.1.0\"", &format!("version = \"{version}\""));
    if startup {
        text.replace(
            "activation = [\"onCommand:echo\"]",
            "activation = [\"onStartupFinished\"]\npriority = \"post-first-frame\"",
        )
    } else {
        text
    }
}

/// The test service's manifest at `version`, started at start-up.
#[cfg(target_os = "linux")]
fn service_manifest(version: &str) -> String {
    let mut m = format!(
        "manifest = 1\nid = \"dev.example.svc\"\nname = \"Service Probe\"\n\
         version = \"{version}\"\napi = \"1.0.0-draft.1\"\nkind = \"service\"\n\
         activation = [\"onStartupFinished\"]\npriority = \"post-first-frame\"\n\
         capabilities = []\n\n[entry]\nlinux = \"bin/svc\"\nwindows = \"bin/svc.exe\"\n"
    );
    for name in ["ignore-shutdown", "pid"] {
        m.push_str(&format!(
            "\n[[actions]]\nname = \"{name}\"\ntitle = \"{name}\"\nargument = \"none\"\n"
        ));
    }
    m
}

/// A host thread on its own directories.
struct Fx {
    root: PathBuf,
    layout: Layout,
    tx: Sender<HostMsg>,
    contributions: Arc<Mutex<Arc<Contributions>>>,
    logs: Arc<Mutex<HashMap<String, Arc<PluginLog>>>>,
    panes: Arc<Panes>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Fx {
    fn root(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "plugin-replaced-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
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

    /// Installs a plugin at version directory `dir_version` with
    /// `on_disk` as its `plugin.toml` and `entry` (a file) as its entry,
    /// and writes an index that lists it with the manifest `indexed`.
    /// The index records the stamp of the file on disk only when the two
    /// manifests are the same text (otherwise the start finds it changed).
    fn install(
        layout: &Layout,
        dir_version: &str,
        on_disk: &str,
        indexed: &str,
        entry: &Path,
        entry_name: &str,
    ) -> IndexEntry {
        let disk = Manifest::parse(on_disk.as_bytes()).unwrap();
        let dir = layout.version_dir(&disk.id, &dir_version.parse().unwrap());
        let target = dir.join(entry_name);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(dir.join("plugin.toml"), on_disk).unwrap();
        std::fs::copy(entry, &target).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let bytes = std::fs::read(&target).unwrap();
        let e = IndexEntry {
            manifest: Manifest::parse(indexed.as_bytes()).unwrap(),
            trust: TrustLevel::Bundled,
            enabled: true,
            dir: dir.clone(),
            manifest_stamp: if on_disk == indexed {
                FileStamp::of(&dir.join("plugin.toml")).unwrap()
            } else {
                FileStamp::default()
            },
            entry_sha256: crabitty_plugin_host::aot::sha256(&bytes),
            palette: Vec::new(),
            profiles: Vec::new(),
        };
        write_index(layout, vec![e.clone()]);
        e
    }

    /// Starts the host thread on `root`, as the bridge does.
    fn start(root: PathBuf, services: HostServices) -> Self {
        crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "test");
        let layout = Self::layout(&root);
        let (tx, rx) = channel();
        let panes = Arc::new(Panes::default());
        let env = HostEnv::new(
            Arc::new(RequestQueue::default()),
            panes.clone(),
            services,
            tx.clone(),
            layout.clone(),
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
            layout,
            tx,
            contributions,
            logs,
            panes,
            thread: Some(thread),
        }
    }

    fn component_services() -> HostServices {
        HostServices {
            compiler: Arc::new(Cranelift),
            ..HostServices::default()
        }
    }

    /// The probe, indexed as `indexed`, `on_disk` in its directory.
    fn probe(tag: &str, on_disk: &str, indexed: &str) -> Self {
        let root = Self::root(tag);
        Self::install(
            &Self::layout(&root),
            "0.1.0",
            on_disk,
            indexed,
            &fixtures().join("probe.wasm"),
            "probe.wasm",
        );
        Self::start(root, Self::component_services())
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

    fn version(&self, id: &str) -> Option<String> {
        self.contributions
            .lock()
            .unwrap()
            .plugins
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.version.clone())
    }

    fn status_texts(&self, id: &str) -> Vec<String> {
        self.contributions
            .lock()
            .unwrap()
            .status
            .iter()
            .filter(|s| s.plugin == id)
            .map(|s| s.text.clone())
            .collect()
    }

    fn log(&self, id: &str) -> Vec<String> {
        self.logs
            .lock()
            .unwrap()
            .get(id)
            .map(|l| l.lines())
            .unwrap_or_default()
    }

    fn count(&self, id: &str, what: &str) -> usize {
        self.log(id).iter().filter(|l| l.contains(what)).count()
    }

    fn wait(&self, what: &str, f: impl Fn(&Self) -> bool) {
        let end = Instant::now() + WAIT;
        while !f(self) {
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; states: {:?}; log: {:#?}",
                self.contributions
                    .lock()
                    .unwrap()
                    .plugins
                    .iter()
                    .map(|p| (p.id.clone(), p.state.clone()))
                    .collect::<Vec<_>>(),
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

    /// Waits until the host thread has handled everything sent so far and
    /// published the result.
    fn sync(&self) {
        let (tx, rx) = channel();
        self.tx.send(HostMsg::Sync(tx)).unwrap();
        rx.recv_timeout(WAIT).expect("the host thread answers");
    }

    fn run_action(&self, id: &str, name: &str, arg: Option<&str>) {
        let text = match arg {
            Some(a) => format!("{id}.{name}:{a}"),
            None => format!("{id}.{name}"),
        };
        self.tx
            .send(HostMsg::RunAction {
                action: ActionRef::parse(&text).unwrap(),
                context: Invocation::default(),
            })
            .unwrap();
    }

    /// Writes the index with `id`'s entry at `version` (as an install of
    /// another version by another process would) and has the host look.
    fn replace(&self, id: &str, version: &str) {
        let mut index = ManifestIndex::read(&self.layout.index_file()).unwrap();
        let e = index
            .entries
            .iter_mut()
            .find(|e| e.manifest.id.as_str() == id)
            .unwrap();
        e.manifest.version = version.parse().unwrap();
        // A different length, so the index's stamp changes whatever the
        // clock's resolution.
        let before = std::fs::metadata(self.layout.index_file()).unwrap().len();
        write_index(&self.layout, index.entries);
        assert_ne!(
            before,
            std::fs::metadata(self.layout.index_file()).unwrap().len(),
            "pick a version of another length"
        );
        // A configuration reload makes the host check the index now.
        self.tx
            .send(HostMsg::Core(CoreEvent::ConfigReloaded))
            .unwrap();
    }

    /// Sends a status as instance `generation` of the probe would.
    fn forged_status(&self, generation: u64, text: &str) {
        self.tx
            .send(HostMsg::Status {
                plugin: PROBE.into(),
                generation,
                item: "count".into(),
                window: None,
                status: Some(StatusValue {
                    text: text.into(),
                    tooltip: None,
                    action: None,
                    tone: crabitty_core::plugins::Tone::Normal,
                }),
            })
            .unwrap();
        self.sync();
    }

    /// Asks for a recording as instance `generation` of the probe would.
    fn forged_recording(&self, generation: u64, on: bool) -> Result<(), Error> {
        let (tx, rx) = channel();
        self.tx
            .send(HostMsg::SetRecording {
                plugin: PROBE.into(),
                generation,
                pane: PANE,
                on,
                reply: tx,
            })
            .unwrap();
        rx.recv_timeout(WAIT).expect("the host answers")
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

fn write_index(layout: &Layout, entries: Vec<IndexEntry>) {
    crabitty_plugin_host::indexio::write(
        layout,
        &ManifestIndex {
            api_version: crabitty_plugin_api::API_VERSION.into(),
            entries,
        },
    )
    .unwrap();
}

fn active(f: &Fx) -> bool {
    f.state(PROBE) == Some(PluginState::Active)
}

#[test]
fn a_startup_plugin_replaced_while_starting_runs_again() {
    // The index still lists the build before; the directory holds the new
    // one (the first start after an update).
    let f = Fx::probe(
        "at-start",
        &probe_manifest("0.2.0", true),
        &probe_manifest("0.1.0", true),
    );
    f.wait("the new version running", |f| {
        active(f) && f.version(PROBE).as_deref() == Some("0.2.0")
    });
    assert_eq!(f.count(PROBE, "ACTIVATE reason=onStartupFinished"), 1);
    // The index on disk now lists the new version.
    let index = ManifestIndex::read(&f.layout.index_file()).unwrap();
    assert_eq!(index.entries[0].manifest.version.to_string(), "0.2.0");
}

#[test]
fn a_startup_plugin_replaced_later_runs_again() {
    let m = probe_manifest("0.1.0", true);
    let f = Fx::probe("later", &m, &m);
    f.wait("the first version running", active);
    f.replace(PROBE, "0.10.0");
    f.wait("the new version running", |f| {
        active(f)
            && f.version(PROBE).as_deref() == Some("0.10.0")
            && f.count(PROBE, "ACTIVATE reason=onStartupFinished") == 2
    });
    let log = f.log(PROBE);
    let first = log.iter().position(|l| l.contains("ACTIVATE")).unwrap();
    let stop = log.iter().position(|l| l.contains("DEACTIVATE")).unwrap();
    let second = log
        .iter()
        .rposition(|l| l.contains("ACTIVATE reason"))
        .unwrap();
    assert!(
        first < stop && stop < second,
        "the new instance starts after the old one stopped: {log:#?}"
    );
    std::thread::sleep(QUIET);
    assert!(active(&f));
    assert_eq!(f.count(PROBE, "ACTIVATE reason"), 2, "{:#?}", f.log(PROBE));
}

#[test]
fn a_replaced_lazy_plugin_waits_for_its_event() {
    let m = probe_manifest("0.1.0", false);
    let f = Fx::probe("lazy", &m, &m);
    f.wait("the index read", |f| {
        f.state(PROBE) == Some(PluginState::Idle)
    });
    f.run_action(PROBE, "echo", Some("one"));
    f.wait("the first instance running", active);
    f.replace(PROBE, "0.10.0");
    f.wait("the old instance stopped", |f| {
        f.state(PROBE) == Some(PluginState::Idle)
            && f.version(PROBE).as_deref() == Some("0.10.0")
            && f.count(PROBE, "DEACTIVATE") == 1
    });
    std::thread::sleep(QUIET);
    assert_eq!(f.state(PROBE), Some(PluginState::Idle));
    assert_eq!(f.count(PROBE, "ACTIVATE reason"), 1);
    // Its event starts the new version.
    f.run_action(PROBE, "echo", Some("two"));
    f.wait("the new instance ran the action", |f| {
        f.count(PROBE, "RESULT echo arg=Some(\"two\")") == 1
    });
    assert_eq!(f.count(PROBE, "ACTIVATE reason=onCommand:echo"), 2);
}

#[test]
fn a_replaced_instance_cannot_set_status_in_the_new_slot() {
    let m = probe_manifest("0.1.0", true);
    let f = Fx::probe("status", &m, &m);
    f.wait("the first instance running", active);
    // The instance sets its status; a message with its generation (the
    // first instance's, 1) is acted on while it is current.
    f.run_action(PROBE, "status", Some("old-instance"));
    f.wait("its status shown", |f| {
        f.status_texts(PROBE) == ["old-instance"]
    });
    f.forged_status(1, "still the first instance");
    assert_eq!(f.status_texts(PROBE), ["still the first instance"]);

    f.replace(PROBE, "0.10.0");
    f.wait("the new version running", |f| {
        active(f) && f.count(PROBE, "ACTIVATE reason") == 2
    });
    // The old instance's status went with it, and a late message of it
    // does not reach the new slot.
    assert!(
        f.status_texts(PROBE).is_empty(),
        "{:?}",
        f.status_texts(PROBE)
    );
    f.forged_status(1, "late from the old instance");
    assert!(
        f.status_texts(PROBE).is_empty(),
        "{:?}",
        f.status_texts(PROBE)
    );
    // The new instance's own status is shown.
    f.run_action(PROBE, "status", Some("new-instance"));
    f.wait("the new status shown", |f| {
        f.status_texts(PROBE) == ["new-instance"]
    });
}

#[test]
fn a_replaced_instance_cannot_start_a_recording() {
    let m = probe_manifest("0.1.0", true);
    let f = Fx::probe("record", &m, &m);
    f.wait("the first instance running", active);
    // While it is current, its recording is registered.
    assert!(matches!(f.forged_recording(1, true), Ok(())));
    assert_eq!(*f.panes.records.lock().unwrap(), [true]);

    f.replace(PROBE, "0.10.0");
    f.wait("the new version running", |f| {
        active(f) && f.count(PROBE, "ACTIVATE reason") == 2
    });
    // Its recording ended when it stopped.
    assert_eq!(*f.panes.records.lock().unwrap(), [true, false]);
    // A late request of the old instance is refused as gone and starts
    // nothing.
    let r = f.forged_recording(1, true);
    assert!(matches!(r, Err(Error::Gone)), "{r:?}");
    f.sync();
    assert_eq!(*f.panes.records.lock().unwrap(), [true, false]);
}

#[test]
fn a_disabled_plugin_that_is_replaced_stays_off() {
    let m = probe_manifest("0.1.0", true);
    let f = Fx::probe("disabled", &m, &m);
    f.wait("the first instance running", active);
    f.tx.send(HostMsg::SetEnabled {
        plugin: PROBE.into(),
        enabled: false,
    })
    .unwrap();
    f.wait("switched off and stopped", |f| {
        f.state(PROBE) == Some(PluginState::Disabled) && f.count(PROBE, "DEACTIVATE") == 1
    });
    f.sync();
    f.replace(PROBE, "0.10.0");
    f.wait("the new version listed", |f| {
        f.version(PROBE).as_deref() == Some("0.10.0")
    });
    std::thread::sleep(QUIET);
    assert_eq!(f.state(PROBE), Some(PluginState::Disabled));
    assert_eq!(f.count(PROBE, "ACTIVATE reason"), 1);
}

/// A service that ignores `Shutdown` is killed after its grace period,
/// and a second change that arrives meanwhile decides which version
/// starts: one new instance, of the newest version.
#[cfg(target_os = "linux")]
#[test]
fn a_replaced_service_that_ignores_shutdown_is_killed_and_the_newest_version_starts() {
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
    let m = service_manifest("1.0.0");
    Fx::install(
        &Fx::layout(&root),
        "1.0.0",
        &m,
        &m,
        &bin("plugin-rpc-test-service"),
        "bin/svc",
    );
    let grace = Duration::from_secs(3);
    let defaults = HostServices::default();
    let services = HostServices {
        service: crabitty_plugin_host::ServiceOptions {
            tool: Some(bin(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)),
            home: Some(root.join("home")),
            program_dirs: Some(vec![root.join("bin")]),
            runtime_dir: Some(root.join("run")),
            agent: false,
            timing: crabitty_plugin_host::service::Timing {
                shutdown_grace: grace,
                ..defaults.service.timing
            },
        },
        ..defaults
    };
    for d in ["home", "bin", "run"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    let f = Fx::start(root, services);
    let running = |f: &Fx| f.state(SVC) == Some(PluginState::Active);
    f.wait("the first instance running", running);
    assert_eq!(f.count(SVC, "service started"), 1);
    f.run_action(SVC, "ignore-shutdown", None);
    f.wait("the service told to ignore Shutdown", |f| {
        f.count(SVC, "ignore-shutdown") >= 1
    });

    let changed = Instant::now();
    f.replace(SVC, "1.10.0");
    f.wait("the first change seen", |f| {
        f.count(SVC, "files changed") == 1
    });
    // A second change while the old instance still stops.
    f.replace(SVC, "1.222.0");
    f.wait("the second change seen", |f| {
        f.count(SVC, "files changed") == 2
    });
    assert_eq!(f.count(SVC, "service started"), 1, "{:#?}", f.log(SVC));

    f.wait("the newest version running", |f| {
        running(f) && f.version(SVC).as_deref() == Some("1.222.0")
    });
    assert!(
        changed.elapsed() >= grace,
        "the old instance was given its grace period"
    );
    assert!(
        f.log(SVC).iter().any(|l| l.contains("killing")),
        "{:#?}",
        f.log(SVC)
    );
    std::thread::sleep(QUIET);
    assert_eq!(f.count(SVC, "service started"), 2, "{:#?}", f.log(SVC));
    assert!(running(&f));
}
