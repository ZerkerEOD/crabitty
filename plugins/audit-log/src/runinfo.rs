//! Who and where a run is: the one place the run id and the identity
//! fields of a `session` record come from.
//!
//! A host with plugin API 1.3 says it (`capture.run-info`): the run id is
//! then the process's, the same for every instance of this plugin in that
//! process and after a restart, and the machine, account, process and
//! program are filled. An older host does not: the run id is then a
//! random 64-bit value made once per process, the host kind is set by the
//! service from its `ui` probe, the build kind comes from this build and
//! the rest stays empty.

use std::sync::OnceLock;

use crabitty_plugin_rpc::capture::RunDetails;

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

/// What this run knows about itself: asked from the host when it can
/// answer, else [`local`].
pub fn run_info<H: crate::service::Host>(host: &mut H) -> RunInfo {
    asked(host).map_or_else(local, |d| from_details(&d))
}

/// The host's answer to `capture.run-info`; `None` on a host without it
/// (an unknown function, `unsupported`), without the grant, or when the
/// answer is not usable (no run id of 16 hex digits).
pub fn asked<H: crate::service::Host>(host: &mut H) -> Option<RunDetails> {
    use crabitty_plugin_rpc::value::Value;
    let b = host
        .call(crabitty_plugin_rpc::capture::names::RUN_INFO, &[])
        .ok()?;
    let d = crabitty_plugin_rpc::capture::RunInfoResult::from_bytes(&b)
        .ok()?
        .ok()?;
    is_run_id(&d.run).then_some(d)
}

/// The identity a host told, cleaned and bounded.
pub fn from_details(d: &RunDetails) -> RunInfo {
    let text = |s: &str, max: usize| {
        let c: String = s.chars().filter(|c| !c.is_control()).collect();
        let c = crate::record::clip(c.trim(), max);
        (!c.is_empty()).then_some(c)
    };
    RunInfo {
        run: d.run.clone(),
        host_kind: match d.host {
            crabitty_plugin_rpc::capture::HostKind::Gui => HostKind::Gui,
            crabitty_plugin_rpc::capture::HostKind::Daemon => HostKind::Daemon,
        },
        machine: text(&d.machine, 256),
        user: text(&d.user, 64),
        uid: d.uid.map(u64::from),
        pid: Some(u64::from(d.pid)),
        exe: text(&d.exe, 4096),
        // A development build of the host or of this plugin.
        dev_build: d.dev_build || cfg!(debug_assertions),
    }
}

/// What this run knows without the host (see the module text).
pub fn local() -> RunInfo {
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
        let a = local();
        assert!(is_run_id(&a.run), "{}", a.run);
        assert_eq!(local().run, a.run);
        assert_ne!(random_id(), random_id());
        assert!(!is_run_id("0123456789ABCDEF"));
        assert!(!is_run_id("0123"));
    }
}
