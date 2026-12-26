//! A harness that runs a plugin component against the real plugin host
//! (`docs/specs/plugins.md` 11.1, 14.3).
//!
//! ```no_run
//! use crabitty_plugin_testkit::Testkit;
//! let mut kit = Testkit::load("target/wasm32-wasip2/release/hello_plugin.wasm")
//!     .manifest_file("plugin.toml")
//!     .grant("ui.notify")
//!     .start()
//!     .unwrap();
//! kit.run_action("greet", Some("you"));
//! assert!(kit.requests().iter().any(|r| matches!(
//!     r,
//!     crabitty_core::plugins::PluginRequest::Notify { .. }
//! )));
//! ```
//!
//! What is real: the host thread, activation, the AOT cache and its
//! integrity check, the linker with every interface and the WASI shim,
//! capability checks, rate limits, deadlines, memory limits, storage,
//! event queues. What is fake ([`FakeCore`]): panes (scripted), the UI
//! (requests are recorded; answers are sent with [`Testkit::ui_event`]),
//! the keychain, the clipboard, the network transport (a script) and the
//! capability log (recorded). Components are compiled in this process
//! with Cranelift ([`InProcessCompiler`]); the GUI uses the plugin tool.
//!
//! Each [`Testkit`] gets its own directories under the system temporary
//! directory, removed when it is dropped.
//!
//! **Service plugins** ([`Testkit::load_service`]): a native executable
//! started by the real supervisor through the real launcher
//! (`<plugin tool> sandbox-exec`, Landlock and seccomp on Linux), its
//! host calls served by the same host code, its `fs` and `process` calls
//! by the broker. The broker's `~` and program directories default to
//! directories inside the harness root (`home/`, `bin/`), never the
//! user's; the plugin tool is looked up next to the test executable's
//! target directory (build the workspace binaries first).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::events::CommandLog;
use crabitty_core::layout::{PaneId, TabId, WindowId};
use crabitty_core::plugins::windows::WindowSnapshot;
use crabitty_core::plugins::{
    BridgeStart, Contributions, CoreEvent, Invocation, OutputSink, PaneAccess, PaneAccessError,
    PaneSnapshot, PluginBridge, PluginRequest, PluginState, UiEvent,
};
use crabitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};
use crabitty_plugin_api::{Capability, Manifest, TrustLevel};
use crabitty_plugin_host::net::{NetError, NetRequest, NetResponse, NetTransport, Resolver};
use crabitty_plugin_host::seams::{
    CapabilityLog, ClipboardSource, Compiler, SecretStore, SettingsSource,
};
use crabitty_plugin_host::{HostOptions, HostServices, PluginHost};
use crabitty_plugin_package::grants::{Grant, GrantHow, Grants};
use crabitty_plugin_package::store::Layout;

pub mod author;

/// The directory of the committed fixture components.
pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}

/// Compiles components with Cranelift in this process, with the host's
/// engine configuration.
#[derive(Debug, Default)]
pub struct InProcessCompiler;

impl InProcessCompiler {
    /// Compiles bytes (binary component or component text). Results are
    /// remembered for the life of the process (keyed by the input's
    /// SHA-256), so a test suite compiles each fixture once.
    pub fn compile_bytes(bytes: &[u8]) -> Result<Vec<u8>, String> {
        static MEMO: Mutex<Option<HashMap<[u8; 32], Vec<u8>>>> = Mutex::new(None);
        let key = crabitty_plugin_host::aot::sha256(bytes);
        if let Some(v) = MEMO.lock().unwrap().get_or_insert_default().get(&key) {
            return Ok(v.clone());
        }
        let engine = wasmtime::Engine::new(&crabitty_plugin_host::runtime::engine_config())
            .map_err(|e| e.to_string())?;
        let out = engine
            .precompile_component(bytes)
            .map_err(|e| format!("{e:?}"))?;
        MEMO.lock()
            .unwrap()
            .get_or_insert_default()
            .insert(key, out.clone());
        Ok(out)
    }
}

