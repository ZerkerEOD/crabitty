//! The plugin host as the GUI (Linux) and the Windows shell create it
//! (plugins spec 4.1, 7.6, 9.1): one [`BridgeFactory`] for both, so both
//! find the store where the `+plugin` tool installs (`Layout::platform`, the
//! one directory resolver) and get the same services.
//!
//! Installing the factory runs no plugin code; the core asks it for a host
//! only after the first frame and only with `plugins.enabled`.

use std::sync::Arc;

use crabitty_core::plugins::{BridgeFactory, NullBridge, PluginBridge, PluginsConfig};
use crabitty_plugin_package::store::Layout;

use crate::bridge::{HostOptions, PluginHost};
use crate::env::HostServices;
use crate::seams::{ClipboardSource, Compiler, LedgerLog};

type LayoutFn = dyn Fn() -> Option<Layout> + Send + Sync;

/// Creates the process's plugin host.
#[derive(Clone)]
pub struct PlatformFactory {
    layout: Arc<LayoutFn>,
    clipboard: Option<Arc<dyn ClipboardSource>>,
    compiler: Option<Arc<dyn Compiler>>,
    secrets: Option<Arc<dyn crate::seams::SecretStore>>,
    /// The plugin tool (compiler and network helper); default: next to
    /// the executable.
    tool: Option<std::path::PathBuf>,
    /// GUI or session daemon.
    mode: crate::bridge::HostMode,
    /// The run plugins are told; `None`: the process's own.
    run: Option<u64>,
}

impl std::fmt::Debug for PlatformFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformFactory").finish_non_exhaustive()
    }
}

impl Default for PlatformFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformFactory {
    /// The store of this user (`Layout::platform`) with the default
    /// services.
    pub fn new() -> Self {
        Self {
            layout: Arc::new(Layout::platform),
            clipboard: None,
            compiler: None,
            secrets: None,
            tool: None,
            mode: crate::bridge::HostMode::Gui,
            run: None,
        }
    }

    /// The session daemon's factory (remote-sessions spec 16.1): a
    /// headless host; give it the headless secret store with
    /// [`with_secrets`](Self::with_secrets) (spec 18.3).
    #[must_use]
    pub fn headless(mut self) -> Self {
        self.mode = crate::bridge::HostMode::Headless;
        self
    }

    /// The session daemon's factory, complete (remote-sessions spec 16.1):
    /// a headless host over the plugin store of `dirs`, with secrets in
    /// the headless order of spec 18.3 (the plugin tool's `secret` helper,
    /// `systemd-creds`, the file backend) rooted at `secrets_dir`, the
    /// daemon's own secrets directory. Nothing starts until the daemon
    /// first needs a plugin.
    pub fn daemon(dirs: crabitty_config::dirs::AppDirs, secrets_dir: &std::path::Path) -> Self {
        let tool = crate::seams::ToolCompiler::beside_current_exe().map(|c| c.tool);
        let chain = crabitty_keychain::headless_chain(secrets_dir, tool.as_deref());
        Self::new()
            .headless()
            .with_layout(Layout::from_dirs(dirs))
            .with_secrets(Arc::new(crate::seams::KeychainSecrets(chain)))
    }

    /// The run plugins are told (`capture.run-info`): the session daemon
    /// gives its epoch, which survives a live upgrade.
    #[must_use]
    pub fn with_run(mut self, run: u64) -> Self {
        self.run = Some(run);
        self
    }

    /// The run set with [`with_run`](Self::with_run), if any.
    pub fn run(&self) -> Option<u64> {
        self.run
    }

    /// The plugin tool to run for compiling and for network fetches.
    #[must_use]
    pub fn with_tool(mut self, tool: std::path::PathBuf) -> Self {
        self.tool = Some(tool);
        self
    }

    /// Uses `layout` instead of resolving the store from the environment
    /// (tests resolve it with the same resolver from a given environment).
    #[must_use]
    pub fn with_layout(mut self, layout: Layout) -> Self {
        self.layout = Arc::new(move || Some(layout.clone()));
        self
    }

    /// Clipboard reads for `clipboard.read` (the shell's clipboard).
    #[must_use]
    pub fn with_clipboard(mut self, clipboard: Arc<dyn ClipboardSource>) -> Self {
        self.clipboard = Some(clipboard);
        self
    }

    /// The secret store (default: the platform keychain).
    #[must_use]
    pub fn with_secrets(mut self, secrets: Arc<dyn crate::seams::SecretStore>) -> Self {
        self.secrets = Some(secrets);
        self
    }

    /// The AOT compiler (default: the plugin tool next to the executable).
    #[must_use]
    pub fn with_compiler(mut self, compiler: Arc<dyn Compiler>) -> Self {
        self.compiler = Some(compiler);
        self
    }

    /// The services the host gets for `layout`: the store's capability
    /// ledger and use log (spec 7.2), the shell's clipboard, the compiler;
    /// the user's plugin settings arrive through `PluginBridge::configure`.
    pub fn services(&self, layout: &Layout) -> HostServices {
        use crabitty_plugin_package::grants::{CapabilityLog, FileLedger, MAX_LOG_BYTES};
        let mut s = HostServices::default();
        let grants =
            crabitty_plugin_package::grants::read_grants(&layout.grants_file()).unwrap_or_default();
        let ledger = FileLedger::new(
            layout.grants_file(),
            grants,
            CapabilityLog::new(layout.capability_log(), MAX_LOG_BYTES),
        );
        s.capability_log = Arc::new(LedgerLog(Arc::new(ledger)));
        // `secrets` in the OS keychain (spec 6.8), reached lazily.
        s.secrets = match &self.secrets {
            Some(k) => k.clone(),
            None => Arc::new(crate::seams::KeychainSecrets::platform()),
        };
        // `net.fetch` exchanges run in the plugin tool: the GUI process
        // links no TLS (ADR 0127 amendment of 2026-11-16).
        let tool = self
            .tool
            .clone()
            .or_else(|| crate::seams::ToolCompiler::beside_current_exe().map(|c| c.tool));
        if let Some(tool) = tool {
            s.compiler = Arc::new(crate::seams::ToolCompiler { tool: tool.clone() });
            // Service plugins: the sandbox launcher and askpass helper.
            s.service.tool = Some(tool.clone());
            s.net = Arc::new(crate::net_helper::ToolNetTransport { tool });
        }
        if let Some(c) = &self.clipboard {
            s.clipboard = c.clone();
        }
        if let Some(c) = &self.compiler {
            s.compiler = c.clone();
        }
        s
    }

    /// The host itself (not yet started), or `None` without a store.
    pub fn host(&self, config: &PluginsConfig) -> Option<PluginHost> {
        let layout = (self.layout)()?;
        let services = self.services(&layout);
        let mut options = HostOptions::new(layout, config.plugins.clone());
        options.services = services;
        options.mode = self.mode;
        if let Some(run) = self.run {
            options.run = run;
        }
        Some(PluginHost::new(options))
    }
}

impl BridgeFactory for PlatformFactory {
    fn create(&self, config: &PluginsConfig) -> Box<dyn PluginBridge> {
        match self.host(config) {
            Some(h) => Box::new(h),
            // No home directory: no plugin store, no plugins.
            None => Box::new(NullBridge::default()),
        }
    }
}
