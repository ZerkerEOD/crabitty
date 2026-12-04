//! Service-tier plugins (spec 8; ADR 0114 and its amendments): the
//! supervisor that launches a plugin through the platform's sandbox,
//! speaks the RPC of `crates/plugin-rpc`, hands brokered calls to
//! [`crate::service_broker`], pings, and stops or kills it.
//!
//! One process per plugin. Per running plugin the supervisor owns three
//! threads: the **supervisor thread** (spawns the process, so on Linux the
//! parent-death signal is tied to a thread that lives exactly as long as
//! the plugin; then pings every [`PING_INTERVAL`] and kills a plugin that
//! does not answer within [`PING_DEADLINE`]), the **reader** (frames,
//! control messages, responses, plugin calls) and one **log** thread for
//! the plugin's standard output and error (bounded, [`LOG_LINES`] lines).
//! Plugin calls run on short-lived broker threads, at most
//! `MAX_OPEN_CHANNELS` at once (the protocol's limit).
//!
//! Crash policy: a dead or misbehaving plugin is a
//! [`Failure::Service`](crate::activation::Failure); [`ServiceSlot`] counts
//! failures with the same [`Lifecycle`](crate::activation::Lifecycle) as
//! components (3 within 5 minutes suspend it for the session) and starts
//! it again on the next use otherwise.
//!
//! No orphans: Linux, `PR_SET_PDEATHSIG` in the launcher (and the plugin
//! cannot create processes); macOS, a watcher process the launcher forks
//! before the box closes, which kills the plugin when this process ends
//! (the sandbox keeps the plugin from creating processes or signalling
//! the watcher); Windows, a job object with kill-on-close whose only
//! handle the GUI holds.
//!
//! Memory: Linux's launcher sets `RLIMIT_DATA`; Windows's job object has a
//! process memory limit; macOS enforces neither for mapped memory, so on
//! macOS a fourth thread reads the plugin's footprint every
//! [`MEMORY_CHECK`] and stops a plugin over its limit.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_plugin_rpc::api::{ActionContext, Activation, GuestResult, names};
use crabitty_plugin_rpc::call::{
    Assembled, Assembler, ChannelIds, MAX_OPEN_CHANNELS, Response, Side, frames, parse_request,
    request_payload,
};
use crabitty_plugin_rpc::client::control_frame;
use crabitty_plugin_rpc::conn::{ConnError, ConnReader, ConnWriter};
use crabitty_plugin_rpc::value::Value;
use crabitty_plugin_rpc::{Control, Frame, PROTOCOL_VERSION, ProtocolError, flags};

use crate::activation::{Failure, Lifecycle};
use crate::pluginlog::PluginLog;
use crate::service_broker::Broker;

/// Ping interval on the control channel.
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
/// A plugin that does not answer a ping within this is killed.
pub const PING_DEADLINE: Duration = Duration::from_secs(2);
/// Grace period between `Shutdown` and kill.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// The plugin must answer the hello within this.
pub const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);
/// Memory limit of a service process: the job object's process memory
/// limit on Windows, `RLIMIT_DATA` on Linux (which counts the heap and
/// private mappings; `RLIMIT_AS` would also count the address space Go
/// and glibc reserve without using).
pub const SERVICE_MEMORY: u64 = 256 << 20;
/// Lines kept from a plugin's standard output and error.
pub const LOG_LINES: usize = 1000;
/// Longest kept line.
pub const LOG_LINE: usize = 4096;
/// Default deadline of a host-to-plugin call.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the supervisor reads a plugin's memory footprint on macOS,
/// where no limit of the kernel holds a process to [`SERVICE_MEMORY`].
pub const MEMORY_CHECK: Duration = Duration::from_millis(250);

/// What the OS sandbox can do on this machine (probed once, after the
/// first frame, cached for the session).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SandboxSupport {
    /// Linux: Landlock at this ABI, seccomp available.
    Linux {
        /// Landlock ABI (0 = none).
        landlock_abi: u32,
        /// Seccomp filters can be installed.
        seccomp: bool,
    },
    /// Windows: AppContainer (with LPAC when `true`) and job objects.
    Windows {
        /// LPAC usable.
        lpac: bool,
    },
    /// macOS: the system sandbox (`sandbox_init` with a profile).
    Macos {
        /// The launcher could apply a profile.
        seatbelt: bool,
    },
    /// Not probed yet, or an unsupported platform.
    Unknown,
}

impl SandboxSupport {
    /// Whether an untrusted service plugin may run (spec 8.4): Linux needs
    /// Landlock ABI ≥ 1 and seccomp; Windows needs AppContainer; macOS its
    /// sandbox (which every plugin needs there, see the launcher).
    pub fn allows_untrusted(&self) -> bool {
        match self {
            Self::Linux {
                landlock_abi,
                seccomp,
            } => *landlock_abi >= 1 && *seccomp,
            Self::Windows { .. } => true,
            Self::Macos { seatbelt } => *seatbelt,
            Self::Unknown => false,
        }
    }

