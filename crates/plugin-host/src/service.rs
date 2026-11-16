//! Service-tier plugins (spec 8; ADR 0114 and its amendment): the
//! supervisor that launches a plugin through the sandbox launcher, speaks
//! the RPC of `crates/plugin-rpc`, brokers file, process and agent
//! access, pings, and kills.

use std::path::PathBuf;
use std::time::Duration;

/// Ping interval on the control channel.
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
/// A plugin that does not answer a ping within this is killed.
pub const PING_DEADLINE: Duration = Duration::from_secs(2);
/// Grace period between `Shutdown` and kill.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// Memory limit of a service process (job object or `RLIMIT_AS` is not
/// used for Go; see spec 8.4), default.
pub const SERVICE_MEMORY: u64 = 256 << 20;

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
    /// Not probed yet, or an unsupported platform.
    Unknown,
}

impl SandboxSupport {
    /// Whether an untrusted service plugin may run (spec 8.4): Linux needs
    /// Landlock ABI ≥ 1 and seccomp; Windows needs AppContainer.
    pub fn allows_untrusted(&self) -> bool {
        match self {
            Self::Linux {
                landlock_abi,
                seccomp,
            } => *landlock_abi >= 1 && *seccomp,
            Self::Windows { .. } => true,
            Self::Unknown => false,
        }
    }

    /// Probes the running system. Skeleton: unknown.
    pub fn probe() -> Self {
        Self::Unknown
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
}

/// Why a service plugin did not start.
#[derive(Debug)]
pub enum ServiceError {
    /// The sandbox is weaker than the trust level requires.
    SandboxUnavailable,
    /// Spawning failed.
    Spawn(std::io::Error),
    /// The handshake failed.
    Protocol(hermitty_plugin_rpc::ProtocolError),
    /// Not implemented in the skeleton.
    NotImplemented,
}

/// A running service plugin.
pub trait ServiceProcess: Send {
    /// Sends `Shutdown`, waits [`SHUTDOWN_GRACE`], then kills.
    fn stop(&mut self);
    /// Whether the process is alive and answering pings.
    fn alive(&self) -> bool;
}

/// Starts a service plugin. Skeleton: refuses.
pub fn launch(
    _plan: &LaunchPlan,
    _granted: &[String],
) -> Result<Box<dyn ServiceProcess>, ServiceError> {
    Err(ServiceError::NotImplemented)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
