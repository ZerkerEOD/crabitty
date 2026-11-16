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
//! - **`fs`**: [`crate::service_fs`].
//! - **`process.run`**: the program is resolved by basename in fixed system
//!   directories (never a plugin's `PATH`), its arguments checked by
//!   [`crate::service_argv`], the environment built by the host (a short
//!   allow-list from the plugin; `SSH_ASKPASS` and
//!   `SSH_ASKPASS_REQUIRE=force` per ADR 0105; the agent socket only with
//!   `agent.sock`), no terminal (pipes; its own process group), capped
//!   output and time. Inside Flatpak the program runs on the host through
//!   `flatpak-spawn --host`.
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

use hermitty_plugin_api::{Capability, GrantMode, PluginKind, TrustLevel};
use hermitty_plugin_package::store::Layout;
use hermitty_plugin_rpc::api::{
    Command, FsOpenArgs, FsReplaceArgs, FsStatArgs, OpenMode, Output, ProcessRunArgs, WitError,
    names,
};
use hermitty_plugin_rpc::call::Response;
use hermitty_plugin_rpc::value::Value;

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
/// (`hermitty_plugin_package::grants::CapabilityLog`, through the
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
        let home = env("HOME")
            .or_else(|| env("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/nonexistent"));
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
                .map(|d| PathBuf::from(d).join(hermitty_brand::DIR_NAME)),
            askpass: None,
            askpass_ui: None,
            agent_socket: env("SSH_AUTH_SOCK").map(PathBuf::from),
            inherit_env,
            flatpak: Path::new("/.flatpak-info").exists(),
            audit,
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
            names::FS_OPEN | names::FS_STAT | names::FS_REPLACE | names::PROCESS_RUN
        )
    }

    /// Runs one brokered call from its encoded arguments.
    pub fn call(&self, name: &str, args: &[u8]) -> Brokered {
        let bad = |e: hermitty_plugin_rpc::value::ValueError| Brokered {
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
            names::PROCESS_RUN => match ProcessRunArgs::from_bytes(args) {
                Ok((cmd,)) => Brokered::value(&self.process_run(cmd)),
                Err(e) => bad(e),
            },
            other => Brokered {
                response: Response::Failed(format!("unknown function {other}")),
                file: None,
            },
        }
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
        let cap = if write { "fs.write" } else { "fs.read" };
        let r = self.fs.resolve(raw, &self.globs(write), create, cap);
        let target = r
            .as_ref()
            .map_or_else(|_| raw.to_owned(), |p| p.display().to_string());
        self.audit(cap, &target, r.is_ok());
        r
    }

    /// `fs.open`.
    pub fn fs_open(&self, path: &str, mode: OpenMode) -> Result<File, WitError> {
        let write = mode != OpenMode::Read;
        let canonical = self.resolve(path, write, write)?;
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
        let canonical = self.resolve(path, true, true)?;
        service_fs::replace(&canonical, contents).map_err(|e| service_fs::io_error(&e))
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

    /// The environment of a spawned program.
    pub fn environment(&self, cmd: &Command) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        #[cfg(unix)]
        env.insert("PATH".to_owned(), PROGRAM_DIRS.join(":"));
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
                    format!(r"\\.\pipe\{}-no-agent", hermitty_brand::DIR_NAME),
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
        let mut env = self.environment(&cmd);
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
        r.map_err(|e| WitError::Other(format!("could not run {}: {:?}", cmd.program, e.kind())))
    }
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

/// The argument vector for `flatpak-spawn --host`: the environment is
/// passed explicitly and cleared on the host side.
pub fn flatpak_argv(
    program: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut v = vec!["--host".to_owned(), "--clear-env".to_owned()];
    for (k, val) in env {
        v.push(format!("--env={k}={val}"));
    }
    v.push(program.display().to_string());
    v.extend(args.iter().cloned());
    v
}

fn run(
    program: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
    stdin: Vec<u8>,
    timeout: Duration,
    flatpak: bool,
) -> std::io::Result<Output> {
    use std::process::Stdio;
    let mut c = if flatpak {
        let mut c = std::process::Command::new("flatpak-spawn");
        c.args(flatpak_argv(program, args, env));
        c
    } else {
        let mut c = std::process::Command::new(program);
        c.args(args).env_clear().envs(env);
        c
    };
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if cwd.is_dir() {
        c.current_dir(cwd);
    }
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
    let mut input = child.stdin.take();
    let feeder = std::thread::spawn(move || {
        if let Some(i) = input.as_mut() {
            let _ = i.write_all(&stdin);
        }
        drop(input);
    });
    let capture = |r: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            if let Some(mut r) = r {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match r.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let room = MAX_OUTPUT.saturating_sub(kept.len());
                            kept.extend_from_slice(&buf[..n.min(room)]);
                        }
                    }
                }
            }
            let _ = tx.send(kept);
        });
        rx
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
            kill_tree(&mut child);
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = feeder.join();
    // A descendant that kept the pipes open must not hold the plugin's
    // call forever.
    let grace = Duration::from_secs(2);
    let stdout = out.recv_timeout(grace).unwrap_or_default();
    let stderr = err.recv_timeout(grace).unwrap_or_default();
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

fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_paths_get_the_home_directory() {
        let home = Path::new("/home/u");
        let checked = ["~/.ssh/k".to_owned(), "/abs/x".to_owned()];
        let e = |a: &str| expand_checked_home(a, &checked, home);
        assert_eq!(e("~/.ssh/k"), "/home/u/.ssh/k");
        assert_eq!(
            e("-f~/.ssh/k"),
            "/home/u/.ssh/k".replace("/home", "-f/home")
        );
        assert_eq!(e("IdentityFile=~/.ssh/k"), "IdentityFile=/home/u/.ssh/k");
        // Not a checked path, or not in a path position: as written.
        assert_eq!(e("~/.ssh/other"), "~/.ssh/other");
        assert_eq!(e("web~/.ssh/k"), "web~/.ssh/k");
        assert_eq!(e("--~/.ssh/k"), "--~/.ssh/k");
        assert_eq!(e("/abs/x"), "/abs/x");
    }

    #[test]
    fn flatpak_wrapping() {
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), "/home/u".to_owned());
        assert_eq!(
            flatpak_argv(Path::new("/usr/bin/ssh"), &["-G".into()], &env),
            [
                "--host",
                "--clear-env",
                "--env=HOME=/home/u",
                "/usr/bin/ssh",
                "-G"
            ]
        );
    }
}