    /// Probes the running system without running anything: on Linux,
    /// Landlock listed among the active security modules (reported as ABI
    /// 1, a lower bound; [`Self::probe_launcher`] reads the exact ABI) and
    /// seccomp in the process status; on Windows, AppContainer is part of
    /// every supported version (LPAC stays off until tested, spec 8.2).
    /// When the module list cannot be read (securityfs is not mounted or
    /// not readable in containers, Flatpak and similar sandboxes) Landlock
    /// counts as absent here; [`Self::probe_files`] tells that case apart.
    pub fn probe() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::probe_files().unwrap_or_else(|| Self::Linux {
                landlock_abi: 0,
                seccomp: read_status().is_some_and(|s| seccomp_in_status(&s)),
            })
        }
        #[cfg(windows)]
        {
            Self::Windows { lpac: false }
        }
        // Every macOS this runs on (13 and newer) has the sandbox; the
        // launcher applies it or refuses to run the plugin.
        #[cfg(target_os = "macos")]
        {
            Self::Macos { seatbelt: true }
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        {
            Self::Unknown
        }
    }

    /// As [`Self::probe`], but `None` when the files cannot decide: on
    /// Linux, when `/sys/kernel/security/lsm` cannot be read. Only the
    /// kernel can answer then ([`Self::probe_launcher`] asks it through
    /// the launcher's `landlock_create_ruleset` version query).
    pub fn probe_files() -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            let lsm = std::fs::read_to_string("/sys/kernel/security/lsm").ok();
            linux_from_files(lsm.as_deref(), read_status().as_deref())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Some(Self::probe())
        }
    }

    /// Whether an untrusted service plugin may start, as decided before
    /// it starts (spec 8.4): from the files when they decide, otherwise
    /// from the launcher's kernel query. The launcher's
    /// `--require-landlock` exit stays the final check either way.
    pub fn probe_for_launch(launcher: &std::path::Path) -> Self {
        Self::probe_files().unwrap_or_else(|| Self::probe_launcher(launcher))
    }

    /// Linux: asks the launcher (`<tool> sandbox-exec --probe`) for the
    /// exact Landlock ABI. Elsewhere the same as [`Self::probe`].
    pub fn probe_launcher(launcher: &std::path::Path) -> Self {
        #[cfg(target_os = "linux")]
        {
            let out = std::process::Command::new(launcher)
                .args(["sandbox-exec", "--probe"])
                .env_clear()
                .stdin(std::process::Stdio::null())
                .output();
            let Ok(out) = out else {
                return Self::probe();
            };
            let text = String::from_utf8_lossy(&out.stdout);
            let field = |k: &str| {
                text.split_whitespace()
                    .find_map(|w| w.strip_prefix(k)?.strip_prefix('='))
                    .and_then(|v| v.parse::<u32>().ok())
            };
            match (field("landlock-effective"), field("seccomp")) {
                (Some(abi), Some(s)) => Self::Linux {
                    landlock_abi: abi,
                    seccomp: s == 1,
                },
                _ => Self::probe(),
            }
        }
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new(launcher)
                .args(["sandbox-exec", "--probe"])
                .env_clear()
                .stdin(std::process::Stdio::null())
                .output();
            match out {
                Ok(o) => Self::Macos {
                    seatbelt: String::from_utf8_lossy(&o.stdout).trim() == "seatbelt=1",
                },
                Err(_) => Self::probe(),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = launcher;
            Self::probe()
        }
    }
}

/// How one service plugin is launched (spec 8.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchPlan {
    /// The plugin's executable (inside its install directory).
    pub program: PathBuf,
    /// Read and execute: its install directory (and system library paths
    /// on Linux).
    pub read_exec: Vec<PathBuf>,
    /// Read and write: its private data directory.
    pub read_write: Vec<PathBuf>,
    /// Memory limit in bytes.
    pub memory: u64,
    /// Network denied entirely (always true in v1: networking is brokered).
    pub deny_network: bool,
    /// The plugin's id (logs; the Windows AppContainer profile name).
    pub plugin_id: String,
    /// Linux: the plugin tool, whose `sandbox-exec` subcommand is the
    /// launcher.
    pub launcher: PathBuf,
    /// The plugin is untrusted: refuse to run it without a strong sandbox
    /// (Landlock on Linux, AppContainer on Windows; spec 8.4).
    pub require_strong_sandbox: bool,
    /// Windows: use a less privileged AppContainer (LPAC).
    pub lpac: bool,
}

impl Default for LaunchPlan {
    fn default() -> Self {
        Self {
            program: PathBuf::new(),
            read_exec: Vec::new(),
            read_write: Vec::new(),
            memory: SERVICE_MEMORY,
            deny_network: true,
            plugin_id: String::new(),
            launcher: PathBuf::new(),
            require_strong_sandbox: true,
            lpac: false,
        }
    }
}

/// Why a service plugin did not start.
#[derive(Debug)]
pub enum ServiceError {
    /// The sandbox is weaker than the trust level requires.
    SandboxUnavailable,
    /// Spawning failed.
    Spawn(std::io::Error),
    /// The handshake failed.
    Protocol(crabitty_plugin_rpc::ProtocolError),
    /// Not implemented on this platform.
    NotImplemented,
    /// Failed too often; suspended for the session (spec 4.7).
    Suspended,
    /// The process ended before or during the handshake (its log tail).
    Exited(String),
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SandboxUnavailable => {
                f.write_str("the OS sandbox this plugin needs is not available")
            }
            Self::Spawn(e) => write!(f, "could not start: {e}"),
            Self::Protocol(e) => write!(f, "handshake failed: {e}"),
            Self::NotImplemented => {
                f.write_str("service plugins are not supported on this platform")
            }
            Self::Suspended => f.write_str("stopped after repeated failures"),
            Self::Exited(m) => write!(f, "exited during start-up: {m}"),
        }
    }
}

impl std::error::Error for ServiceError {}

/// A running service plugin.
pub trait ServiceProcess: Send {
    /// Sends `Shutdown`, waits [`SHUTDOWN_GRACE`], then kills.
    fn stop(&mut self);
    /// Whether the process is alive and answering pings.
    fn alive(&self) -> bool;
}

/// The bounded log of a plugin's standard output and error (spec 4.7:
/// the last 1000 lines). When the host runs the plugin, every line is
/// also written to the plugin's own log ([`PluginLog`]), so the plugin
/// page shows a service's output like a component's.
#[derive(Debug, Default)]
pub struct ServiceLog {
    lines: Mutex<VecDeque<String>>,
    mirror: Option<Arc<PluginLog>>,
}

impl ServiceLog {
    /// A log that also writes every line to `log`.
    pub fn mirrored(log: Arc<PluginLog>) -> Self {
        Self {
            lines: Mutex::default(),
            mirror: Some(log),
        }
    }

    /// Appends a line (cut to [`LOG_LINE`] bytes, control characters
    /// replaced).
    pub fn push(&self, line: &str) {
        let mut s: String = line
            .chars()
            .map(|c| {
                if c.is_control() && c != '\t' {
                    '\u{fffd}'
                } else {
                    c
                }
            })
            .collect();
        if s.len() > LOG_LINE {
            let mut cut = LOG_LINE;
            while !s.is_char_boundary(cut) {
                cut -= 1;
            }
            s.truncate(cut);
        }
        if let Some(m) = &self.mirror {
            match s.strip_prefix("supervisor: ") {
                Some(note) => m.host(note),
                None => m.write("output", &s),
            }
        }
        if let Ok(mut q) = self.lines.lock() {
            if q.len() >= LOG_LINES {
                q.pop_front();
            }
            q.push_back(s);
        }
    }