impl Compiler for InProcessCompiler {
    fn compile(&self, input: &Path, output: &Path) -> Result<(), String> {
        let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
        let out = Self::compile_bytes(&bytes)?;
        let tmp = output.with_extension("tmp");
        std::fs::write(&tmp, out).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, output).map_err(|e| e.to_string())
    }
}

/// Counts compilations (to see the AOT cache work).
#[derive(Debug, Default)]
pub struct CountingCompiler {
    /// Compilations so far.
    pub count: AtomicU64,
    /// Extra time each compilation takes, in milliseconds (a slow
    /// machine; the "Starting" status test).
    pub delay_ms: AtomicU64,
}

impl Compiler for CountingCompiler {
    fn compile(&self, input: &Path, output: &Path) -> Result<(), String> {
        self.count.fetch_add(1, Ordering::SeqCst);
        let d = self.delay_ms.load(Ordering::SeqCst);
        if d > 0 {
            std::thread::sleep(Duration::from_millis(d));
        }
        InProcessCompiler.compile(input, output)
    }
}

/// Scriptable panes.
#[derive(Default)]
pub struct FakePanes {
    /// The panes.
    pub panes: Mutex<Vec<PaneSnapshot>>,
    /// Rows per pane, bottom last.
    pub rows: Mutex<HashMap<u64, Vec<String>>>,
    /// Output sinks the host subscribed.
    pub sinks: Mutex<HashMap<u64, Arc<dyn OutputSink>>>,
    /// The windows a plugin with `windows.read` sees (plugin API 1.2).
    pub windows: Mutex<Vec<WindowSnapshot>>,
    /// Where panes run (`sessions3.pane-place`, plugin API 1.4), by pane
    /// id; a listed pane not in it runs here.
    pub places: Mutex<HashMap<u64, crabitty_core::plugins::PanePlace>>,
    /// The folder each pane reported (`git.pane-state`, plugin API 1.8), by
    /// pane id; a listed pane not in it has none that is known.
    pub folders: Mutex<HashMap<u64, crabitty_core::plugins::PaneFolder>>,
}

impl std::fmt::Debug for FakePanes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakePanes").finish_non_exhaustive()
    }
}

impl FakePanes {
    /// A pane snapshot with defaults.
    pub fn pane(id: u64, title: &str) -> PaneSnapshot {
        PaneSnapshot {
            pane: PaneId(id),
            tab: TabId(1),
            window: WindowId(1),
            title: title.into(),
            cwd: Some("/home/user".into()),
            foreground: Some("bash".into()),
            profile: None,
            rows: 24,
            cols: 80,
            focused: id == 1,
            integrated: true,
        }
    }

    /// Delivers completed output lines as the pane's IO thread would.
    /// `false` when no plugin subscribed to the pane.
    pub fn output(&self, pane: u64, lines: &[&str]) -> bool {
        let sink = self.sinks.lock().unwrap().get(&pane).cloned();
        match sink {
            Some(s) => {
                let l: Vec<String> = lines.iter().map(|x| (*x).to_owned()).collect();
                s.lines(PaneId(pane), &l);
                true
            }
            None => false,
        }
    }
}

