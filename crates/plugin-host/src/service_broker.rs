//! The broker (spec 8.3; ADR 0114 "broker first"): every privileged
//! operation a service plugin asks for over the RPC is checked against its
//! grants and the grant table, logged, and done by the host.
//!
//! - **Grant check on every call.** A capability counts only if it is in
//!   the plugin's granted set **and** the grant table allows it at the
//!   plugin's trust level (`Capability::grant` is not `Never`), so a
//!   grants file that lists `process.spawn` for an unsigned plugin still
//!   grants nothing.
//! - **Audit seam.** Every brokered operation, allowed or denied, emits a
//!   [`CapabilityUse`] (spec 7.2: plugin, capability, target, time; never
//!   content) to the [`CapabilityAudit`] sink; [`CapabilityLogFile`] writes
//!   `capability-log.jsonl` with rotation at 10 MiB.
//! - **`fs`** and **`fs2`** (API 1.5: a folder listed with times):
//!   [`crate::service_fs`].
//! - **`processes`** (API 1.5): the running programs of this account by
//!   declared name, [`crate::service_procs`], at most
//!   [`crate::service_procs::CALLS_PER_SECOND`] calls a second.
//! - **`process.run`**: the program is resolved by basename in fixed system
//!   directories (never a plugin's `PATH`), its arguments checked by
//!   [`crate::service_argv`], the environment built by the host (a short
//!   allow-list from the plugin; `SSH_ASKPASS` and
//!   `SSH_ASKPASS_REQUIRE=force` per ADR 0105; the agent socket only with
//!   `agent.sock`), no terminal (pipes; its own process group), capped
//!   output and time. It runs in the home folder or not at all, and a
//!   timeout ends everything it started. Inside Flatpak the program runs
//!   on the host through `flatpak-spawn --host`.
//! - `git` is not one of these programs: the state of a pane's repository
//!   (API 1.8) has its own call ([`crate::calls_1_8`]).
//! - **`agent.sock`**: the plugin never receives the socket. Spawned
//!   programs get `SSH_AUTH_SOCK` only with the grant; without it ssh also
//!   gets `-o IdentityAgent=none` first (the first value wins), so a user
//!   configuration naming an agent is not used on the plugin's behalf.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_plugin_api::{Capability, GrantMode, PluginKind, TrustLevel};
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_rpc::api::{
    Command, FsListArgs, FsOpenArgs, FsReplaceArgs, FsReplaceIfArgs, FsStatArgs, OpenMode, Output,
    ProcessRunArgs, WitError, names,
};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::procs::{
    DirEntry, ListDirTimedArgs, ListRunningArgs, ProcessInfo, names as names_1_5,
};
use crabitty_plugin_rpc::value::Value;

use crate::limits::RateLimiter;
use crate::service_argv::{self, PathRules};
use crate::service_askpass::{AskpassServer, AskpassUi};
use crate::service_fs::{self, FsPolicy};

/// Largest standard input of a spawned program.
pub const MAX_STDIN: usize = 1 << 20;
/// Largest captured standard output and error, each.
pub const MAX_OUTPUT: usize = 4 << 20;
/// Longest run of a spawned program.
pub const MAX_TIMEOUT_MS: u32 = 600_000;
/// Timeout when the plugin passes 0.
pub const DEFAULT_TIMEOUT_MS: u32 = 30_000;
/// Programs running at once for one plugin.
pub const MAX_PROCESSES: usize = 4;
/// Most arguments, and the longest one.
pub const MAX_ARGS: usize = 256;
/// See [`MAX_ARGS`].
pub const MAX_ARG: usize = 4096;
/// The capability log rotates beyond this.
pub const CAPABILITY_LOG_MAX: u64 = 10 << 20;

/// Environment variables a plugin may set for a spawned program.
pub const ENV_ALLOWED: &[&str] = &[
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "LC_COLLATE",
    "LC_NUMERIC",
    "LC_TIME",
    "TZ",
];

/// Where programs are looked up on Linux (spec 8.3), in order.
#[cfg(unix)]
pub const PROGRAM_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/local/bin"];

/// One use of a capability (spec 7.2): what the audit seam records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityUse {
    /// The plugin.
    pub plugin: String,
    /// Capability name (`fs.read`, `fs.write`, `process.spawn`,
    /// `agent.sock`).
    pub capability: String,
    /// What it was used on: a path or a program name; never content or
    /// arguments.
    pub target: String,
    /// Whether the broker allowed it.
    pub allowed: bool,
    /// Milliseconds since the Unix epoch.
    pub time_ms: u64,
}

/// Receives every brokered capability use.
pub trait CapabilityAudit: Send + Sync {
    /// Records one use. Must not block for long (called on broker
    /// threads).
    fn record(&self, entry: &CapabilityUse);
}

/// Keeps uses in memory (tests, and the plugin page's recent list).
#[derive(Debug, Default)]
pub struct MemoryAudit(Mutex<Vec<CapabilityUse>>);

impl MemoryAudit {
    /// Everything recorded so far.
    pub fn entries(&self) -> Vec<CapabilityUse> {
        self.0.lock().map(|v| v.clone()).unwrap_or_default()
    }
}

impl CapabilityAudit for MemoryAudit {
    fn record(&self, entry: &CapabilityUse) {
        if let Ok(mut v) = self.0.lock() {
            v.push(entry.clone());
        }
    }
}

/// The broker's uses into the host's capability log (spec 7.2): the same
/// `<state>/plugins/capability-log.jsonl` the component calls write
/// (`crabitty_plugin_package::grants::CapabilityLog`, through the
/// [`crate::seams::CapabilityLog`] the host was given), refused attempts
/// marked `denied`.
#[derive(Clone)]
pub struct LogAudit(pub Arc<dyn crate::seams::CapabilityLog>);

impl std::fmt::Debug for LogAudit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogAudit").finish_non_exhaustive()
    }
}