    /// The kept lines, oldest first.
    pub fn lines(&self) -> Vec<String> {
        self.lines
            .lock()
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The last `n` lines joined (error messages).
    pub fn tail(&self, n: usize) -> String {
        let l = self.lines();
        l[l.len().saturating_sub(n)..].join(" | ")
    }
}

/// Calls of the `plugin` world's other interfaces (log, ui, terminal, ...),
/// which the component host implements; the supervisor forwards them.
pub trait HostCalls: Send + Sync {
    /// Runs `name` for `plugin`; `None` when the function is unknown.
    fn call(&self, plugin: &str, name: &str, args: &[u8]) -> Option<Response>;
}

/// Supervision timing (spec 4.6 values by default; tests shorten them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// [`PING_INTERVAL`].
    pub ping_interval: Duration,
    /// [`PING_DEADLINE`].
    pub ping_deadline: Duration,
    /// [`SHUTDOWN_GRACE`].
    pub shutdown_grace: Duration,
    /// [`HANDSHAKE_DEADLINE`].
    pub handshake: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            ping_interval: PING_INTERVAL,
            ping_deadline: PING_DEADLINE,
            shutdown_grace: SHUTDOWN_GRACE,
            handshake: HANDSHAKE_DEADLINE,
        }
    }
}

/// Everything a supervisor needs besides the plan.
#[derive(Clone)]
pub struct ServiceContext {
    /// Brokered `fs` and `process` calls; without one they fail.
    pub broker: Option<Arc<Broker>>,
    /// The other `plugin` world calls.
    pub host_calls: Option<Arc<dyn HostCalls>>,
    /// The plugin's log.
    pub log: Arc<ServiceLog>,
    /// Timing.
    pub timing: Timing,
    /// Called once when the plugin fails (not on a requested stop).
    pub on_failure: Option<Arc<dyn Fn(Failure) + Send + Sync>>,
}

impl std::fmt::Debug for ServiceContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceContext")
            .field("broker", &self.broker)
            .field("timing", &self.timing)
            .finish_non_exhaustive()
    }
}

impl Default for ServiceContext {
    fn default() -> Self {
        Self {
            broker: None,
            host_calls: None,
            log: Arc::new(ServiceLog::default()),
            timing: Timing::default(),
            on_failure: None,
        }
    }
}

/// The platform half of a running process.
pub(crate) trait Child: Send {
    /// Kills it (and, on Windows, its job).
    fn kill(&mut self);
    /// Its exit, if it has exited (a description).
    fn try_wait(&mut self) -> Option<ExitInfo>;
    /// Process id.
    fn id(&self) -> u32;
    /// Makes `file` available to the plugin; returns the number the
    /// `fs.open` result carries (Windows: the duplicated handle; Unix: 0,
    /// the descriptor travels with the frame).
    fn pass_handle(&self, file: &std::fs::File) -> std::io::Result<u32>;
}

/// How a process ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitInfo {
    /// Exit code, if it exited normally.
    pub code: Option<i32>,
    /// Human-readable.
    pub text: String,
}

/// What a platform spawner returns.
pub(crate) struct Spawned {
    pub child: Box<dyn Child>,
    pub reader: ConnReader,
    pub writer: ConnWriter,
    /// Standard output and error, merged or not.
    pub logs: Vec<Box<dyn std::io::Read + Send>>,
}

/// Why a host-to-plugin call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The plugin is not running.
    Dead,
    /// No response within the deadline (the call was reset).
    Timeout,
    /// The plugin could not run it (its message).
    Failed(String),
    /// The response did not decode.
    Malformed(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dead => f.write_str("the plugin is not running"),
            Self::Timeout => f.write_str("the plugin did not answer in time"),
            Self::Failed(m) => write!(f, "the plugin could not run the call: {m}"),
            Self::Malformed(m) => write!(f, "malformed response: {m}"),
        }
    }
}

impl std::error::Error for CallError {}

#[derive(Default)]
struct State {
    alive: bool,
    stopping: bool,
    failure: Option<Failure>,
    exit: Option<ExitInfo>,
    pongs: u64,
    pending: HashMap<u32, Option<Response>>,
}

struct Shared {
    plugin: String,
    writer: Mutex<ConnWriter>,
    child: Mutex<Box<dyn Child>>,
    state: Mutex<State>,
    cond: Condvar,
    ids: Mutex<ChannelIds>,
    ctx: ServiceContext,
    calls_in_flight: std::sync::atomic::AtomicUsize,
}

impl Shared {
    fn send(&self, f: &Frame) -> Result<(), ConnError> {
        self.writer.lock().map_err(|_| ConnError::Closed)?.send(f)
    }

    /// Records a failure (first one wins) and kills the process.
    fn fail(&self, f: Failure) {
        let report = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            let first = st.failure.is_none() && !st.stopping;
            if first {
                st.failure = Some(f.clone());
            }
            st.alive = false;
            self.cond.notify_all();
            first
        };
        self.kill();
        if report {
            self.ctx.log.push(&format!("supervisor: {}", f.message()));
            if let Some(cb) = &self.ctx.on_failure {
                cb(f);
            }
        }
    }

    fn kill(&self) {
        if let Ok(mut c) = self.child.lock() {
            c.kill();
        }
    }

    /// Waits up to `d` for the process to exit.
    fn wait_exit(&self, d: Duration) -> Option<ExitInfo> {
        let end = Instant::now() + d;
        loop {
            if let Ok(mut c) = self.child.lock()
                && let Some(e) = c.try_wait()
            {
                if let Ok(mut st) = self.state.lock() {
                    st.exit = Some(e.clone());
                }
                return Some(e);
            }
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A running service plugin.
pub struct ServiceHandle {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
    sdk: String,
}

impl std::fmt::Debug for ServiceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceHandle")
            .field("plugin", &self.shared.plugin)
            .field("sdk", &self.sdk)
            .finish_non_exhaustive()
    }
}

