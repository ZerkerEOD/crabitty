//! What the host needs from the rest of the application and cannot do
//! itself in this crate: traits with a safe default each, so the shell
//! (and the testkit) plug in the real or a fake implementation.
//!
//! - [`CapabilityLog`]: every capability use (spec 7.2); the package work
//!   persists it to `<state>/plugins/capability-log.jsonl`.
//! - [`SecretStore`]: the OS keychain (spec 6.8). The host enforces the
//!   per-plugin namespace; the store never sees a name without it.
//! - [`ClipboardSource`]: reading the clipboard (`clipboard.read`).
//! - [`SettingsSource`]: the user's `[plugin."<id>"]` values.
//! - [`Compiler`]: turns a component into a `.cwasm` (spec 4.3). The GUI
//!   uses [`ToolCompiler`], a subprocess of the plugin tool; nothing is
//!   compiled in the GUI process.
//! - [`NetTransport`] and [`Resolver`]: the network broker's transport
//!   ([`crate::net`]).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Where capability uses are recorded (never content). The host reports
/// every use; the log on disk counts one repeated within a minute instead
/// of writing it again (`crabitty_plugin_package::grants::CapabilityLog`).
pub trait CapabilityLog: Send + Sync {
    /// `plugin` used `capability` on `target` (a pane id, host, path or
    /// program; empty when there is none).
    fn record(&self, plugin: &str, capability: &str, target: &str);

    /// `plugin` tried `capability` on `target` and was refused (the
    /// service broker reports these). Default: not recorded.
    fn denied(&self, plugin: &str, capability: &str, target: &str) {
        let _ = (plugin, capability, target);
    }

    /// The host ends: what is still held in memory is written. Default:
    /// nothing is held.
    fn flush(&self) {}
}

/// Records nothing.
#[derive(Debug, Default)]
pub struct NoCapabilityLog;

impl CapabilityLog for NoCapabilityLog {
    fn record(&self, _: &str, _: &str, _: &str) {}
}

/// The OS keychain, addressed by `(service, name)`. The host builds the
/// service as `<app id>.plugin.<plugin id>` ([`secret_service`]).
pub trait SecretStore: Send + Sync {
    /// The value, if stored.
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, String>;
    /// Stores a value.
    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), String>;
    /// Removes a value (no error when absent).
    fn delete(&self, service: &str, name: &str) -> Result<(), String>;
}

/// The keychain service name of a plugin's secrets (spec 6.8).
pub fn secret_service(plugin: &str) -> String {
    format!("{}.plugin.{plugin}", crabitty_brand::APP_ID)
}

/// The OS keychain (the keychain crate) as the host's secret store.
/// The keychain is reached at the first `secrets` call, never before.
pub struct KeychainSecrets(pub Box<dyn crabitty_keychain::Keychain>);

impl std::fmt::Debug for KeychainSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeychainSecrets").finish_non_exhaustive()
    }
}

impl KeychainSecrets {
    /// This platform's keychain.
    pub fn platform() -> Self {
        Self(crabitty_keychain::platform())
    }
}

impl SecretStore for KeychainSecrets {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, String> {
        self.0.get(service, name).map_err(|e| e.to_string())
    }
    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), String> {
        self.0.set(service, name, value).map_err(|e| e.to_string())
    }
    fn delete(&self, service: &str, name: &str) -> Result<(), String> {
        self.0.delete(service, name).map_err(|e| e.to_string())
    }
}

/// No keychain: every call is unsupported (until the shell supplies one).
#[derive(Debug, Default)]
pub struct NoSecrets;

const NO_KEYCHAIN: &str = "the keychain is not available in this build";

impl SecretStore for NoSecrets {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Err(NO_KEYCHAIN.into())
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err(NO_KEYCHAIN.into())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Err(NO_KEYCHAIN.into())
    }
}

/// Reads the clipboard for `clipboard.read` (after the host's first-use
/// prompt).
pub trait ClipboardSource: Send + Sync {
    /// The clipboard's text.
    fn read_text(&self) -> Result<String, String>;
}

/// No clipboard access in this build.
#[derive(Debug, Default)]
pub struct NoClipboard;

