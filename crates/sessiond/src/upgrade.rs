//! Live upgrade (spec 4.4): the running daemon hands its sessions and
//! running panes to a new daemon, on Linux, macOS and Windows.
//!
//! Owner: WP-UPGRADE (spec 26.3).
//!
//! `sessiond --upgrade` asks the running daemon, over its upgrade request
//! endpoint ([`request_path`]), to hand over. On Linux and macOS the
//! running ("old") daemon starts its own executable again ([`binary`]:
//! never a path from the request; checked, then on Linux run from the
//! opened descriptor, on macOS run by the checked path) as `daemon
//! --detach --take-over`, with one end of a fresh socketpair as the new
//! process's descriptor 3 (and on macOS its endpoint lock as descriptor 4)
//! and nothing else inherited. On Windows the requester (the newly
//! installed version) starts its own version's daemon, which connects to
//! the old daemon's upgrade pipe; the old daemon runs nothing (`win`).
//! Over that private channel ([`wire`]):
//!
//! 1. the new daemon checks that the channel is its parent's and that its
//!    parent holds the endpoint's lock (on Windows: that the pipe's server
//!    is of its account and integrity level), then says hello (pid,
//!    versions);
//! 2. the old daemon disconnects its clients (they resume, 6.10), quiesces
//!    every pane (`pane::Live::quiesce`: nothing more is read from any
//!    PTY), and sends the manifest (daemon epoch, every session's layout
//!    file, adopted tmux sessions by name) and per pane its full saved
//!    state, its unwritten input, how it was started, and its program:
//!    the PTY master and pidfd (Linux), the PTY master and the program's
//!    start time (macOS), both as `SCM_RIGHTS`, or a claim on the pane's
//!    host (Windows);
//! 3. the new daemon restores every engine (same conformance revision:
//!    exact; another: display mode, then `Terminal::resume_parsing`) and
//!    adopts every PTY (`crabitty_pty::handover::adopt`), then says ready;
//! 4. commit: the old daemon stops listening and passes the endpoint's
//!    start lock (Windows: keeps its pipe instance, refusing), the new one
//!    binds the endpoint (Windows: a further pipe instance, then takes
//!    every pane host's claim) and says bound;
//! 5. the old daemon releases its panes (never signalled again), stops the
//!    relay without `bye` (`Services::stop_relay(false)`), stops its actor
//!    (`ShutdownReason::Upgrade`) and services, says released and exits;
//!    the new daemon then starts its services and actor with the old
//!    epoch, revives the sessions with the taken-over panes, re-adopts the
//!    tmux sessions, and serves.
//!
//! Any failure before step 4 completes (a deadline, a refused frame, the
//! new process gone, `Failed`) leaves the old daemon serving: the panes
//! read again, clients reconnect and resume, the new process exits holding
//! nothing it could end (an unclaimed PTY is released, never signalled).
//! No pane is ever read by two daemons: the old one stops reading before
//! the state is taken and never reads again after the commit; the new one
//! reads only after the commit.
//!
//! What is carried and what restarts, the same on every system: sessions,
//! layouts, panes (process, PTY or pane host, screen, full history,
//! unwritten input, job token), the daemon epoch. Restarted: adopted tmux sessions (re-adopted by name; tmux keeps
//! them; their session and pane ids are new), plugins (the new daemon's
//! host starts them afresh), the relay agent (no `bye`, so no gap if the
//! new daemon heartbeats within the deadline, 15.4). Not carried: client
//! slots and resume tokens (clients attach afresh with the same epoch and
//! get snapshots), per-client focus, the background-jobs table (the
//! shells' next reports refill it), output-ring history (new instances).
//!
//! On Windows a pane's console lives in its pane host, which the new daemon
//! takes over; the host itself stays the program of the version that
//! started the pane until the pane ends.
//!
//! Not supported (a clean error): systems other than Linux, macOS and
//! Windows, and a daemon that is the main process of a systemd unit
//! without `ExitType=cgroup` (systemd would stop the unit, and every
//! session in it, when the old process exits). The shipped user unit
//! (`packaging/systemd/`) sets it and says so in its environment
//! ([`unit_exit_type_var`]), so a daemon of that unit upgrades
//! ([`systemd_unit_allows_upgrade`]). macOS needs no such check: launchd
//! ends what is left in a job's process group when its main process exits,
//! and the new daemon left that group with `setsid`, its first act.

pub mod wire;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod adopt;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod binary;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod pane;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) mod run;
#[cfg(windows)]
mod win;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod install_script_tests;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;

use std::path::PathBuf;

use crate::{DaemonError, DaemonOptions};

/// The upgrade request endpoint beside a daemon endpoint: on Unix
/// `<socket>` with the extension `upgrade` (`sessiond.upgrade` beside
/// `sessiond.sock`), in the same checked private directory; on Windows
/// the pipe `<endpoint>.upgrade`.
#[must_use]
pub fn request_path(e: &crabitty_session_transport::Endpoint) -> PathBuf {
    #[cfg(windows)]
    {
        crabitty_session_transport::windows_handoff::upgrade_pipe(e)
    }
    #[cfg(not(windows))]
    {
        e.path.with_extension("upgrade")
    }
}

/// The endpoint at which a window of this user hands itself over to the
/// daemon ([`adopt`], window-handover 4): on Unix `<socket>` with the
/// extension `adopt`, in the same checked private directory; on Windows
/// the pipe `<endpoint>.adopt`.
#[must_use]
pub fn adopt_path(e: &crabitty_session_transport::Endpoint) -> PathBuf {
    #[cfg(windows)]
    {
        crabitty_session_transport::windows_handoff::adopt_pipe(e)
    }
    #[cfg(not(windows))]
    {
        e.path.with_extension("adopt")
    }
}