fn nonce() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    static N: AtomicU64 = AtomicU64::new(0);
    // RandomState is seeded from the OS once per process; the nonce only
    // binds the reply to this hello, it is not a secret.
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(N.fetch_add(1, Ordering::Relaxed));
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    h.finish()
}

/// Starts a service plugin with no broker (brokered calls fail) and the
/// default timing. Prefer [`launch_with`].
pub fn launch(
    plan: &LaunchPlan,
    granted: &[String],
) -> Result<Box<dyn ServiceProcess>, ServiceError> {
    Ok(Box::new(launch_with(
        plan,
        granted,
        ServiceContext::default(),
    )?))
}

/// `/proc/self/status`, if readable.
#[cfg(target_os = "linux")]
fn read_status() -> Option<String> {
    std::fs::read_to_string("/proc/self/status").ok()
}

/// Whether the process status names seccomp support (`Seccomp:` exists
/// when the kernel has `CONFIG_SECCOMP`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn seccomp_in_status(status: &str) -> bool {
    status.lines().any(|l| l.starts_with("Seccomp:"))
}

/// The Linux decision from the security module list and the process
/// status; `None` when the list could not be read (only the kernel can
/// tell then).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_from_files(lsm: Option<&str>, status: Option<&str>) -> Option<SandboxSupport> {
    let landlock = lsm?.trim().split(',').any(|m| m == "landlock");
    Some(SandboxSupport::Linux {
        landlock_abi: u32::from(landlock),
        seccomp: status.is_some_and(seccomp_in_status),
    })
}

/// Starts a service plugin: spawns it in the sandbox on a dedicated
/// supervisor thread, performs the handshake (protocol, API version,
/// granted capabilities, nonce) and starts pinging.
pub fn launch_with(
    plan: &LaunchPlan,
    granted: &[String],
    ctx: ServiceContext,
) -> Result<ServiceHandle, ServiceError> {
    if plan.require_strong_sandbox
        && cfg!(target_os = "linux")
        && !SandboxSupport::probe_for_launch(&plan.launcher).allows_untrusted()
    {
        return Err(ServiceError::SandboxUnavailable);
    }
    let (spawned_tx, spawned_rx) = mpsc::channel();
    let (shared_tx, shared_rx) = mpsc::channel::<Option<Arc<Shared>>>();
    let plan2 = plan.clone();
    let timing = ctx.timing;
    let name = format!("service {}", plan.plugin_id);
    // The supervisor thread spawns the process and lives until it is gone.
    let supervisor = std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            match platform_spawn(&plan2) {
                Ok(s) => {
                    let _ = spawned_tx.send(Ok(s));
                }
                Err(e) => {
                    let _ = spawned_tx.send(Err(e));
                    return;
                }
            }
            if let Ok(Some(shared)) = shared_rx.recv() {
                supervise(&shared, timing);
            }
        })
        .map_err(ServiceError::Spawn)?;
    let spawned = match spawned_rx.recv() {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let _ = supervisor.join();
            return Err(e);
        }
        Err(_) => {
            let _ = supervisor.join();
            return Err(ServiceError::NotImplemented);
        }
    };
    let Spawned {
        child,
        reader,
        writer,
        logs,
    } = spawned;
    let shared = Arc::new(Shared {
        plugin: plan.plugin_id.clone(),
        writer: Mutex::new(writer),
        child: Mutex::new(child),
        state: Mutex::new(State {
            alive: true,
            ..State::default()
        }),
        cond: Condvar::new(),
        ids: Mutex::new(ChannelIds::new(Side::Host)),
        ctx,
        calls_in_flight: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut threads = Vec::new();
    for (i, l) in logs.into_iter().enumerate() {
        let log = shared.ctx.log.clone();
        if let Ok(t) = std::thread::Builder::new()
            .name(format!("service log {i}"))
            .spawn(move || read_log(l, &log))
        {
            threads.push(t);
        }
    }

    // Handshake: the reader thread hands over the first control message.
    let (first_tx, first_rx) = mpsc::channel();
    {
        let s = shared.clone();
        match std::thread::Builder::new()
            .name("service reader".into())
            .spawn(move || reader_loop(&s, reader, first_tx))
        {
            Ok(t) => threads.push(t),
            Err(e) => {
                shared.kill();
                let _ = shared_tx.send(None);
                return Err(ServiceError::Spawn(e));
            }
        }
    }
    let n = nonce();
    let hello = Control::Hello {
        protocol: PROTOCOL_VERSION,
        api: crabitty_plugin_api::API_VERSION.to_owned(),
        granted: granted.to_vec(),
        nonce: n,
    };
    let result = shared
        .send(&control_frame(&hello))
        .map_err(|e| ServiceError::Exited(e.to_string()))
        .and_then(|()| match first_rx.recv_timeout(timing.handshake) {
            Ok(Ok(ready)) => crabitty_plugin_rpc::check_ready(n, &ready, |api| {
                crabitty_plugin_api::ApiRange::parse(api)
                    .is_ok_and(|r| r.accepts(&crabitty_plugin_api::version::host_api()))
            })
            .map(|()| match ready {
                Control::Ready { sdk, .. } => sdk,
                _ => String::new(),
            })
            .map_err(ServiceError::Protocol),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(ServiceError::Protocol(ProtocolError::BadControl(
                "no answer to the hello in time",
            ))),
        });
    match result {
        Ok(sdk) => {
            let _ = shared_tx.send(Some(shared.clone()));
            threads.push(supervisor);
            #[cfg(target_os = "macos")]
            {
                let s = shared.clone();
                let limit = plan.memory;
                if let Ok(t) = std::thread::Builder::new()
                    .name("service memory".into())
                    .spawn(move || watch_memory(&s, limit))
                {
                    threads.push(t);
                }
            }
            shared
                .ctx
                .log
                .push(&format!("supervisor: started, sdk {sdk}"));
            Ok(ServiceHandle {
                shared,
                threads,
                sdk,
            })
        }
        Err(e) => {
            if let Ok(mut st) = shared.state.lock() {
                st.stopping = true;
            }
            shared.kill();
            let exit = shared.wait_exit(Duration::from_secs(2));
            let _ = shared_tx.send(None);
            let _ = supervisor.join();
            for t in threads {
                let _ = t.join();
            }
            if exit.as_ref().and_then(|x| x.code) == Some(i32::from(SANDBOX_EXIT)) {
                return Err(ServiceError::SandboxUnavailable);
            }
            Err(match e {
                // The last lines of its output and how it ended (a loader
                // failure prints nothing, so the status is all there is).
                ServiceError::Exited(_) => ServiceError::Exited(match exit {
                    Some(x) => format!("{} ({})", shared.ctx.log.tail(5), x.text),
                    None => shared.ctx.log.tail(5),
                }),
                other => other,
            })
        }
    }
}

/// The launcher's "sandbox unavailable" status (`sandbox-exec`).
pub const SANDBOX_EXIT: u8 = 78;

fn platform_spawn(plan: &LaunchPlan) -> Result<Spawned, ServiceError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::service_unix::spawn(plan)
    }
    #[cfg(windows)]
    {
        crate::service_windows::spawn(plan)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = plan;
        Err(ServiceError::NotImplemented)
    }
}