impl CapabilityAudit for LogAudit {
    fn record(&self, entry: &CapabilityUse) {
        if entry.allowed {
            self.0
                .record(&entry.plugin, &entry.capability, &entry.target);
        } else {
            self.0
                .denied(&entry.plugin, &entry.capability, &entry.target);
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The home folder of the account the host runs as.
pub(crate) fn default_home() -> PathBuf {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    env("HOME")
        .or_else(|| env("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/nonexistent"))
}

/// What the broker needs to know about one plugin and this machine.
#[derive(Clone)]
pub struct BrokerConfig {
    /// The plugin.
    pub plugin_id: String,
    /// Its trust level (the grant table's column).
    pub trust: TrustLevel,
    /// Its granted capabilities.
    pub granted: Vec<Capability>,
    /// The home directory (`~`).
    pub home: PathBuf,
    /// Directories no capability reaches (the layout's, spec 7.6).
    pub protected: Vec<PathBuf>,
    /// Where programs are looked up, in order.
    pub program_dirs: Vec<PathBuf>,
    /// Directory for ssh control sockets (`-S`), if any.
    pub runtime_dir: Option<PathBuf>,
    /// The askpass helper (ADR 0105), if the host has one.
    pub askpass: Option<PathBuf>,
    /// Shows the askpass prompts of spawned programs (attributed to the
    /// plugin); with [`Self::askpass`] and [`Self::runtime_dir`], each run
    /// gets its own endpoint ([`crate::service_askpass`]).
    pub askpass_ui: Option<Arc<dyn AskpassUi>>,
    /// The user's agent socket (Unix) or pipe (Windows).
    pub agent_socket: Option<PathBuf>,
    /// Host environment handed to spawned programs (the askpass helper
    /// needs the display variables).
    pub inherit_env: Vec<(String, String)>,
    /// Run programs on the host through `flatpak-spawn --host`.
    pub flatpak: bool,
    /// The audit seam.
    pub audit: Arc<dyn CapabilityAudit>,
    /// Name resolution for `net-connect.connect` (API 1.1).
    pub resolver: Arc<dyn crate::net::Resolver>,
    /// What the running `deliver` call adds (the plugin's
    /// `ExtState::net_call`, set by the host for that call only).
    pub net_call: Arc<Mutex<crate::net::CallNet>>,
}

impl std::fmt::Debug for BrokerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerConfig")
            .field("plugin_id", &self.plugin_id)
            .field("trust", &self.trust)
            .field("granted", &self.granted)
            .finish_non_exhaustive()
    }
}

impl BrokerConfig {
    /// Defaults for this machine: home, protected directories from
    /// `layout`, fixed program directories, the display and runtime
    /// variables, the agent socket from `SSH_AUTH_SOCK`, Flatpak detection.
    pub fn new(
        plugin_id: &str,
        trust: TrustLevel,
        granted: Vec<Capability>,
        layout: &Layout,
        audit: Arc<dyn CapabilityAudit>,
    ) -> Self {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        let home = default_home();
        let mut protected = vec![
            layout.data.clone(),
            layout.state.clone(),
            layout.cache.clone(),
            layout.config.clone(),
        ];
        protected.extend(layout.bundled.clone());
        let inherit_env = [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
            "USER",
            "LOGNAME",
            "LANG",
            "SystemRoot",
            "SystemDrive",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "APPDATA",
            "LOCALAPPDATA",
            "USERNAME",
        ]
        .iter()
        .filter_map(|k| Some(((*k).to_owned(), std::env::var(k).ok()?)))
        .collect();
        Self {
            plugin_id: plugin_id.to_owned(),
            trust,
            granted,
            home,
            protected,
            program_dirs: default_program_dirs(),
            runtime_dir: env("XDG_RUNTIME_DIR")
                .map(|d| PathBuf::from(d).join(crabitty_brand::DIR_NAME)),
            askpass: None,
            askpass_ui: None,
            agent_socket: env("SSH_AUTH_SOCK").map(PathBuf::from),
            inherit_env,
            flatpak: Path::new("/.flatpak-info").exists(),
            audit,
            resolver: Arc::new(crate::net::SystemResolver),
            net_call: Arc::default(),
        }
    }
}

/// The fixed program directories of this platform.
pub fn default_program_dirs() -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        PROGRAM_DIRS.iter().map(PathBuf::from).collect()
    }
    #[cfg(windows)]
    {
        // ADR 0104: System32\OpenSSH, then Program Files\OpenSSH; never
        // the plugin's PATH.
        let root = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let pf = std::env::var_os("ProgramFiles")
            .map_or_else(|| PathBuf::from(r"C:\Program Files"), PathBuf::from);
        vec![root.join("System32").join("OpenSSH"), pf.join("OpenSSH")]
    }
    #[cfg(not(any(unix, windows)))]
    {
        Vec::new()
    }
}

/// What a brokered call produced.
#[derive(Debug)]
pub struct Brokered {
    /// The response.
    pub response: Response,
    /// A file to pass with it (`fs.open`).
    pub file: Option<File>,
}

impl Brokered {
    fn value<T: Value>(v: &T) -> Self {
        Self {
            response: Response::Returned(v.to_bytes()),
            file: None,
        }
    }
}

/// The broker of one plugin.
pub struct Broker {
    cfg: BrokerConfig,
    fs: FsPolicy,
    running: AtomicUsize,
    /// `processes.list-running` calls of this plugin.
    procs_rate: Mutex<RateLimiter>,
}

impl std::fmt::Debug for Broker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Broker")
            .field("plugin", &self.cfg.plugin_id)
            .finish_non_exhaustive()
    }
}

impl Broker {
    /// A broker for `cfg`.
    pub fn new(cfg: BrokerConfig) -> Self {
        let fs = FsPolicy::new(&cfg.home, &cfg.protected);
        Self {
            cfg,
            fs,
            running: AtomicUsize::new(0),
            procs_rate: Mutex::new(RateLimiter::new(crate::service_procs::CALLS_PER_SECOND)),
        }
    }

    /// The configuration.
    pub fn config(&self) -> &BrokerConfig {
        &self.cfg
    }

    /// Whether a function name is one of the broker's.
    pub fn handles(name: &str) -> bool {
        matches!(
            name,
            names::FS_OPEN
                | names::FS_STAT
                | names::FS_REPLACE
                | names::FS_LIST_DIR
                | names::FS_REPLACE_IF
                | names::PROCESS_RUN
                | names::PROCESS_HAS_ASKPASS
                | crabitty_plugin_rpc::remote::names::NET_CONNECT
                | names_1_5::FS2_LIST_DIR_TIMED
                | names_1_5::PROCESSES_LIST_RUNNING
        )
    }