/// Runs the session daemon (Linux, macOS and Windows: able to hand over,
/// module comment; elsewhere `actor::run_daemon`). On Windows a daemon
/// started with `--take-over` connects to the running daemon's upgrade
/// pipe from here; on Unix it needs its channel ([`run_take_over`]).
pub fn run_daemon(o: DaemonOptions) -> Result<(), DaemonError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        if o.take_over {
            return Err(DaemonError::Failed(
                "--take-over needs the hand-over channel".into(),
            ));
        }
        run::run(o, None)
    }
    #[cfg(windows)]
    {
        let take = o.take_over.then_some(run::TakeOver);
        run::run(o, take)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        if o.take_over {
            return Err(DaemonError::Unsupported(
                "live upgrade (Linux, macOS and Windows only)",
            ));
        }
        crate::actor::run_daemon(o)
    }
}

/// Takes over from the running daemon (`daemon --take-over`, Unix):
/// `channel` is descriptor 3, claimed before anything else
/// ([`claim_channel`]); `lock` is descriptor 4 where the old daemon passed
/// its endpoint lock as a proof that it holds the endpoint (macOS;
/// [`claim_lock_proof`]).
#[cfg(unix)]
pub fn run_take_over(
    o: DaemonOptions,
    channel: std::os::unix::net::UnixStream,
    lock: Option<std::fs::File>,
) -> Result<(), DaemonError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        run::run(o, Some(run::TakeOver { channel, lock }))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        drop((o, channel, lock));
        Err(DaemonError::Unsupported(
            "live upgrade (Linux, macOS and Windows only)",
        ))
    }
}

/// Claims descriptor 3 as the hand-over channel of `daemon --take-over`
/// (`crabitty_pty::handover::claim_channel`): call it first, before
/// anything opens a file.
#[cfg(unix)]
pub fn claim_channel() -> std::io::Result<std::os::unix::net::UnixStream> {
    crabitty_pty::handover::claim_channel()
}

/// Claims descriptor 4 as the old daemon's endpoint lock, passed on macOS
/// as a proof that the channel's other end holds the endpoint
/// (`crabitty_pty::handover::claim_lock_proof`): call it right after
/// [`claim_channel`]. `Ok(None)` when it was not passed (Linux).
#[cfg(unix)]
pub fn claim_lock_proof() -> std::io::Result<Option<std::fs::File>> {
    crabitty_pty::handover::claim_lock_proof()
}

/// `sessiond --upgrade`: asks the daemon of `endpoint` to hand over and
/// waits for the outcome (`Ok`: the new daemon serves; `Err`: why not, the
/// old daemon still serves).
pub fn request_upgrade(e: &crabitty_session_transport::Endpoint) -> Result<String, String> {
    let wait = std::time::Duration::from_secs(300);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        run::request(&request_path(e), wait)
    }
    #[cfg(windows)]
    {
        win::request(e, wait)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (e, wait);
        Err("live upgrade is supported on Linux, macOS and Windows only".into())
    }
}

/// The variable the shipped systemd user unit sets
/// (`<ENV_PREFIX>_SESSIOND_EXIT_TYPE=cgroup`, beside `ExitType=cgroup`):
/// the unit outlives its main process, so a live upgrade under it keeps
/// the sessions.
#[must_use]
pub fn unit_exit_type_var() -> String {
    format!("{}_SESSIOND_EXIT_TYPE", crabitty_brand::ENV_PREFIX)
}

/// Whether a live upgrade may run under systemd (spec 4.2, 4.4). The old
/// daemon exits at the end of a hand-over; when it is a service's main
/// process and the service has the default `ExitType=main`, systemd then
/// stops the service and with it the new daemon and every shell (its
/// whole control group). The shipped unit sets `ExitType=cgroup` (systemd
/// 250 or newer, `systemd.service(5)`) and says so in
/// [`unit_exit_type_var`]; any other unit is refused with a message naming
/// the setting. A daemon is the service's main process when it was started
/// in the foreground under systemd (`INVOCATION_ID`) or systemd says so
/// (`SYSTEMD_EXEC_PID`); a daemon started on demand is not.
///
/// # Errors
/// The refusal's text.
pub fn systemd_unit_allows_upgrade(
    foreground: bool,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<(), String> {
    if env("INVOCATION_ID").is_none() {
        return Ok(());
    }
    let main = foreground
        || env("SYSTEMD_EXEC_PID").and_then(|v| v.to_str().and_then(|s| s.parse::<u32>().ok()))
            == Some(std::process::id());
    if !main || env(&unit_exit_type_var()).is_some_and(|v| v == "cgroup") {
        return Ok(());
    }
    Err(format!(
        "the daemon runs as a systemd service that would stop it and every session when \
         the old process exits: set `ExitType=cgroup` (systemd 250 or newer) and \
         `Environment={}=cgroup` in its unit, as the shipped `{}` does, or restart the \
         daemon instead",
        unit_exit_type_var(),
        crabitty_brand::SESSIOND_UNIT_NAME
    ))
}

/// Fuzz body of `handover` (spec 23.4): the hand-over frame decoder.
pub fn fuzz_handover(data: &[u8]) {
    wire::fuzz(data);
}

/// Fuzz body of `adopt` (window-handover 12): the decoder of the frames a
/// window sends when it hands itself over.
pub fn fuzz_adopt(data: &[u8]) {
    wire::adopt::fuzz(data);
}