impl PaneAccess for FakePanes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        self.panes.lock().unwrap().clone()
    }
    fn windows(&self) -> Vec<WindowSnapshot> {
        self.windows.lock().unwrap().clone()
    }
    fn pane_place(&self, pane: PaneId) -> Option<crabitty_core::plugins::PanePlace> {
        if let Some(p) = self.places.lock().unwrap().get(&pane.0) {
            return Some(*p);
        }
        self.panes
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.pane == pane)
            .then_some(crabitty_core::plugins::PanePlace::Here)
    }
    fn pane_folder(&self, pane: PaneId) -> Option<crabitty_core::plugins::PaneFolder> {
        self.pane_place(pane)?;
        let folders = self.folders.lock().unwrap();
        let known = folders.get(&pane.0).cloned();
        Some(known.unwrap_or(crabitty_core::plugins::PaneFolder::Unknown))
    }
    fn read_rows(
        &self,
        pane: PaneId,
        start: u32,
        count: u32,
        max_bytes: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        let rows = self.rows.lock().unwrap();
        let r = rows.get(&pane.0).ok_or(PaneAccessError::Gone)?;
        let end = r.len().saturating_sub(start as usize);
        let begin = end.saturating_sub(count as usize);
        let out: Vec<String> = r[begin..end].to_vec();
        if out.iter().map(String::len).sum::<usize>() > max_bytes {
            return Err(PaneAccessError::TooLarge);
        }
        Ok(out)
    }
    fn subscribe_output(&self, pane: PaneId, sink: Option<Arc<dyn OutputSink>>) -> bool {
        let mut s = self.sinks.lock().unwrap();
        match sink {
            Some(k) => {
                s.insert(pane.0, k);
            }
            None => {
                s.remove(&pane.0);
            }
        }
        true
    }
}

/// Records capability uses.
#[derive(Debug, Default)]
pub struct RecordingLog(pub Mutex<Vec<(String, String, String)>>);

impl CapabilityLog for RecordingLog {
    fn record(&self, plugin: &str, capability: &str, target: &str) {
        self.0
            .lock()
            .unwrap()
            .push((plugin.into(), capability.into(), target.into()));
    }
}

/// An in-memory keychain.
#[derive(Debug, Default)]
pub struct FakeSecrets(pub Mutex<HashMap<(String, String), String>>);

impl SecretStore for FakeSecrets {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(&(service.into(), name.into()))
            .cloned())
    }
    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .insert((service.into(), name.into()), value.into());
        Ok(())
    }
    fn delete(&self, service: &str, name: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .remove(&(service.into(), name.into()));
        Ok(())
    }
}

/// A clipboard holding fixed text.
#[derive(Debug)]
pub struct FakeClipboard(pub String);

impl ClipboardSource for FakeClipboard {
    fn read_text(&self) -> Result<String, String> {
        Ok(self.0.clone())
    }
}

/// Fixed plugin settings.
#[derive(Debug, Default)]
pub struct FakeSettings(pub Vec<(String, String)>);

impl SettingsSource for FakeSettings {
    fn values(&self, _: &str) -> Vec<(String, String)> {
        self.0.clone()
    }
}

/// A scripted network: responses by URL, every request recorded.
#[derive(Debug, Default)]
pub struct FakeNet {
    /// URL (as the broker writes it, `scheme://host:port/path`) to
    /// response.
    pub responses: Mutex<HashMap<String, NetResponse>>,
    /// Requests received.
    pub requests: Mutex<Vec<NetRequest>>,
}

impl NetTransport for FakeNet {
    fn send(&self, request: &NetRequest, _max: usize) -> Result<NetResponse, NetError> {
        self.requests.lock().unwrap().push(request.clone());
        self.responses
            .lock()
            .unwrap()
            .get(&request.url.to_url_string())
            .cloned()
            .ok_or_else(|| NetError::Failed("no scripted response".into()))
    }
}

/// Resolves every name to a fixed public address (or the map's).
#[derive(Debug, Default)]
pub struct FakeResolver(pub HashMap<String, String>);

impl Resolver for FakeResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        let ip = self
            .0
            .get(host)
            .cloned()
            .unwrap_or_else(|| "93.184.216.34".into());
        Ok(vec![SocketAddr::new(
            ip.parse().map_err(|e| format!("{e}"))?,
            port,
        )])
    }
}