impl ClipboardSource for NoClipboard {
    fn read_text(&self) -> Result<String, String> {
        Err("reading the clipboard is not available in this build".into())
    }
}

/// The user's values for a plugin's declared settings (`[plugin."<id>"]`
/// in the config file), as TOML value text per key.
pub trait SettingsSource: Send + Sync {
    /// `(key, toml text)` pairs the user set.
    fn values(&self, plugin: &str) -> Vec<(String, String)>;

    /// The user's `[plugin."<id>"]` table, when the source has the typed
    /// table (then `settings.get-all` validates it against the manifest
    /// with `core::plugins::effective_settings`). Default: none.
    fn table(&self, plugin: &str) -> Option<crabitty_core::plugins::PluginTable> {
        let _ = plugin;
        None
    }
}

/// No user values: every setting has its default.
#[derive(Debug, Default)]
pub struct DefaultSettings;

impl SettingsSource for DefaultSettings {
    fn values(&self, _: &str) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// Compiles a component file into a `.cwasm` for the AOT cache.
pub trait Compiler: Send + Sync {
    /// Compiles `input` to `output` (replacing it). Returns an error
    /// message for the plugin's log.
    fn compile(&self, input: &Path, output: &Path) -> Result<(), String>;
}

/// Longest the compiler subprocess may run.
pub const COMPILE_TIMEOUT: Duration = Duration::from_secs(120);

/// Runs `<plugin tool> compile IN OUT` (spec 4.3). The tool links
/// Cranelift; the GUI never does.
#[derive(Clone, Debug)]
pub struct ToolCompiler {
    /// The plugin tool executable.
    pub tool: PathBuf,
}

impl ToolCompiler {
    /// The tool next to the running executable.
    pub fn beside_current_exe() -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        let name = format!(
            "{}{}",
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
            std::env::consts::EXE_SUFFIX
        );
        let tool = exe.parent()?.join(name);
        tool.is_file().then_some(Self { tool })
    }
}

impl Compiler for ToolCompiler {
    fn compile(&self, input: &Path, output: &Path) -> Result<(), String> {
        let mut child = Command::new(&self.tool)
            .arg("compile")
            .arg(input)
            .arg(output)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run the plugin compiler: {e}"))?;
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut err = String::new();
                    if let Some(mut e) = child.stderr.take() {
                        use std::io::Read as _;
                        let _ = (&mut e).take(4096).read_to_string(&mut err);
                    }
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(format!("compiler failed ({status}): {}", err.trim()))
                    };
                }
                Ok(None) if start.elapsed() > COMPILE_TIMEOUT => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("compiler took too long".into());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

/// No compiler (the tool was not found): activation fails with a clear
/// message unless the artefact is already cached.
#[derive(Debug, Default)]
pub struct NoCompiler;

impl Compiler for NoCompiler {
    fn compile(&self, _: &Path, _: &Path) -> Result<(), String> {
        Err(format!(
            "the plugin compiler ({}) was not found next to the application",
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME
        ))
    }
}

pub use crate::net::{NetTransport, Resolver, SystemResolver, UnavailableTransport};

/// The capability log over the package store's ledger
/// (`crabitty_plugin_package::grants::FileLedger`): the uses in
/// `<state>/plugins/capability-log.jsonl`, repeats counted, and the first use of each
/// capability remembered in the grants file (spec 7.2). Uses by a plugin
/// whose id does not parse are not recorded (the host never creates one).
#[derive(Debug)]
pub struct LedgerLog(pub std::sync::Arc<crabitty_plugin_package::grants::FileLedger>);

impl CapabilityLog for LedgerLog {
    fn record(&self, plugin: &str, capability: &str, target: &str) {
        if let Ok(id) = crabitty_plugin_api::PluginId::parse(plugin) {
            self.0.record_name(&id, capability, target);
        }
    }

    fn denied(&self, plugin: &str, capability: &str, target: &str) {
        if let Ok(id) = crabitty_plugin_api::PluginId::parse(plugin) {
            self.0.record_denied(&id, capability, target);
        }
    }

    fn flush(&self) {
        self.0.log().flush();
    }
}
