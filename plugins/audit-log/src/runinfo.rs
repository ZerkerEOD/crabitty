//! Who and where a run is: the one place the run id and the identity
//! fields of a `session` record come from.
//!
//! Today the plugin knows little about its host: the run id is a random
//! 64-bit value made once per process, the host kind is set by the service
//! after it asked the host, and the build kind comes from this build. The
//! other fields stay empty until the host supplies them; when it does, only
//! [`run_info`] changes.

use std::sync::OnceLock;

use crate::chain;

/// Which host runs this instance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostKind {
    /// The window process.
    #[default]
    Gui,
    /// The session daemon.
    Daemon,
}

impl HostKind {
    /// The name written into records.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gui => "gui",
            Self::Daemon => "daemon",
        }
    }
}

/// The run and the identity fields of its `session` records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunInfo {
    /// 16 lower-case hex digits, the same for the whole process.
    pub run: String,
    /// The host kind.
    pub host_kind: HostKind,
    /// The machine's name.
    pub machine: Option<String>,
    /// The local account.
    pub user: Option<String>,
    /// Its uid.
    pub uid: Option<u64>,
    /// The host's process id.
    pub pid: Option<u64>,
    /// The host's program.
    pub exe: Option<String>,
    /// This plugin is a debug build.
    pub dev_build: bool,
}

/// A random 64-bit value as 16 lower-case hex digits; the clock when the
/// system has no random source (an id, not a secret).
pub fn random_id() -> String {
    let mut b = [0u8; 8];
    if getrandom::getrandom(&mut b).is_err() {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        b = (t ^ u64::from(std::process::id()).rotate_left(32)).to_be_bytes();
    }
    chain::hex(&b)
}

/// Whether `s` is 16 lower-case hex digits.
pub fn is_run_id(s: &str) -> bool {
    s.len() == 16 && chain::unhex::<8>(s).is_some()
}

/// What this run knows about itself (see the module text).
pub fn run_info() -> RunInfo {
    static RUN: OnceLock<String> = OnceLock::new();
    RunInfo {
        run: RUN.get_or_init(random_id).clone(),
        host_kind: HostKind::Gui,
        machine: None,
        user: None,
        uid: None,
        pid: None,
        exe: None,
        dev_build: cfg!(debug_assertions),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_run_id_per_process() {
        let a = run_info();
        assert!(is_run_id(&a.run), "{}", a.run);
        assert_eq!(run_info().run, a.run);
        assert_ne!(random_id(), random_id());
        assert!(!is_run_id("0123456789ABCDEF"));
        assert!(!is_run_id("0123"));
    }
}