/// The fakes of one [`Testkit`].
#[derive(Debug)]
pub struct FakeCore {
    /// Panes.
    pub panes: Arc<FakePanes>,
    /// Capability uses.
    pub capability_log: Arc<RecordingLog>,
    /// Keychain.
    pub secrets: Arc<FakeSecrets>,
    /// Network.
    pub net: Arc<FakeNet>,
    /// The command log (audit seam): push records to produce command
    /// events.
    pub commands: Arc<CommandLog>,
    /// Compilations.
    pub compiler: Arc<CountingCompiler>,
}

struct CountingWaker(AtomicU64);
impl crabitty_core::Waker for CountingWaker {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// Builds a [`Testkit`].
#[derive(Debug)]
pub struct Builder {
    wasm: PathBuf,
    manifest: Option<String>,
    trust: TrustLevel,
    grants: Vec<String>,
    config: crabitty_config::model::Plugins,
    panes: Vec<PaneSnapshot>,
    rows: HashMap<u64, Vec<String>>,
    clipboard: String,
    settings: Vec<(String, String)>,
    resolver: HashMap<String, String>,
    responses: HashMap<String, NetResponse>,
    root: Option<PathBuf>,
    extra_files: Vec<(String, Vec<u8>)>,
    service: crabitty_plugin_host::ServiceOptions,
    secrets: Option<Secrets>,
}

/// A secret store handed to [`Builder::secrets`].
#[derive(Clone)]
struct Secrets(Arc<dyn SecretStore>);

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets")
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

impl Builder {
    /// The manifest text.
    pub fn manifest(mut self, text: impl Into<String>) -> Self {
        self.manifest = Some(text.into());
        self
    }

    /// The manifest from a file.
    pub fn manifest_file(self, path: impl AsRef<Path>) -> Self {
        let text = std::fs::read_to_string(path.as_ref())
            .unwrap_or_else(|e| panic!("{}: {e}", path.as_ref().display()));
        self.manifest(text)
    }

    /// Trust level (default `unsigned`).
    pub fn trust(mut self, t: TrustLevel) -> Self {
        self.trust = t;
        self
    }

    /// Records the user's consent to a declared capability (as the
    /// installer would in `grants.toml`).
    pub fn grant(mut self, cap: &str) -> Self {
        self.grants.push(cap.into());
        self
    }

    /// Consents to every declared capability.
    pub fn grant_all(mut self) -> Self {
        self.grants.push("*".into());
        self
    }

    /// Changes `[plugins]`.
    pub fn config(mut self, f: impl FnOnce(&mut crabitty_config::model::Plugins)) -> Self {
        f(&mut self.config);
        self
    }

    /// Adds a pane with rows of text.
    pub fn pane(mut self, p: PaneSnapshot, rows: &[&str]) -> Self {
        self.rows
            .insert(p.pane.0, rows.iter().map(|r| (*r).to_owned()).collect());
        self.panes.push(p);
        self
    }

    /// The clipboard's text.
    pub fn clipboard(mut self, text: &str) -> Self {
        self.clipboard = text.into();
        self
    }

    /// A user setting value (TOML text).
    pub fn setting(mut self, key: &str, toml: &str) -> Self {
        self.settings.push((key.into(), toml.into()));
        self
    }

    /// Resolves `host` to `ip` (default: a public address).
    pub fn resolve(mut self, host: &str, ip: &str) -> Self {
        self.resolver.insert(host.into(), ip.into());
        self
    }

    /// A scripted response for a URL (`https://host:443/path`).
    pub fn respond(
        mut self,
        url: &str,
        status: u16,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Self {
        self.responses.insert(
            url.into(),
            NetResponse {
                status,
                headers: headers
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
                body: body.to_vec(),
            },
        );
        self
    }

    /// Uses `root` for the directories (a second [`Testkit`] on the same
    /// root sees the first one's AOT cache and storage).
    pub fn root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = Some(root.into());
        self
    }

    /// Service plugins: the plugin tool (launcher and askpass helper).
    pub fn tool(mut self, path: impl Into<PathBuf>) -> Self {
        self.service.tool = Some(path.into());
        self
    }