/// Reads of a plugin's footprint that may fail in a row before the
/// plugin is stopped ([`MEMORY_CHECK`] apart: two seconds).
pub const MEMORY_READ_FAILURES: u32 = 8;

/// What the memory watch does after one read of the footprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MemoryStep {
    /// Read again later.
    Go,
    /// Read again later; this failure is the first of a run: log it once.
    FirstFailure(String),
    /// Stop the plugin with this failure.
    Stop(String),
    /// The process is gone: nothing more to watch.
    Gone,
}

/// The memory watch's decision (pure, so it is tested on every system):
/// `read` is one footprint read (`Ok(None)`: no such process), `failures`
/// counts failed reads in a row and is updated here. Fails closed: a
/// footprint that cannot be read [`MEMORY_READ_FAILURES`] times in a row
/// stops the plugin, so no plugin runs without its limit unnoticed.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn memory_step(
    read: Result<Option<u64>, String>,
    limit: u64,
    failures: &mut u32,
) -> MemoryStep {
    match read {
        Ok(None) => MemoryStep::Gone,
        Ok(Some(used)) => {
            *failures = 0;
            if used > limit {
                MemoryStep::Stop(format!(
                    "used {} MiB of memory, more than its limit of {} MiB",
                    used >> 20,
                    limit >> 20
                ))
            } else {
                MemoryStep::Go
            }
        }
        Err(e) => {
            *failures += 1;
            if *failures >= MEMORY_READ_FAILURES {
                MemoryStep::Stop(format!(
                    "its memory use could not be read for {} s, so its memory limit could not be kept ({e})",
                    (MEMORY_CHECK * MEMORY_READ_FAILURES).as_secs()
                ))
            } else if *failures == 1 {
                MemoryStep::FirstFailure(e)
            } else {
                MemoryStep::Go
            }
        }
    }
}

/// macOS: stops a plugin whose memory footprint is over `limit` (the
/// kernel enforces no data limit there), or whose footprint cannot be
/// read for two seconds. Reads it every [`MEMORY_CHECK`] until the plugin
/// ends or is stopped.
#[cfg(target_os = "macos")]
fn watch_memory(shared: &Arc<Shared>, limit: u64) {
    let pid = shared.child.lock().map_or(0, |c| c.id());
    let mut failures = 0;
    let mut logged = false;
    loop {
        {
            let Ok(st) = shared.state.lock() else { return };
            let Ok((st, _)) = shared
                .cond
                .wait_timeout_while(st, MEMORY_CHECK, |s| s.alive && !s.stopping)
            else {
                return;
            };
            if !st.alive || st.stopping {
                return;
            }
        }
        let read = crabitty_pty::process::memory_footprint(pid).map_err(|e| e.to_string());
        match memory_step(read, limit, &mut failures) {
            MemoryStep::Go => {}
            MemoryStep::FirstFailure(e) => {
                if !logged {
                    logged = true;
                    shared.ctx.log.push(&format!(
                        "supervisor: the plugin's memory use could not be read ({e}); trying again"
                    ));
                }
            }
            MemoryStep::Stop(why) => {
                shared.fail(Failure::Service(why));
                return;
            }
            MemoryStep::Gone => return,
        }
    }
}

fn read_log(mut r: Box<dyn std::io::Read + Send>, log: &ServiceLog) {
    let mut buf = [0u8; 8192];
    let mut line = Vec::new();
    loop {
        match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' {
                        log.push(&String::from_utf8_lossy(&line));
                        line.clear();
                    } else if line.len() < LOG_LINE {
                        line.push(b);
                    }
                }
            }
        }
    }
    if !line.is_empty() {
        log.push(&String::from_utf8_lossy(&line));
    }
}

/// The supervisor thread after the handshake: pings and watches.
fn supervise(shared: &Arc<Shared>, timing: Timing) {
    let mut seq = 0u64;
    loop {
        // Sleep one interval unless stopping.
        {
            let Ok(st) = shared.state.lock() else { return };
            let Ok((st, _)) = shared
                .cond
                .wait_timeout_while(st, timing.ping_interval, |s| s.alive && !s.stopping)
            else {
                return;
            };
            if !st.alive || st.stopping {
                break;
            }
        }
        seq += 1;
        if shared.send(&control_frame(&Control::Ping(seq))).is_err() {
            shared.fail(Failure::Service("the channel closed".into()));
            break;
        }
        let Ok(st) = shared.state.lock() else { return };
        let Ok((st, _)) = shared
            .cond
            .wait_timeout_while(st, timing.ping_deadline, |s| {
                s.alive && !s.stopping && s.pongs < seq
            })
        else {
            return;
        };
        if st.stopping || !st.alive {
            break;
        }
        if st.pongs < seq {
            drop(st);
            shared.fail(Failure::Service(format!(
                "did not answer a ping within {} ms",
                timing.ping_deadline.as_millis()
            )));
            break;
        }
    }
    // Stay until the process is gone (Linux: the parent-death signal is
    // tied to this thread).
    loop {
        if shared.wait_exit(Duration::from_millis(200)).is_some() {
            break;
        }
        let stopping = shared.state.lock().map_or(true, |s| s.stopping || !s.alive);
        if !stopping {
            continue;
        }
        if shared.wait_exit(Duration::from_secs(5)).is_some() {
            break;
        }
        shared.kill();
    }
}