    /// Runs one brokered call from its encoded arguments.
    pub fn call(&self, name: &str, args: &[u8]) -> Brokered {
        let bad = |e: crabitty_plugin_rpc::value::ValueError| Brokered {
            response: Response::Failed(format!("{name}: {e}")),
            file: None,
        };
        match name {
            names::FS_OPEN => match FsOpenArgs::from_bytes(args) {
                Ok((path, mode)) => match self.fs_open(&path, mode) {
                    Ok(f) => Brokered {
                        response: Response::Returned(Ok::<u32, WitError>(0).to_bytes()),
                        file: Some(f),
                    },
                    Err(e) => Brokered::value(&Err::<u32, WitError>(e)),
                },
                Err(e) => bad(e),
            },
            names::FS_STAT => match FsStatArgs::from_bytes(args) {
                Ok((path,)) => Brokered::value(&self.fs_stat(&path)),
                Err(e) => bad(e),
            },
            names::FS_REPLACE => match FsReplaceArgs::from_bytes(args) {
                Ok((path, contents)) => Brokered::value(&self.fs_replace(&path, &contents.0)),
                Err(e) => bad(e),
            },
            names::FS_LIST_DIR => match FsListArgs::from_bytes(args) {
                Ok((path,)) => Brokered::value(&self.fs_list(&path)),
                Err(e) => bad(e),
            },
            names_1_5::FS2_LIST_DIR_TIMED => match ListDirTimedArgs::from_bytes(args) {
                Ok((path,)) => Brokered::value(&self.fs_list_timed(&path)),
                Err(e) => bad(e),
            },
            names_1_5::PROCESSES_LIST_RUNNING => match ListRunningArgs::from_bytes(args) {
                Ok((wanted,)) => Brokered::value(&self.processes_list(&wanted)),
                Err(e) => bad(e),
            },
            names::FS_REPLACE_IF => match FsReplaceIfArgs::from_bytes(args) {
                Ok((path, contents, expected)) => {
                    Brokered::value(&self.fs_replace_if(&path, &contents.0, &expected))
                }
                Err(e) => bad(e),
            },
            names::PROCESS_HAS_ASKPASS => Brokered {
                response: Response::Returned(self.has_askpass().to_bytes()),
                file: None,
            },
            names::PROCESS_RUN => match ProcessRunArgs::from_bytes(args) {
                Ok((cmd,)) => Brokered::value(&self.process_run(cmd)),
                Err(e) => bad(e),
            },
            crabitty_plugin_rpc::remote::names::NET_CONNECT => {
                match crabitty_plugin_rpc::remote::NetConnectArgs::from_bytes(args) {
                    Ok((host, port)) => match self.net_connect(&host, port) {
                        Ok(f) => Brokered {
                            response: Response::Returned(Ok::<u32, WitError>(0).to_bytes()),
                            file: Some(f),
                        },
                        Err(e) => Brokered::value(&Err::<u32, WitError>(e)),
                    },
                    Err(e) => bad(e),
                }
            }
            other => Brokered {
                response: Response::Failed(format!("unknown function {other}")),
                file: None,
            },
        }
    }

    /// `net-connect.connect` (API 1.1, `crate::net_connect`): a socket to
    /// exactly a granted `host:port`, checked address by address.
    pub fn net_connect(&self, host: &str, port: u16) -> Result<File, WitError> {
        use crate::net_connect::Admitted;
        let call = self
            .cfg
            .net_call
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let admitted = if self.effective().any(|c| c.admits_connect(host, port)) {
            Admitted::Manifest
        } else if call
            .grant
            .as_deref()
            .filter(|g| g.starts_with("net.connect:"))
            .and_then(|g| Capability::parse(g).ok())
            .is_some_and(|c| c.admits_connect(host, port))
        {
            Admitted::Call
        } else {
            Admitted::No
        };
        let target = format!("{}:{port}", crate::sanitize::line(host, 253));
        let r = crate::net_connect::plan_with(
            admitted,
            call.excepts(host),
            host,
            port,
            self.cfg.resolver.as_ref(),
        )
        .and_then(|addrs| crate::net_connect::connect(&addrs, crate::net_connect::CONNECT_TIMEOUT))
        .and_then(crate::net_connect::into_file);
        self.audit(
            "net.connect",
            &target,
            !matches!(r, Err(WitError::Denied(_))),
        );
        r
    }

    fn audit(&self, capability: &str, target: &str, allowed: bool) {
        self.cfg.audit.record(&CapabilityUse {
            plugin: self.cfg.plugin_id.clone(),
            capability: capability.to_owned(),
            target: target.to_owned(),
            allowed,
            time_ms: now_ms(),
        });
    }

    /// The granted capabilities that pass the grant table.
    fn effective(&self) -> impl Iterator<Item = &Capability> {
        self.cfg
            .granted
            .iter()
            .filter(|c| c.grant(self.cfg.trust, PluginKind::Service) != GrantMode::Never)
    }

