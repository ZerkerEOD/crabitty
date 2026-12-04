//! Spawning of service plugins on Linux and macOS (spec 8.2): the window
//! or the background session service never sets up a sandbox in its own
//! multithreaded process; it starts the plugin tool's single-threaded
//! `sandbox-exec` with the plugin's end of a socketpair as standard input,
//! and `sandbox-exec` applies the sandbox and executes the plugin (see
//! `crates/plugin-tool/src/sandbox_exec.rs`: Landlock and seccomp on
//! Linux, the system sandbox and a parent watcher on macOS).

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

use crate::service::{Child, ExitInfo, LaunchPlan, ServiceError, Spawned};

struct UnixChild(std::process::Child);

impl Child for UnixChild {
    fn kill(&mut self) {
        // The launcher has become the plugin (same process); it cannot
        // start processes of its own (seccomp on Linux, the sandbox on
        // macOS, where its one child, the parent watcher, ends with it), so
        // one SIGKILL suffices.
        let _ = self.0.kill();
    }

    fn try_wait(&mut self) -> Option<ExitInfo> {
        match self.0.try_wait() {
            Ok(Some(s)) => Some(ExitInfo {
                code: s.code(),
                text: s.to_string(),
            }),
            _ => None,
        }
    }

    fn id(&self) -> u32 {
        self.0.id()
    }

    fn pass_handle(&self, _file: &std::fs::File) -> std::io::Result<u32> {
        // The descriptor travels with the reply frame (SCM_RIGHTS).
        Ok(0)
    }
}

/// The launcher's command line for `plan`.
pub fn launcher_args(plan: &LaunchPlan) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = vec!["sandbox-exec".into(), "--program".into()];
    a.push(plan.program.clone().into_os_string());
    for d in &plan.read_exec {
        a.push("--exec".into());
        a.push(d.clone().into_os_string());
    }
    for d in &plan.read_write {
        a.push("--write".into());
        a.push(d.clone().into_os_string());
    }
    a.push("--memory".into());
    a.push(plan.memory.to_string().into());
    a.push("--parent".into());
    a.push(std::process::id().to_string().into());
    // Linux: refuse to run without Landlock. macOS refuses without its
    // sandbox for every plugin; the flag changes nothing there.
    if plan.require_strong_sandbox {
        a.push("--require-landlock".into());
    }
    a
}

pub(crate) fn spawn(plan: &LaunchPlan) -> Result<Spawned, ServiceError> {
    if !plan.program.is_absolute() || !plan.launcher.is_absolute() {
        return Err(ServiceError::Spawn(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "program and launcher must be absolute paths",
        )));
    }
    let (host, plugin) = UnixStream::pair().map_err(ServiceError::Spawn)?;
    let mut cmd = Command::new(&plan.launcher);
    cmd.args(launcher_args(plan))
        .env_clear()
        .stdin(Stdio::from(OwnedFd::from(plugin)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(ServiceError::Spawn)?;
    let mut logs: Vec<Box<dyn std::io::Read + Send>> = Vec::new();
    if let Some(o) = child.stdout.take() {
        logs.push(Box::new(o));
    }
    if let Some(e) = child.stderr.take() {
        logs.push(Box::new(e));
    }
    let (mut reader, writer) =
        crabitty_plugin_rpc::conn::from_socket(host).map_err(ServiceError::Spawn)?;
    // Plugins never pass descriptors to the host: the kernel discards any
    // they attach, so none is ever installed in this process (on macOS a
    // received descriptor would otherwise be open without close-on-exec
    // for an instant).
    reader.refuse_descriptors();
    Ok(Spawned {
        child: Box::new(UnixChild(child)),
        reader,
        writer,
        logs,
    })
}