fn reader_loop(
    shared: &Arc<Shared>,
    mut reader: ConnReader,
    first: mpsc::Sender<Result<Control, ServiceError>>,
) {
    let mut first = Some(first);
    let mut asm = Assembler::new(Side::Plugin);
    let violation = |shared: &Arc<Shared>, why: String| {
        shared.fail(Failure::Service(format!("broke the protocol: {why}")));
    };
    loop {
        let rx = match reader.recv() {
            Ok(rx) => rx,
            Err(e) => {
                if let Some(tx) = first.take() {
                    let _ = tx.send(Err(match e {
                        ConnError::Protocol(p) => ServiceError::Protocol(p),
                        other => ServiceError::Exited(other.to_string()),
                    }));
                    return;
                }
                let exit = shared.wait_exit(Duration::from_millis(500));
                let why = match (&e, exit) {
                    (ConnError::Protocol(p), _) => format!("broke the protocol: {p}"),
                    (_, Some(x)) => format!("exited ({})", x.text),
                    (_, None) => format!("closed its channel ({e})"),
                };
                shared.fail(Failure::Service(why));
                return;
            }
        };
        let frame = rx.frame;
        if rx.handle.is_some() || frame.flags & flags::HANDLE != 0 {
            violation(shared, "plugins do not pass descriptors to the host".into());
            return;
        }
        if frame.channel == 0 {
            if frame.flags != 0 {
                violation(shared, "flags on a control frame".into());
                return;
            }
            let msg = match Control::decode(&frame.payload) {
                Ok(m) => m,
                Err(e) => {
                    if let Some(tx) = first.take() {
                        let _ = tx.send(Err(ServiceError::Protocol(e)));
                        return;
                    }
                    violation(shared, e.to_string());
                    return;
                }
            };
            if let Some(tx) = first.take() {
                let ok = matches!(msg, Control::Ready { .. });
                let _ = tx.send(if ok {
                    Ok(msg)
                } else {
                    Err(ServiceError::Protocol(ProtocolError::BadControl(
                        "expected ready",
                    )))
                });
                if !ok {
                    return;
                }
                continue;
            }
            match msg {
                Control::Pong(v) => {
                    if let Ok(mut st) = shared.state.lock() {
                        st.pongs = st.pongs.max(v);
                        shared.cond.notify_all();
                    }
                }
                // Abandoned plugin calls finish anyway; their responses are
                // dropped by the plugin.
                Control::Cancel(_) => {}
                other => {
                    violation(shared, format!("unexpected control message {other:?}"));
                    return;
                }
            }
            continue;
        }
        if first.is_some() {
            if let Some(tx) = first.take() {
                let _ = tx.send(Err(ServiceError::Protocol(ProtocolError::BadControl(
                    "call before the handshake",
                ))));
            }
            return;
        }
        let assembled = {
            let Ok(st) = shared.state.lock() else { return };
            let r = asm.push(frame, |c| st.pending.contains_key(&c));
            drop(st);
            r
        };
        match assembled {
            Err(e) => {
                violation(shared, e.to_string());
                return;
            }
            Ok(Assembled::Partial) => {}
            Ok(Assembled::Reset(ch)) => {
                if let Ok(mut st) = shared.state.lock()
                    && let Some(slot) = st.pending.get_mut(&ch)
                {
                    *slot = Some(Response::Failed("reset by the plugin".into()));
                    shared.cond.notify_all();
                }
            }
            Ok(Assembled::Message(m)) if m.request => {
                let (name, args) = match parse_request(&m.payload) {
                    Ok((n, a)) => (n, a.to_vec()),
                    Err(e) => {
                        violation(shared, e.to_string());
                        return;
                    }
                };
                if shared.calls_in_flight.fetch_add(1, Ordering::SeqCst) >= MAX_OPEN_CHANNELS {
                    shared.calls_in_flight.fetch_sub(1, Ordering::SeqCst);
                    violation(shared, "too many calls in flight".into());
                    return;
                }
                let s = shared.clone();
                let ch = m.channel;
                let spawned = std::thread::Builder::new()
                    .name("service call".into())
                    .spawn(move || {
                        serve_call(&s, ch, &name, &args);
                        s.calls_in_flight.fetch_sub(1, Ordering::SeqCst);
                    });
                if spawned.is_err() {
                    shared.calls_in_flight.fetch_sub(1, Ordering::SeqCst);
                    let _ = shared.send(&Frame {
                        channel: ch,
                        flags: flags::RESET,
                        payload: Vec::new(),
                    });
                }
            }
            Ok(Assembled::Message(m)) => {
                let resp = match Response::parse(&m.payload) {
                    Ok(r) => r,
                    Err(e) => {
                        violation(shared, e.to_string());
                        return;
                    }
                };
                if let Ok(mut st) = shared.state.lock()
                    && let Some(slot) = st.pending.get_mut(&m.channel)
                {
                    *slot = Some(resp);
                    shared.cond.notify_all();
                }
            }
        }
    }
}