    fn globs(&self, write: bool) -> Vec<String> {
        self.effective()
            .filter_map(|c| match (c, write) {
                (Capability::FsRead { globs }, false) | (Capability::FsWrite { globs }, true) => {
                    Some(globs.clone())
                }
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn may_spawn(&self, program: &str) -> bool {
        self.effective().any(|c| {
            matches!(c, Capability::ProcessSpawn { programs } if programs.iter().any(|p| p == program))
        })
    }

    fn has_agent(&self) -> bool {
        self.effective().any(|c| matches!(c, Capability::AgentSock))
    }

    /// Resolves a path for reading (`fs.read`) or writing (`fs.write`).
    fn resolve(&self, raw: &str, write: bool, create: bool) -> Result<PathBuf, WitError> {
        self.resolve_making(raw, write, create, false)
    }

    /// [`Self::resolve`]; `make_parent` creates a missing parent directory
    /// that is exactly a granted glob's directory (`fs.open` for writing,
    /// `fs.replace`, `fs.replace-if`; never while checking arguments).
    fn resolve_making(
        &self,
        raw: &str,
        write: bool,
        create: bool,
        make_parent: bool,
    ) -> Result<PathBuf, WitError> {
        let cap = if write { "fs.write" } else { "fs.read" };
        let r = self
            .fs
            .resolve_making(raw, &self.globs(write), create, make_parent, cap);
        let target = r
            .as_ref()
            .map_or_else(|_| raw.to_owned(), |p| p.display().to_string());
        self.audit(cap, &target, r.is_ok());
        r
    }

    /// `fs.open`.
    pub fn fs_open(&self, path: &str, mode: OpenMode) -> Result<File, WitError> {
        let write = mode != OpenMode::Read;
        let canonical = self.resolve_making(path, write, write, write)?;
        service_fs::open(&canonical, mode).map_err(|e| service_fs::io_error(&e))
    }

    /// `fs.stat`.
    pub fn fs_stat(&self, path: &str) -> Result<(u64, u64, bool), WitError> {
        let canonical = self.resolve(path, false, false)?;
        service_fs::stat(&canonical).map_err(|e| service_fs::io_error(&e))
    }

    /// `fs.replace`.
    pub fn fs_replace(&self, path: &str, contents: &[u8]) -> Result<(), WitError> {
        if contents.len() > service_fs::MAX_REPLACE {
            return Err(WitError::Invalid("contents over 16 MiB".into()));
        }
        let canonical = self.resolve_making(path, true, true, true)?;
        service_fs::replace(&canonical, contents).map_err(|e| service_fs::io_error(&e))
    }

    /// `fs.list-dir`.
    pub fn fs_list(&self, path: &str) -> Result<Vec<String>, WitError> {
        let r = self.fs.list(path, &self.globs(false), "fs.read");
        self.audit("fs.read", path, r.is_ok());
        r
    }

    /// `fs2.list-dir-timed` (API 1.5): [`FsPolicy::list_timed`].
    pub fn fs_list_timed(&self, path: &str) -> Result<Vec<DirEntry>, WitError> {
        let r = self.fs.list_timed(path, &self.globs(false), "fs.read");
        self.audit("fs.read", path, r.is_ok());
        r
    }

    /// The program names of the plugin's `processes.list` grants.
    fn process_names(&self) -> Vec<String> {
        self.effective()
            .filter_map(|c| match c {
                Capability::ProcessesList { names } => Some(names.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// `processes.list-running` (API 1.5, [`crate::service_procs`]): the
    /// running programs of this account that match `wanted` (each one
    /// granted; empty: every granted name). The grant is checked before
    /// the rate, so a refused call costs nothing.
    pub fn processes_list(&self, wanted: &[String]) -> Result<Vec<ProcessInfo>, WitError> {
        let target = crate::service_procs::log_target(wanted);
        let names = match crate::service_procs::names_to_find(wanted, &self.process_names()) {
            Ok(n) => n,
            Err(e) => {
                self.audit("processes.list", &target, false);
                return Err(e);
            }
        };
        let allowed = self
            .procs_rate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .allow();
        if !allowed {
            return Err(WitError::Limited);
        }
        self.audit("processes.list", &target, true);
        let asked: Vec<&str> = names.iter().map(String::as_str).collect();
        let found = crabitty_pty::proclist::find(&asked).map_err(|e| {
            if e.kind() == std::io::ErrorKind::Unsupported {
                WitError::Unsupported(
                    "the list of processes is not available on this system".into(),
                )
            } else {
                WitError::Other(format!("the list of processes could not be read: {e}"))
            }
        })?;
        Ok(crate::service_procs::bounded(
            found.into_iter().map(crate::service_procs::info).collect(),
        ))
    }

    /// `fs.replace-if`: `Ok(false)` when the current contents do not have
    /// the expected SHA-256 (empty: the file must not exist).
    pub fn fs_replace_if(
        &self,
        path: &str,
        contents: &[u8],
        expected: &str,
    ) -> Result<bool, WitError> {
        if contents.len() > service_fs::MAX_REPLACE {
            return Err(WitError::Invalid("contents over 16 MiB".into()));
        }
        let valid = expected.is_empty()
            || (expected.len() == 64
                && expected
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        if !valid {
            return Err(WitError::Invalid(
                "expected-sha256 must be 64 lower-case hex digits or empty".into(),
            ));
        }
        let canonical = self.resolve_making(path, true, true, true)?;
        let current = service_fs::sha256_hex(&canonical).map_err(|e| service_fs::io_error(&e))?;
        let matches = match current {
            None => expected.is_empty(),
            Some(h) => !expected.is_empty() && h == expected,
        };
        if !matches {
            return Ok(false);
        }
        service_fs::replace(&canonical, contents).map_err(|e| service_fs::io_error(&e))?;
        Ok(true)
    }

    /// `process.has-askpass`: programs of this plugin can prompt through
    /// the host (the helper, the prompt and a runtime directory for the
    /// endpoint are there; Unix only, ADR 0105).
    pub fn has_askpass(&self) -> bool {
        cfg!(unix)
            && self.cfg.askpass.is_some()
            && self.cfg.askpass_ui.is_some()
            && self.cfg.runtime_dir.is_some()
    }

    /// Checks a command without running it; returns the program's path and
    /// the full argument list.
    pub fn prepare(&self, cmd: &Command) -> Result<(PathBuf, Vec<String>), WitError> {
        let p = &cmd.program;
        let valid_name = !p.is_empty()
            && p.len() <= 64
            && !p.starts_with('.')
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.');
        if !valid_name {
            return Err(WitError::Invalid("program must be a basename".into()));
        }
        if !self.may_spawn(p) {
            self.audit("process.spawn", p, false);
            return Err(WitError::Denied("process.spawn".into()));
        }
        if !service_argv::PROGRAMS.contains(&p.as_str()) {
            self.audit("process.spawn", p, false);
            return Err(WitError::Unsupported(format!("no argument rules for {p}")));
        }
        if cmd.args.len() > MAX_ARGS || cmd.args.iter().any(|a| a.len() > MAX_ARG) {
            return Err(WitError::Invalid("too many or too long arguments".into()));
        }
        if cmd.stdin.len() > MAX_STDIN {
            return Err(WitError::Invalid("standard input over 1 MiB".into()));
        }
        if cmd.timeout_ms > MAX_TIMEOUT_MS {
            return Err(WitError::Invalid("timeout over 600000 ms".into()));
        }
        for kv in &cmd.env {
            if !ENV_ALLOWED.contains(&kv.key.as_str()) {
                return Err(WitError::Invalid(format!(
                    "environment variable {} is not allowed",
                    kv.key
                )));
            }
            if kv.value.contains('\0') || kv.value.len() > MAX_ARG {
                return Err(WitError::Invalid("bad environment value".into()));
            }
        }
        // Path arguments the rules checked, as written: a leading `~/` in
        // them is expanded below (ssh and ssh-keygen do not expand it in
        // `-F`, `-f`, `-i` and similar arguments).
        let checked = std::cell::RefCell::new(Vec::<String>::new());
        let read = |s: &str| {
            checked.borrow_mut().push(s.to_owned());
            self.resolve(s, false, false).map(|_| ())
        };
        let write = |s: &str| {
            checked.borrow_mut().push(s.to_owned());
            self.resolve(s, true, true).map(|_| ())
        };
        let rules = PathRules {
            read: &read,
            write: &write,
            runtime_dir: self.cfg.runtime_dir.as_deref(),
        };
        if let Err(e) = service_argv::check(p, &cmd.args, &rules) {
            self.audit("process.spawn", p, false);
            return Err(e);
        }
        let path = self.find_program(p).ok_or_else(|| {
            self.audit("process.spawn", p, false);
            WitError::Unsupported(format!("{p} is not installed"))
        })?;
        let mut args = Vec::with_capacity(cmd.args.len() + 2);
        if p == "ssh" && !self.has_agent() {
            args.push("-o".to_owned());
            args.push("IdentityAgent=none".to_owned());
        }
        let home = self.fs.home.clone();
        args.extend(
            cmd.args
                .iter()
                .map(|a| expand_checked_home(a, &checked.borrow(), &home)),
        );
        Ok((path, args))
    }

    fn find_program(&self, name: &str) -> Option<PathBuf> {
        let file = if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_owned()
        };
        if self.cfg.flatpak {
            // Resolved on the host by flatpak-spawn; the name is checked.
            return Some(PathBuf::from("/usr/bin").join(file));
        }
        self.cfg
            .program_dirs
            .iter()
            .map(|d| d.join(&file))
            .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file()))
    }

    /// The environment of `program`, found for `cmd`.
    pub fn environment(&self, cmd: &Command, program: &Path) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        if let Some(path) = child_path(program) {
            env.insert("PATH".to_owned(), path);
        }
        env.insert("HOME".to_owned(), self.cfg.home.display().to_string());
        for (k, v) in &self.cfg.inherit_env {
            env.insert(k.clone(), v.clone());
        }
        for kv in &cmd.env {
            env.insert(kv.key.clone(), kv.value.clone());
        }
        if let Some(a) = &self.cfg.askpass {
            env.insert("SSH_ASKPASS".to_owned(), a.display().to_string());
            env.insert("SSH_ASKPASS_REQUIRE".to_owned(), "force".to_owned());
        } else {
            // No helper (Windows, ADR 0105 not built there yet): never try
            // to prompt, so the program fails at once instead of waiting
            // on a console it does not have.
            env.insert("SSH_ASKPASS_REQUIRE".to_owned(), "never".to_owned());
        }
        match (&self.cfg.agent_socket, self.has_agent()) {
            (Some(sock), true) => {
                env.insert("SSH_AUTH_SOCK".to_owned(), sock.display().to_string());
            }
            _ => {
                // Windows ssh falls back to its default agent pipe when the
                // variable is unset; name one that does not exist.
                #[cfg(windows)]
                env.insert(
                    "SSH_AUTH_SOCK".to_owned(),
                    format!(r"\\.\pipe\{}-no-agent", crabitty_brand::DIR_NAME),
                );
            }
        }
        env
    }

    /// `process.run`.
    pub fn process_run(&self, cmd: Command) -> Result<Output, WitError> {
        let (path, args) = self.prepare(&cmd)?;
        let agent = self.has_agent() && self.cfg.agent_socket.is_some();
        if self.running.fetch_add(1, Ordering::SeqCst) >= MAX_PROCESSES {
            self.running.fetch_sub(1, Ordering::SeqCst);
            return Err(WitError::Limited);
        }
        self.audit("process.spawn", &cmd.program, true);
        if agent {
            self.audit("agent.sock", &cmd.program, true);
        }
        let mut env = self.environment(&cmd, &path);
        // The askpass endpoint lives exactly as long as this run.
        let _askpass = match (
            &self.cfg.askpass,
            &self.cfg.askpass_ui,
            &self.cfg.runtime_dir,
        ) {
            (Some(_), Some(ui), Some(dir)) => {
                match AskpassServer::start(dir, &cmd.program, ui.clone()) {
                    Ok(server) => {
                        env.extend(server.env());
                        Some(server)
                    }
                    Err(_) => None,
                }
            }
            _ => None,
        };
        let timeout = Duration::from_millis(u64::from(if cmd.timeout_ms == 0 {
            DEFAULT_TIMEOUT_MS
        } else {
            cmd.timeout_ms
        }));
        let r = run(
            &path,
            &args,
            &env,
            &self.cfg.home,
            cmd.stdin,
            timeout,
            self.cfg.flatpak,
        );
        self.running.fetch_sub(1, Ordering::SeqCst);
        let mut out = r.map_err(|e| match e {
            RunError::Folder => WitError::Other(format!(
                "could not run {}: the home folder it runs in is not there",
                cmd.program
            )),
            RunError::Io(e) => {
                WitError::Other(format!("could not run {}: {:?}", cmd.program, e.kind()))
            }
        })?;
        if !self.has_askpass() && out.code != Some(0) && needed_a_prompt(&out.stderr) {
            out.stderr.extend_from_slice(NO_PROMPT_NOTE.as_bytes());
        }
        Ok(out)
    }
}

/// Appended to the standard error of a program that failed because it
/// needed to ask the user something while the host has no askpass
/// endpoint (Windows in Phase 4).
pub const NO_PROMPT_NOTE: &str = "\n[host] this program needed to ask for a passphrase or a \
confirmation, which the terminal cannot show for plugins on this platform yet; run it in a \
terminal pane instead\n";

/// Whether standard error says the program wanted a prompt.
fn needed_a_prompt(stderr: &[u8]) -> bool {
    let s = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    [
        "passphrase",
        "password:",
        "askpass",
        "read_passphrase",
        "host key verification failed",
        "can't open /dev/tty",
    ]
    .iter()
    .any(|n| s.contains(n))
}

/// Expands a leading `~/` in one argument when it is, or ends with, a path
/// the argument rules checked (`-f ~/x`, `-f~/x`, `-o IdentityFile=~/x`):
/// the broker checked that path with `~` as `home`, so the program gets the
/// same file. Any other argument is passed as written.
pub fn expand_checked_home(arg: &str, checked: &[String], home: &Path) -> String {
    for p in checked {
        let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) else {
            continue;
        };
        let Some(prefix) = arg.strip_suffix(p.as_str()) else {
            continue;
        };
        if prefix.is_empty()
            || prefix.ends_with('=')
            || (prefix.starts_with('-') && !prefix.starts_with("--"))
        {
            return format!("{prefix}{}", home.join(rest).display());
        }
    }
    arg.to_owned()
}

/// The `PATH` of a program found at `program`: the folders programs are
/// looked up in, and first the program's own when it is not one of them,
/// so that what it starts by name is found where it was found itself.
fn child_path(program: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        let mut dirs: Vec<String> = PROGRAM_DIRS.iter().map(|d| (*d).to_owned()).collect();
        // A folder with a colon cannot be named in a `PATH`.
        if let Some(own) = program.parent().and_then(Path::to_str)
            && !own.is_empty()
            && !own.contains(':')
            && !dirs.iter().any(|d| d == own)
        {
            dirs.insert(0, own.to_owned());
        }
        Some(dirs.join(":"))
    }
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let dirs = program
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .chain([root.join("System32"), root]);
        std::env::join_paths(dirs).ok()?.into_string().ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = program;
        None
    }
}

/// The argument vector for `flatpak-spawn --host`: the environment is
/// passed explicitly and cleared on the host side, the program runs in
/// `cwd` as the host has it (a folder missing there is an error there),
/// and it ends when `flatpak-spawn` does (`--watch-bus`), so that ending
/// `flatpak-spawn` at a timeout ends the program on the host too.
pub fn flatpak_argv(
    program: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Vec<String> {
    let mut v = vec![
        "--host".to_owned(),
        "--clear-env".to_owned(),
        "--watch-bus".to_owned(),
        format!("--directory={}", cwd.display()),
    ];
    for (k, val) in env {
        v.push(format!("--env={k}={val}"));
    }
    v.push(program.display().to_string());
    v.extend(args.iter().cloned());
    v
}

/// Why a program did not run to its end.
#[derive(Debug)]
enum RunError {
    /// The folder it was to run in is not there. It is never run in
    /// another one.
    Folder,
    /// It could not be started or waited for.
    Io(std::io::Error),
}

impl From<std::io::Error> for RunError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

fn run(
    program: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
    stdin: Vec<u8>,
    timeout: Duration,
    flatpak: bool,
) -> Result<Output, RunError> {
    use std::process::Stdio;
    if !flatpak && !cwd.is_dir() {
        return Err(RunError::Folder);
    }
    let mut c = if flatpak {
        let mut c = std::process::Command::new("flatpak-spawn");
        c.args(flatpak_argv(program, args, env, cwd));
        c
    } else {
        let mut c = std::process::Command::new(program);
        c.args(args).env_clear().envs(env).current_dir(cwd);
        c
    };
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP.
        c.creation_flags(0x0800_0000 | 0x0000_0200);
    }
    let mut child = c.spawn()?;
    let tree = Tree::of(&child);
    let mut input = child.stdin.take();
    // Not waited for: a descendant that keeps the pipe open and never
    // reads it must not hold the plugin's call.
    std::thread::spawn(move || {
        if let Some(i) = input.as_mut() {
            let _ = i.write_all(&stdin);
        }
        drop(input);
    });
    let capture = |r: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let kept = Arc::new(Mutex::new(Vec::new()));
        let sink = kept.clone();
        std::thread::spawn(move || {
            if let Some(mut r) = r {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match r.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut kept = crate::env::lock(&sink);
                            let room = MAX_OUTPUT.saturating_sub(kept.len());
                            kept.extend_from_slice(&buf[..n.min(room)]);
                        }
                    }
                }
            }
            drop(tx);
        });
        (rx, kept)
    };
    let out = capture(
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let err = capture(
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if start.elapsed() >= timeout {
            timed_out = true;
            tree.end(&mut child);
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // A descendant that kept the pipes open must not hold the plugin's
    // call forever; what was written by then is kept.
    let grace = Duration::from_secs(2);
    let taken = |(ended, kept): (std::sync::mpsc::Receiver<()>, Arc<Mutex<Vec<u8>>>)| {
        let _ = ended.recv_timeout(grace);
        std::mem::take(&mut *crate::env::lock(&kept))
    };
    let stdout = taken(out);
    let stderr = taken(err);
    let code = if timed_out {
        None
    } else {
        status.and_then(|s| s.code())
    };
    Ok(Output {
        code,
        stdout,
        stderr,
        timed_out,
    })
}

/// A started program with everything it starts: its process group on Unix
/// (it was started as the group's leader), a job object on Windows. The
/// job takes the program in just after it started; what the program had
/// already started by then is not in it (a few microseconds, before its
/// own first instructions as a rule).
struct Tree {
    #[cfg(windows)]
    job: Option<crate::service_windows::ProgramJob>,
}

impl Tree {
    #[cfg_attr(not(windows), allow(unused_variables))]
    fn of(child: &std::process::Child) -> Self {
        Self {
            #[cfg(windows)]
            job: crate::service_windows::ProgramJob::holding(child).ok(),
        }
    }

    /// Ends all of it.
    fn end(&self, child: &mut std::process::Child) {
        #[cfg(unix)]
        {
            if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.end();
        }
        let _ = child.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn broker_in(root: &Path, caps: &[&str]) -> Broker {
        let layout = Layout {
            data: root.join("app/data"),
            state: root.join("app/state"),
            cache: root.join("app/cache"),
            config: root.join("app/config"),
            bundled: None,
        };
        let caps = caps.iter().map(|c| Capability::parse(c).unwrap()).collect();
        let mut cfg = BrokerConfig::new(
            "dev.example.t",
            TrustLevel::Bundled,
            caps,
            &layout,
            Arc::new(MemoryAudit::default()),
        );
        cfg.home = root.join("home");
        Broker::new(cfg)
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("broker-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("home/.ssh")).unwrap();
        d
    }

    /// `net-connect.connect` through the broker's call: only the granted
    /// target, the socket passed as a file, every attempt audited.
    #[test]
    fn net_connect_passes_a_socket_for_the_granted_target_only() {
        use crabitty_plugin_rpc::remote::names::NET_CONNECT;
        let root = scratch("netconnect");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let grant = format!("net.connect:127.0.0.1:{port}");
        let b = broker_in(&root, &[&grant]);
        assert!(Broker::handles(NET_CONNECT));
        let ok = b.call(NET_CONNECT, &("127.0.0.1".to_owned(), port).to_bytes());
        #[cfg(unix)]
        {
            assert_eq!(
                ok.response,
                Response::Returned(Ok::<u32, WitError>(0).to_bytes())
            );
            assert!(ok.file.is_some());
        }
        // Windows passes no sockets in Phase 5: the granted target is
        // `unsupported` (remote-sessions spec 20), never a file.
        #[cfg(not(unix))]
        {
            assert!(ok.file.is_none());
            assert!(matches!(
                Result::<u32, WitError>::from_bytes(match &ok.response {
                    Response::Returned(v) => v,
                    r => panic!("{r:?}"),
                }),
                Ok(Err(WitError::Unsupported(_)))
            ));
        }
        let other = b.call(NET_CONNECT, &("127.0.0.1".to_owned(), port + 1).to_bytes());
        assert!(other.file.is_none());
        assert!(matches!(
            Result::<u32, WitError>::from_bytes(match &other.response {
                Response::Returned(v) => v,
                r => panic!("{r:?}"),
            }),
            Ok(Err(WitError::Denied(_)))
        ));
        // A component-tier grant table never gives it (service only), and
        // no grant at all is denied.
        let none = broker_in(&root, &[]);
        assert!(none.net_connect("127.0.0.1", port).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `fs.list-dir` lists only names an `fs.read` glob of that directory
    /// matches; other directories are denied.
    #[test]
    fn list_dir_names_only_what_the_grant_matches() {
        let root = scratch("list");
        std::fs::create_dir_all(root.join("home/.ssh/config.d")).unwrap();
        for n in ["a.conf", "b.conf", "notes.txt"] {
            std::fs::write(root.join("home/.ssh/config.d").join(n), "x").unwrap();
        }
        std::fs::write(root.join("home/.ssh/id_ed25519"), "k").unwrap();
        let b = broker_in(&root, &["fs.read:~/.ssh/config.d/*.conf,~/.ssh/config"]);
        assert_eq!(
            b.fs_list("~/.ssh/config.d"),
            Ok(vec!["a.conf".into(), "b.conf".into()])
        );
        // The directory of `~/.ssh/config`: only that name, never the key.
        std::fs::write(root.join("home/.ssh/config"), "c").unwrap();
        assert_eq!(b.fs_list("~/.ssh"), Ok(vec!["config".into()]));
        assert!(matches!(b.fs_list("~"), Err(WitError::Denied(_))));
        // An absolute directory outside every grant ("/etc" is not
        // absolute on Windows, so it would be refused as invalid instead).
        let outside = if cfg!(windows) { r"C:\Windows" } else { "/etc" };
        assert!(matches!(b.fs_list(outside), Err(WitError::Denied(_))));
        assert!(matches!(
            b.fs_list("~/.ssh/config.d/../.."),
            Err(WitError::Denied(_))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `fs.list-dir` sorts before it cuts. Broken (cut first, then
    /// sorted, as it was before), the answer would be whichever 4096 names
    /// the system happened to give first, not the first 4096 in order.
    #[test]
    fn list_dir_sorts_before_the_cap() {
        use crate::service_fs::MAX_LIST;
        let root = scratch("listcap");
        let d = root.join("home/many");
        std::fs::create_dir_all(&d).unwrap();
        for i in (0..MAX_LIST + 4).rev() {
            std::fs::write(d.join(format!("f{i:05}")), "").unwrap();
        }
        let b = broker_in(&root, &["fs.read:~/many/*"]);
        let got = b.fs_list("~/many").unwrap();
        assert_eq!(got.len(), MAX_LIST);
        assert_eq!(got[0], "f00000");
        assert_eq!(got[MAX_LIST - 1], format!("f{:05}", MAX_LIST - 1));
        assert!(got.windows(2).all(|w| w[0] < w[1]), "sorted");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn touch(path: &Path, body: &str, secs: u64) {
        std::fs::write(path, body).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    /// `fs2.list-dir-timed` gives each granted entry with its kind, size
    /// and time, newest first and by name among equal times. Broken, the
    /// order would be by name (the newest file of a folder would need a
    /// look at every file), a fact would be wrong, an entry the grant does
    /// not name would be listed, or another folder would be listed.
    #[test]
    fn list_dir_timed_gives_the_newest_first_with_their_facts() {
        use crabitty_plugin_rpc::procs::ListDirTimedResult;
        let root = scratch("timed");
        let d = root.join("home/t");
        std::fs::create_dir_all(d.join("sub.jsonl")).unwrap();
        touch(&d.join("old.jsonl"), "a", 1_000);
        touch(&d.join("new.jsonl"), "abc", 3_000);
        touch(&d.join("b-tie.jsonl"), "", 2_000);
        touch(&d.join("a-tie.jsonl"), "", 2_000);
        touch(&d.join("other.txt"), "", 9_000);
        let b = broker_in(&root, &["fs.read:~/t/*.jsonl"]);
        let got = b.fs_list_timed("~/t").unwrap();
        let names: Vec<&str> = got.iter().map(|e| e.name.as_str()).collect();
        // The folder was made now, after every time set above.
        assert_eq!(
            names,
            [
                "sub.jsonl",
                "new.jsonl",
                "a-tie.jsonl",
                "b-tie.jsonl",
                "old.jsonl"
            ]
        );
        assert!(got[0].is_folder);
        assert_eq!(
            got[1],
            DirEntry {
                name: "new.jsonl".into(),
                is_folder: false,
                size: 3,
                modified_ms: 3_000_000,
            }
        );
        assert!(matches!(b.fs_list_timed("~"), Err(WitError::Denied(_))));
        assert!(matches!(
            b.fs_list_timed("~/t/../.."),
            Err(WitError::Denied(_))
        ));
        // Through the call, as a plugin makes it.
        let r = b.call(
            names_1_5::FS2_LIST_DIR_TIMED,
            &("~/t".to_owned(),).to_bytes(),
        );
        let Response::Returned(v) = r.response else {
            panic!("failed")
        };
        assert_eq!(ListDirTimedResult::from_bytes(&v), Ok(Ok(got)));
        assert!(Broker::handles(names_1_5::FS2_LIST_DIR_TIMED));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The cap keeps the newest entries. Broken (cut before the sort),
    /// the newest files of a large folder could be missing.
    #[test]
    fn list_dir_timed_keeps_the_newest_when_it_cuts() {
        use crate::service_fs::MAX_LIST;
        let root = scratch("timedcap");
        let d = root.join("home/many");
        std::fs::create_dir_all(&d).unwrap();
        let n = MAX_LIST + 3;
        for i in 0..n {
            touch(&d.join(format!("f{i:05}")), "", 1_000 + i as u64);
        }
        let b = broker_in(&root, &["fs.read:~/many/f*"]);
        let got = b.fs_list_timed("~/many").unwrap();
        assert_eq!(got.len(), MAX_LIST);
        assert_eq!(got[0].name, format!("f{:05}", n - 1));
        assert_eq!(got[MAX_LIST - 1].name, "f00003");
        assert!(!got.iter().any(|e| e.name == "f00000"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Broken, a plugin without the grant, or asking about a program it
    /// did not declare, would learn what runs, or it could ask more often
    /// than 4 times a second.
    #[test]
    fn processes_list_needs_the_declared_names_and_keeps_to_its_rate() {
        use crabitty_plugin_rpc::procs::ListRunningResult;
        let root = scratch("procs");
        let denied = Err(WitError::Denied("processes.list".into()));
        let none = broker_in(&root, &[]);
        assert_eq!(none.processes_list(&[]), denied);
        assert_eq!(none.processes_list(&["claude".into()]), denied);
        // A grant of spawning is not a grant of listing.
        let spawn = broker_in(&root, &["process.spawn:ssh"]);
        assert_eq!(spawn.processes_list(&["ssh".into()]), denied);
        let b = broker_in(&root, &["processes.list:crabprobe-none-a,crabprobe-none-b"]);
        assert_eq!(b.processes_list(&["claude".into()]), denied);
        assert_eq!(
            b.processes_list(&["crabprobe-none-a".into(), "claude".into()]),
            denied
        );
        assert!(Broker::handles(names_1_5::PROCESSES_LIST_RUNNING));
        let r = b.call(
            names_1_5::PROCESSES_LIST_RUNNING,
            &(vec!["crabprobe-none-a".to_owned()],).to_bytes(),
        );
        let Response::Returned(v) = r.response else {
            panic!("failed")
        };
        assert_eq!(ListRunningResult::from_bytes(&v), Ok(Ok(Vec::new())));
        // The rest of this second's calls used up: the next one waits.
        for _ in 0..crate::service_procs::CALLS_PER_SECOND {
            let _ = b.procs_rate.lock().unwrap().allow();
        }
        assert_eq!(b.processes_list(&[]), Err(WitError::Limited));
        // A refused call never counts against the rate.
        assert_eq!(b.processes_list(&["ssh".into()]), denied);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Written to run unchanged on Linux, macOS and Windows. Broken, a
    /// running program with a declared name would not reach the plugin, or
    /// would reach it without its parent, chain or folder.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn processes_list_reports_a_running_program() {
        let me = std::process::id();
        let root = scratch("procsrun");
        let dir = root.join("home");
        let name = format!("crabprobe-broker-{me}");
        #[cfg(windows)]
        let (exe, args) = {
            let sys = std::env::var_os("SystemRoot")
                .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
            let to = dir.join(format!("{name}.exe"));
            std::fs::copy(sys.join(r"System32\PING.EXE"), &to).unwrap();
            (to, vec!["-n", "60", "127.0.0.1"])
        };
        #[cfg(not(windows))]
        let (exe, args) = {
            let to = dir.join(&name);
            std::fs::copy("/bin/sleep", &to).unwrap();
            (to, vec!["60"])
        };
        let mut child = std::process::Command::new(&exe)
            .args(&args)
            .current_dir(&dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let b = broker_in(&root, &[&format!("processes.list:{name}")]);
        let deadline = Instant::now() + Duration::from_secs(10);
        let found = loop {
            // Each look takes a token; wait for the next one as the rate
            // allows rather than failing.
            match b.processes_list(&[]) {
                Ok(list) => {
                    if let Some(p) = list.into_iter().find(|p| p.pid == pid) {
                        break Some(p);
                    }
                }
                Err(WitError::Limited) => {}
                Err(e) => panic!("{e}"),
            }
            if Instant::now() > deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(300));
        };
        let _ = child.kill();
        let _ = child.wait();
        let p = found.expect("the program is listed");
        assert_eq!(p.name, name);
        assert_eq!(p.parent, me);
        assert_eq!(p.ancestors.first(), Some(&me));
        let canon = |s: &Path| std::fs::canonicalize(s).unwrap();
        assert_eq!(
            p.cwd.as_deref().map(|c| canon(Path::new(c))),
            Some(canon(&dir))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `fs.replace-if` writes only over the expected contents; a missing
    /// parent that is exactly a grant's directory is created, nothing else.
    #[test]
    fn replace_if_and_parent_creation() {
        let root = scratch("cas");
        let b = broker_in(
            &root,
            &["fs.write:~/.ssh/config,~/.ssh/config.d/managed.conf,~/.ssh/a/*/x"],
        );
        let hex = |s: &[u8]| -> String {
            use sha2::Digest as _;
            sha2::Sha256::digest(s)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };
        // Must not exist yet: created.
        assert_eq!(b.fs_replace_if("~/.ssh/config", b"one", ""), Ok(true));
        // Wrong expectation: nothing written.
        assert_eq!(
            b.fs_replace_if("~/.ssh/config", b"two", &hex(b"zero")),
            Ok(false)
        );
        assert_eq!(b.fs_replace_if("~/.ssh/config", b"two", ""), Ok(false));
        assert_eq!(
            std::fs::read(root.join("home/.ssh/config")).unwrap(),
            b"one"
        );
        assert_eq!(
            b.fs_replace_if("~/.ssh/config", b"two", &hex(b"one")),
            Ok(true)
        );
        assert_eq!(
            std::fs::read(root.join("home/.ssh/config")).unwrap(),
            b"two"
        );
        assert!(matches!(
            b.fs_replace_if("~/.ssh/config", b"x", "ABC"),
            Err(WitError::Invalid(_))
        ));
        // The managed file's directory is created (0700), once.
        assert_eq!(b.fs_replace("~/.ssh/config.d/managed.conf", b"m"), Ok(()));
        let made = root.join("home/.ssh/config.d");
        assert!(made.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&made).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        // A directory with a wildcard, or two levels, is never created.
        assert!(b.fs_replace("~/.ssh/a/b/x", b"m").is_err());
        assert!(!root.join("home/.ssh/a").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn checked_paths_get_the_home_directory() {
        let home = Path::new("/home/u");
        let checked = ["~/.ssh/k".to_owned(), "/abs/x".to_owned()];
        let e = |a: &str| expand_checked_home(a, &checked, home);
        // The home directory joined with the rest as the platform joins it
        // ("/home/u\.ssh/k" on Windows, which accepts both separators).
        let k = home.join(".ssh/k").display().to_string();
        assert_eq!(e("~/.ssh/k"), k);
        assert_eq!(e("-f~/.ssh/k"), format!("-f{k}"));
        assert_eq!(e("IdentityFile=~/.ssh/k"), format!("IdentityFile={k}"));
        // Not a checked path, or not in a path position: as written.
        assert_eq!(e("~/.ssh/other"), "~/.ssh/other");
        assert_eq!(e("web~/.ssh/k"), "web~/.ssh/k");
        assert_eq!(e("--~/.ssh/k"), "--~/.ssh/k");
        assert_eq!(e("/abs/x"), "/abs/x");
    }

    /// Broken, `git` would become a program any plugin may run with
    /// arguments of its own choosing.
    #[test]
    fn git_is_no_program_of_process_run() {
        let root = scratch("git");
        let b = broker_in(&root, &["process.spawn:git"]);
        assert!(!service_argv::PROGRAMS.contains(&"git"));
        assert!(matches!(
            b.prepare(&Command {
                program: "git".into(),
                args: vec!["--version".into()],
                ..Command::default()
            }),
            Err(WitError::Unsupported(_))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Broken, a program found in an added folder would not find what lies
    /// beside it, or the usual folders would change their order.
    #[test]
    fn the_childs_path_names_the_programs_folder() {
        #[cfg(unix)]
        {
            let usual = PROGRAM_DIRS.join(":");
            for d in PROGRAM_DIRS {
                let p = Path::new(d).join("ssh");
                assert_eq!(child_path(&p).as_deref(), Some(usual.as_str()));
            }
            assert_eq!(
                child_path(Path::new("/opt/x/bin/ssh")),
                Some(format!("/opt/x/bin:{usual}"))
            );
            assert_eq!(child_path(Path::new("/opt/a:b/ssh")), Some(usual));
        }
        #[cfg(windows)]
        {
            let p = child_path(Path::new(r"C:\Tools\ssh.exe")).unwrap();
            assert!(p.starts_with(r"C:\Tools;"), "{p}");
            assert!(p.to_ascii_lowercase().contains("system32"), "{p}");
        }
    }

    #[test]
    fn flatpak_wrapping() {
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), "/home/u".to_owned());
        assert_eq!(
            flatpak_argv(
                Path::new("/usr/bin/ssh"),
                &["-G".into()],
                &env,
                Path::new("/home/u")
            ),
            [
                "--host",
                "--clear-env",
                "--watch-bus",
                "--directory=/home/u",
                "--env=HOME=/home/u",
                "/usr/bin/ssh",
                "-G"
            ]
        );
    }
}