    /// Service plugins: the directory `~` means for the broker (default
    /// `<root>/home`).
    pub fn home(mut self, path: impl Into<PathBuf>) -> Self {
        self.service.home = Some(path.into());
        self
    }

    /// Service plugins: where brokered programs are looked up (default
    /// `<root>/bin`).
    pub fn program_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.service
            .program_dirs
            .get_or_insert_with(Vec::new)
            .push(path.into());
        self
    }

    /// A real secret store instead of the in-memory fake (a keychain on
    /// a private bus in the keychain tests).
    pub fn secrets(mut self, s: Arc<dyn SecretStore>) -> Self {
        self.secrets = Some(Secrets(s));
        self
    }

    /// Service plugins: supervision timing.
    pub fn timing(mut self, t: crabitty_plugin_host::service::Timing) -> Self {
        self.service.timing = t;
        self
    }

    /// An extra file in the plugin's package directory.
    pub fn file(mut self, name: &str, contents: &[u8]) -> Self {
        self.extra_files.push((name.into(), contents.to_vec()));
        self
    }

    /// Installs the plugin into fresh directories, starts the host and
    /// waits until its contributions are published.
    pub fn start(self) -> Result<Testkit, String> {
        if !crabitty_core::trace::first_frame_presented() {
            crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "testkit");
        }
        let own_root = self.root.is_none();
        let root = self.root.clone().unwrap_or_else(|| {
            canonical_temp_dir().join(format!(
                "plugin-testkit-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ))
        });
        if own_root {
            let _ = std::fs::remove_dir_all(&root);
        }
        let layout = Layout {
            data: root.join("data"),
            state: root.join("state"),
            cache: root.join("cache"),
            config: root.join("config"),
            bundled: None,
        };
        let text = match &self.manifest {
            Some(t) => t.clone(),
            None => {
                let p = self.wasm.with_file_name("plugin.toml");
                std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?
            }
        };
        let manifest = Manifest::parse(text.as_bytes()).map_err(|e| e.to_string())?;
        let dir = layout.version_dir(&manifest.id, &manifest.version);
        std::fs::create_dir_all(&dir).map_err(at(&dir))?;
        let manifest_path = dir.join("plugin.toml");
        std::fs::write(&manifest_path, &text).map_err(at(&manifest_path))?;
        let entry_name = match manifest.kind {
            crabitty_plugin_api::PluginKind::Component => manifest
                .entry
                .component
                .clone()
                .ok_or("the manifest has no component entry")?,
            crabitty_plugin_api::PluginKind::Service => if cfg!(windows) {
                manifest.entry.windows.clone()
            } else if cfg!(target_os = "macos") {
                manifest.entry.macos.clone()
            } else {
                manifest.entry.linux.clone()
            }
            .ok_or("the manifest has no executable for this platform")?,
        };
        let wasm =
            std::fs::read(&self.wasm).map_err(|e| format!("{}: {e}", self.wasm.display()))?;
        let entry_path = dir.join(&entry_name);
        if let Some(parent) = entry_path.parent() {
            std::fs::create_dir_all(parent).map_err(at(parent))?;
        }
        std::fs::write(&entry_path, &wasm).map_err(at(&entry_path))?;
        #[cfg(unix)]
        if manifest.kind == crabitty_plugin_api::PluginKind::Service {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&entry_path, std::fs::Permissions::from_mode(0o755))
                .map_err(at(&entry_path))?;
        }
        for (n, c) in &self.extra_files {
            let p = dir.join(n);
            std::fs::write(&p, c).map_err(at(&p))?;
        }
        let entry = IndexEntry {
            manifest: manifest.clone(),
            trust: self.trust,
            enabled: true,
            dir: dir.clone(),
            manifest_stamp: FileStamp::of(&dir.join("plugin.toml")).unwrap_or_default(),
            entry_sha256: crabitty_plugin_host::aot::sha256(&wasm),
            palette: Vec::new(),
            profiles: Vec::new(),
        };
        let index = ManifestIndex {
            api_version: crabitty_plugin_api::API_VERSION.into(),
            entries: vec![entry],
        };
        crabitty_plugin_host::indexio::write(&layout, &index).map_err(|e| e.to_string())?;
        let mut grants = Grants::default();
        for g in &self.grants {
            let caps: Vec<Capability> = if g == "*" {
                manifest.capabilities.clone()
            } else {
                vec![Capability::parse(g).map_err(|e| e.to_string())?]
            };
            for capability in caps {
                // Written directly: the harness decides what consent a
                // test starts with; the host still applies the trust table.
                grants
                    .plugin
                    .entry(manifest.id.clone())
                    .or_default()
                    .push(Grant {
                        capability,
                        how: GrantHow::Install,
                        at: 0,
                    });
            }
        }
        let gdir = layout.state.join("plugins");
        std::fs::create_dir_all(&gdir).map_err(at(&gdir))?;
        let grants_path = gdir.join("grants.toml");
        std::fs::write(
            &grants_path,
            toml::to_string(&grants).map_err(|e| e.to_string())?,
        )
        .map_err(at(&grants_path))?;

        let panes = Arc::new(FakePanes::default());
        *panes.panes.lock().unwrap() = self.panes.clone();
        *panes.rows.lock().unwrap() = self.rows.clone();
        let fake = FakeCore {
            panes: panes.clone(),
            capability_log: Arc::new(RecordingLog::default()),
            secrets: Arc::new(FakeSecrets::default()),
            net: Arc::new(FakeNet {
                responses: Mutex::new(self.responses.clone()),
                requests: Mutex::new(Vec::new()),
            }),
            commands: Arc::new(CommandLog::new()),
            compiler: Arc::new(CountingCompiler::default()),
        };
        let services = HostServices {
            capability_log: fake.capability_log.clone(),
            secrets: match &self.secrets {
                Some(s) => s.0.clone(),
                None => fake.secrets.clone(),
            },
            clipboard: Arc::new(FakeClipboard(self.clipboard.clone())),
            settings: Arc::new(FakeSettings(self.settings.clone())),
            net: fake.net.clone(),
            resolver: Arc::new(FakeResolver(self.resolver.clone())),
            compiler: fake.compiler.clone(),
            service: {
                let mut s = self.service.clone();
                if s.tool.is_none() {
                    s.tool = default_tool();
                }
                s.home.get_or_insert_with(|| root.join("home"));
                s.program_dirs.get_or_insert_with(|| vec![root.join("bin")]);
                s.runtime_dir.get_or_insert_with(|| root.join("run"));
                s.agent = false;
                for d in [root.join("home"), root.join("bin")] {
                    let _ = std::fs::create_dir_all(d);
                }
                s
            },
        };
        let mut options = HostOptions::new(layout.clone(), self.config.clone());
        options.services = services;
        let mut host = PluginHost::new(options);
        host.start(BridgeStart {
            waker: Arc::new(CountingWaker(AtomicU64::new(0))),
            panes: panes.clone(),
            commands: fake.commands.clone(),
        })
        .map_err(|e| e.to_string())?;
        // A fake UI is always idle: the `idle` band starts with the index.
        host.ui_idle();
        let id = manifest.id.to_string();
        let mut kit = Testkit {
            host,
            fake,
            id,
            manifest,
            layout,
            root,
            own_root,
            requests: Vec::new(),
        };
        let end = Instant::now() + Duration::from_secs(10);
        while kit.host.state(&kit.id).is_none() {
            if Instant::now() > end {
                return Err("the host did not publish the plugin".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        kit.wait_idle();
        Ok(kit)
    }
}

/// An error of a file operation on `path`, with the path: a bare "No such
/// file or directory" does not say which file.
fn at(path: &Path) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("{}: {e}", path.display())
}

/// A plugin running in the real host with fakes around it.
pub struct Testkit {
    host: PluginHost,
    /// The fakes.
    pub fake: FakeCore,
    id: String,
    manifest: Manifest,
    layout: Layout,
    root: PathBuf,
    own_root: bool,
    requests: Vec<PluginRequest>,
}

impl std::fmt::Debug for Testkit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Testkit")
            .field("plugin", &self.id)
            .finish_non_exhaustive()
    }
}