/// Runs one plugin-initiated call and answers it.
fn serve_call(shared: &Arc<Shared>, channel: u32, name: &str, args: &[u8]) {
    let (response, file) = if Broker::handles(name) {
        match &shared.ctx.broker {
            Some(b) => {
                let r = b.call(name, args);
                (r.response, r.file)
            }
            None => (
                Response::Returned(
                    // Every broker function returns result<_, error>: the
                    // error case is index 1 of the result, then the
                    // `unsupported` case (6) of `error`.
                    {
                        use crabitty_plugin_rpc::api::WitError;
                        Err::<(), WitError>(WitError::Unsupported("no broker".into())).to_bytes()
                    },
                ),
                None,
            ),
        }
    } else {
        match shared
            .ctx
            .host_calls
            .as_ref()
            .and_then(|h| h.call(&shared.plugin, name, args))
        {
            Some(r) => (r, None),
            None => (Response::Failed(format!("unknown function {name}")), None),
        }
    };
    let mut payload_resp = response;
    if let Some(f) = &file {
        // Windows: the result names the handle duplicated into the plugin.
        match shared.child.lock().map(|c| c.pass_handle(f)) {
            Ok(Ok(v)) => {
                payload_resp =
                    Response::Returned(Ok::<u32, crabitty_plugin_rpc::api::WitError>(v).to_bytes());
            }
            _ => {
                payload_resp = Response::Returned(
                    Err::<u32, crabitty_plugin_rpc::api::WitError>(
                        crabitty_plugin_rpc::api::WitError::Other("could not pass the file".into()),
                    )
                    .to_bytes(),
                );
            }
        }
    }
    let payload = payload_resp.payload();
    let pass_fd = cfg!(unix)
        && file.is_some()
        && matches!(payload_resp, Response::Returned(ref b) if b.first() == Some(&0));
    let fr = frames(channel, 0, &payload, pass_fd);
    let Ok(mut w) = shared.writer.lock() else {
        return;
    };
    for f in &fr {
        let r = send_frame(&mut w, f, file.as_ref());
        if r.is_err() {
            return;
        }
    }
}

#[cfg(unix)]
fn send_frame(
    w: &mut ConnWriter,
    f: &Frame,
    file: Option<&std::fs::File>,
) -> Result<(), ConnError> {
    use std::os::fd::AsFd;
    match file {
        Some(file) if f.flags & flags::HANDLE != 0 => w.send_with_fd(f, file.as_fd()),
        _ => w.send(f),
    }
}

#[cfg(not(unix))]
fn send_frame(
    w: &mut ConnWriter,
    f: &Frame,
    _file: Option<&std::fs::File>,
) -> Result<(), ConnError> {
    w.send(f)
}

impl ServiceHandle {
    /// The plugin's SDK as it reported it.
    pub fn sdk(&self) -> &str {
        &self.sdk
    }

    /// The process id.
    pub fn pid(&self) -> u32 {
        self.shared.child.lock().map_or(0, |c| c.id())
    }

    /// The failure that ended it, if any.
    pub fn failure(&self) -> Option<Failure> {
        self.shared
            .state
            .lock()
            .ok()
            .and_then(|s| s.failure.clone())
    }

    /// How it exited, once it has.
    pub fn exit(&self) -> Option<ExitInfo> {
        self.shared.state.lock().ok().and_then(|s| s.exit.clone())
    }

    /// The plugin's log.
    pub fn log(&self) -> &ServiceLog {
        &self.shared.ctx.log
    }

    /// Calls one of the plugin's exports.
    pub fn call(&self, name: &str, args: &[u8], timeout: Duration) -> Result<Response, CallError> {
        let ch = {
            let Ok(mut ids) = self.shared.ids.lock() else {
                return Err(CallError::Dead);
            };
            ids.next_id().ok_or(CallError::Dead)?
        };
        {
            let Ok(mut st) = self.shared.state.lock() else {
                return Err(CallError::Dead);
            };
            if !st.alive || st.stopping {
                return Err(CallError::Dead);
            }
            st.pending.insert(ch, None);
        }
        for f in frames(ch, flags::OPEN, &request_payload(name, args), false) {
            if self.shared.send(&f).is_err() {
                if let Ok(mut st) = self.shared.state.lock() {
                    st.pending.remove(&ch);
                }
                return Err(CallError::Dead);
            }
        }
        let Ok(st) = self.shared.state.lock() else {
            return Err(CallError::Dead);
        };
        let Ok((mut st, _)) = self.shared.cond.wait_timeout_while(st, timeout, |s| {
            s.alive && matches!(s.pending.get(&ch), Some(None))
        }) else {
            return Err(CallError::Dead);
        };
        match st.pending.remove(&ch) {
            Some(Some(r)) => Ok(r),
            _ if !st.alive => Err(CallError::Dead),
            _ => {
                drop(st);
                let _ = self.shared.send(&Frame {
                    channel: ch,
                    flags: flags::RESET,
                    payload: Vec::new(),
                });
                Err(CallError::Timeout)
            }
        }
    }

    fn guest(&self, name: &str, args: &[u8]) -> Result<Result<(), String>, CallError> {
        match self.call(name, args, CALL_TIMEOUT)? {
            Response::Returned(b) => {
                GuestResult::from_bytes(&b).map_err(|e| CallError::Malformed(e.to_string()))
            }
            Response::Failed(m) => Err(CallError::Failed(m)),
        }
    }

    /// `guest.activate`.
    pub fn activate(&self, info: &Activation) -> Result<Result<(), String>, CallError> {
        self.guest(names::GUEST_ACTIVATE, &(info.clone(),).to_bytes())
    }

    /// `guest.run-action`.
    pub fn run_action(
        &self,
        id: &str,
        argument: Option<&str>,
        context: ActionContext,
    ) -> Result<Result<(), String>, CallError> {
        self.guest(
            names::GUEST_RUN_ACTION,
            &(id.to_owned(), argument.map(str::to_owned), context).to_bytes(),
        )
    }

    /// Stops it: `Shutdown`, the grace period, then kill. Returns how it
    /// exited.
    pub fn shutdown(&mut self) -> Option<ExitInfo> {
        let already = {
            let Ok(mut st) = self.shared.state.lock() else {
                return None;
            };
            let a = st.stopping;
            st.stopping = true;
            self.shared.cond.notify_all();
            a
        };
        if !already {
            let _ = self.shared.send(&control_frame(&Control::Shutdown));
            let grace = self.shared.ctx.timing.shutdown_grace;
            if self.shared.wait_exit(grace).is_none() {
                self.shared
                    .ctx
                    .log
                    .push("supervisor: no exit within the grace period, killing");
                self.shared.kill();
            }
        }
        let exit = self.shared.wait_exit(Duration::from_secs(5));
        if let Ok(mut w) = self.shared.writer.lock() {
            w.close();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        if let Ok(mut st) = self.shared.state.lock() {
            st.alive = false;
        }
        exit
    }
}

impl ServiceProcess for ServiceHandle {
    fn stop(&mut self) {
        let _ = self.shutdown();
    }