/// The plugin tool built with the workspace binaries (`target/<profile>/`),
/// if it is there.
pub fn default_tool() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let name = format!(
        "{}{}",
        crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    );
    exe.ancestors()
        .skip(1)
        .take(3)
        .map(|d| d.join(&name))
        .find(|p| p.is_file())
}

/// How long the helpers wait.
pub const WAIT: Duration = Duration::from_secs(20);

/// The longest a plugin's activation (its component's compilation) may
/// take before the helpers give up.
pub const ACTIVATION_WAIT: Duration = Duration::from_secs(300);

impl Testkit {
    /// Starts building a harness for the component at `wasm` (binary or
    /// component text). The manifest defaults to `plugin.toml` next to it.
    pub fn load(wasm: impl Into<PathBuf>) -> Builder {
        Builder {
            wasm: wasm.into(),
            manifest: None,
            trust: TrustLevel::Unsigned,
            grants: Vec::new(),
            config: crabitty_config::model::Plugins::default(),
            panes: Vec::new(),
            rows: HashMap::new(),
            clipboard: "clipboard text".into(),
            settings: Vec::new(),
            resolver: HashMap::new(),
            responses: HashMap::new(),
            root: None,
            extra_files: Vec::new(),
            service: crabitty_plugin_host::ServiceOptions {
                tool: None,
                ..Default::default()
            },
            secrets: None,
        }
    }

    /// Starts building a harness for a native service plugin: `exe` is
    /// the plugin's executable (installed at the manifest's `linux` or
    /// `windows` entry). Activation launches it through the plugin tool's
    /// sandbox launcher exactly as the GUI does.
    pub fn load_service(exe: impl Into<PathBuf>) -> Builder {
        Self::load(exe)
    }

    /// The plugin id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The directories.
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The root directory of this harness.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The host.
    pub fn host(&mut self) -> &mut PluginHost {
        &mut self.host
    }

    /// Waits until no call is running or queued. A first call activates
    /// the plugin, which compiles its component, and a call of a thousand
    /// host calls takes seconds of wall time on a loaded machine. The wait
    /// is synchronised on the plugin's state rather than a wall-clock
    /// guess: while a plugin is activating or active (its calls bounded
    /// by the host's own deadlines) the harness keeps waiting, up to
    /// [`ACTIVATION_WAIT`].
    pub fn wait_idle(&mut self) {
        let end = Instant::now() + ACTIVATION_WAIT;
        while !self.host.wait_idle(WAIT) {
            let states: Vec<(String, PluginState)> = self
                .host
                .contributions()
                .plugins
                .iter()
                .map(|p| (p.id.clone(), p.state.clone()))
                .collect();
            // Activating (compiling), or running a call that the host's
            // own call deadline bounds in plugin time: still progressing.
            let progressing = states
                .iter()
                .any(|(_, s)| matches!(s, PluginState::Activating | PluginState::Active));
            assert!(
                progressing && Instant::now() < end,
                "the plugin host stayed busy: {states:?}"
            );
        }
        self.collect();
    }

    fn collect(&mut self) {
        let mut r = self.host.take_requests();
        self.requests.append(&mut r);
    }

    /// Runs one of the plugin's actions and waits for it to finish.
    pub fn run_action(&mut self, name: &str, argument: Option<&str>) -> &mut Self {
        self.run_action_in(name, argument, Invocation::default())
    }