    fn alive(&self) -> bool {
        self.shared
            .state
            .lock()
            .is_ok_and(|s| s.alive && !s.stopping && s.failure.is_none())
    }
}

impl Drop for ServiceHandle {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            let _ = self.shutdown();
        }
    }
}

/// One service plugin across restarts: the crash policy shared with the
/// component host (spec 4.7).
pub struct ServiceSlot {
    plan: LaunchPlan,
    granted: Vec<String>,
    ctx: ServiceContext,
    lifecycle: Lifecycle,
    current: Option<ServiceHandle>,
}

impl std::fmt::Debug for ServiceSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceSlot")
            .field("plugin", &self.plan.plugin_id)
            .field("lifecycle", &self.lifecycle)
            .finish_non_exhaustive()
    }
}

impl ServiceSlot {
    /// Not started yet.
    pub fn new(plan: LaunchPlan, granted: Vec<String>, ctx: ServiceContext) -> Self {
        Self {
            plan,
            granted,
            ctx,
            lifecycle: Lifecycle::default(),
            current: None,
        }
    }

    /// The running instance, starting it if needed. A dead instance counts
    /// as a failure; after [`crate::activation::MAX_CRASHES`] within
    /// [`crate::activation::CRASH_WINDOW`] the slot stays suspended until
    /// [`Self::resume`].
    pub fn ensure(&mut self, now: Instant) -> Result<&ServiceHandle, ServiceError> {
        if let Some(h) = &self.current
            && !h.alive()
        {
            let failed = h.failure().is_some();
            if let Some(mut h) = self.current.take() {
                let _ = h.shutdown();
            }
            if failed {
                self.lifecycle.record_failure(now);
            }
        }
        if self.lifecycle.suspended {
            return Err(ServiceError::Suspended);
        }
        if self.current.is_none() {
            match launch_with(&self.plan, &self.granted, self.ctx.clone()) {
                Ok(h) => self.current = Some(h),
                Err(e) => {
                    self.lifecycle.record_failure(now);
                    return Err(e);
                }
            }
        }
        self.current.as_ref().ok_or(ServiceError::NotImplemented)
    }

    /// The running instance, if any.
    pub fn current(&self) -> Option<&ServiceHandle> {
        self.current.as_ref()
    }

    /// Whether it is suspended for the session.
    pub fn suspended(&self) -> bool {
        self.lifecycle.suspended
    }

    /// "Enable again".
    pub fn resume(&mut self) {
        self.lifecycle.resume();
    }

    /// Stops the running instance.
    pub fn stop(&mut self) {
        if let Some(mut h) = self.current.take() {
            let _ = h.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The module list decides when it can be read; when it cannot
    /// (securityfs absent or unreadable, as in containers and Flatpak) the
    /// files decide nothing and the kernel is asked instead.
    #[test]
    fn unreadable_module_list_defers_to_the_kernel() {
        let status = "Name:\tx\nSeccomp:\t0\nSeccomp_filters:\t0\n";
        assert_eq!(linux_from_files(None, Some(status)), None);
        assert_eq!(
            linux_from_files(Some("lockdown,capability,landlock,yama\n"), Some(status)),
            Some(SandboxSupport::Linux {
                landlock_abi: 1,
                seccomp: true
            })
        );
        assert_eq!(
            linux_from_files(Some("capability,apparmor"), None),
            Some(SandboxSupport::Linux {
                landlock_abi: 0,
                seccomp: false
            })
        );
    }

    #[test]
    fn untrusted_needs_landlock_and_seccomp() {
        assert!(!SandboxSupport::Unknown.allows_untrusted());
        assert!(
            !SandboxSupport::Linux {
                landlock_abi: 0,
                seccomp: true
            }
            .allows_untrusted()
        );
        assert!(
            SandboxSupport::Linux {
                landlock_abi: 4,
                seccomp: true
            }
            .allows_untrusted()
        );
    }

    /// The memory watch fails closed: reads that keep failing stop the
    /// plugin after [`MEMORY_READ_FAILURES`]; one good read resets the
    /// count; the first failure of a run is logged once; over the limit
    /// stops at once; a vanished process ends the watch.
    #[test]
    fn the_memory_watch_fails_closed() {
        let limit = 256 << 20;
        let mut n = 0;
        assert_eq!(
            memory_step(Ok(Some(1 << 20)), limit, &mut n),
            MemoryStep::Go
        );
        assert!(matches!(
            memory_step(Ok(Some(300 << 20)), limit, &mut n),
            MemoryStep::Stop(m) if m.contains("300 MiB")
        ));
        assert_eq!(memory_step(Ok(None), limit, &mut n), MemoryStep::Gone);
        let err = || Err::<Option<u64>, String>("refused".into());
        assert_eq!(
            memory_step(err(), limit, &mut n),
            MemoryStep::FirstFailure("refused".into())
        );
        for _ in 2..MEMORY_READ_FAILURES {
            assert_eq!(memory_step(err(), limit, &mut n), MemoryStep::Go);
        }
        // A good read in between starts the count again.
        assert_eq!(memory_step(Ok(Some(1)), limit, &mut n), MemoryStep::Go);
        assert_eq!(n, 0);
        for i in 1..=MEMORY_READ_FAILURES {
            let step = memory_step(err(), limit, &mut n);
            if i < MEMORY_READ_FAILURES {
                assert!(!matches!(step, MemoryStep::Stop(_)), "{i}");
            } else {
                assert!(
                    matches!(&step, MemoryStep::Stop(m) if m.contains("could not be read for 2 s")),
                    "{step:?}"
                );
            }
        }
    }

    #[test]
    fn log_is_bounded() {
        let l = ServiceLog::default();
        for i in 0..(LOG_LINES + 10) {
            l.push(&format!("line {i}\u{1b}[31m"));
        }
        let lines = l.lines();
        assert_eq!(lines.len(), LOG_LINES);
        assert_eq!(lines[0], "line 10\u{fffd}[31m");
        l.push(&"é".repeat(LOG_LINE));
        assert!(l.lines().last().is_some_and(|s| s.len() <= LOG_LINE));
    }
}