    /// [`Self::run_action`] with an invocation context.
    pub fn run_action_in(
        &mut self,
        name: &str,
        argument: Option<&str>,
        context: Invocation,
    ) -> &mut Self {
        self.start_action(name, argument, context);
        self.wait_idle();
        self
    }

    /// Starts an action without waiting (for actions that wait for the
    /// UI: answer with [`Self::ui_event`] or [`PluginHost::pane_opened`]).
    pub fn start_action(&mut self, name: &str, argument: Option<&str>, context: Invocation) {
        let text = match argument {
            Some(a) => format!("{}.{name}:{a}", self.id),
            None => format!("{}.{name}", self.id),
        };
        let action = ActionRef::parse(&text).expect("valid action reference");
        if let Err(e) = self.host.run_action(&action, context) {
            panic!("run_action {text}: {e}");
        }
    }

    /// Waits for a request matching `f` and returns it.
    pub fn wait_request<T>(&mut self, what: &str, f: impl Fn(&PluginRequest) -> Option<T>) -> T {
        let end = Instant::now() + WAIT;
        loop {
            self.collect();
            if let Some(t) = self.requests.iter().find_map(&f) {
                return t;
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; requests: {:#?}; log: {:#?}",
                self.requests,
                self.log()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Sends a terminal event.
    pub fn core_event(&mut self, e: CoreEvent) -> &mut Self {
        self.host.core_event(e);
        self
    }

    /// Answers a prompt or uses a panel.
    pub fn ui_event(&mut self, e: UiEvent) -> &mut Self {
        let id = self.id.clone();
        self.host.ui_event(&id, e);
        self.wait_idle();
        self
    }

    /// Every request recorded so far.
    pub fn requests(&mut self) -> Vec<PluginRequest> {
        self.collect();
        self.requests.clone()
    }

    /// Takes the recorded requests.
    pub fn take_requests(&mut self) -> Vec<PluginRequest> {
        self.collect();
        std::mem::take(&mut self.requests)
    }

    /// The plugin's log.
    pub fn log(&self) -> Vec<String> {
        self.host.plugin_log(&self.id)
    }

    /// Log lines `RESULT <action> ...` of the probe convention, without
    /// the prefix.
    pub fn results(&self, action: &str) -> Vec<String> {
        let tag = format!("RESULT {action} ");
        self.log()
            .iter()
            .filter_map(|l| l.split_once(&tag).map(|(_, r)| r.to_owned()))
            .collect()
    }

    /// The last result of `action`.
    pub fn last_result(&self, action: &str) -> String {
        self.results(action)
            .pop()
            .unwrap_or_else(|| panic!("no result for {action}; log: {:#?}", self.log()))
    }

    /// Waits (at most [`WAIT`]) for `f` to hold.
    pub fn wait_for(&mut self, what: &str, mut f: impl FnMut(&mut Self) -> bool) {
        let end = Instant::now() + WAIT;
        while !f(self) {
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; log: {:#?}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(5));
            self.collect();
        }
    }

    /// The plugin's state on the plugin page.
    pub fn state(&self) -> Option<PluginState> {
        self.host.state(&self.id)
    }

    /// The published contributions.
    pub fn contributions(&self) -> Arc<Contributions> {
        self.host.contributions()
    }

    /// Capability uses recorded: (capability, target).
    pub fn capability_uses(&self) -> Vec<(String, String)> {
        self.fake
            .capability_log
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, c, t)| (c.clone(), t.clone()))
            .collect()
    }

    /// Enables or disables the plugin live.
    pub fn set_enabled(&mut self, on: bool) -> &mut Self {
        let id = self.id.clone();
        self.host.set_enabled(&id, on);
        self.wait_idle();
        self
    }

    /// Stops the host (deactivating the plugin).
    pub fn shutdown(&mut self) {
        self.host.shutdown();
        self.collect();
    }
}

impl Drop for Testkit {
    fn drop(&mut self) {
        self.host.shutdown();
        if self.own_root {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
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
