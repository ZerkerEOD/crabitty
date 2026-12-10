//! Panes: one engine fed by one source (ADR 0112 `PaneSource`).
//!
//! Threads per local pane (renderer spec section 4.1, with the IO thread
//! split in two so reading and parsing overlap). On every system they run
//! in `pane::gated`, where reads and writes can be paused, so a pane can be
//! given to another process and an ended pane closes every copy of its
//! terminal (Unix: the pseudoterminal's master; Windows: the pane's pipes,
//! through the pty crate's pausable pipe reads and writes).
//! - **Reader thread**: `read` of up to 256 KiB into one of
//!   [`READ_BUFFERS`] recycled buffers, handed to the parser thread through
//!   a bounded channel (when the parser falls behind the reader blocks, the
//!   kernel buffer fills and the child waits: memory stays bounded).
//! - **Parser thread** (the spec's IO thread): under the terminal lock
//!   `Terminal::advance` of one buffer, `take_replies`, `drain_events`;
//!   unlock; queue replies to the writer, push events to the pane channel,
//!   set the dirty flag and wake the UI thread if no wake is pending.
//!   Measured on the 64 MiB ASCII flood with `stty -opost`: reading and
//!   parsing in one thread reached about 66-72% of the PTY ceiling,
//!   overlapped they reach the ADR 0117 target (work package K report).
//! - **Writer thread**: drains a channel of byte buffers into the PTY.
//!   Keyboard input, pastes and engine replies all go through it, so the
//!   UI thread never blocks on a full PTY.
//! - **Waiter thread**: `Child::wait` (on Windows that closes the
//!   pseudoconsole, which is what lets the reader reach end of output),
//!   then waits up to [`EXIT_DRAIN`] for the reader to reach end of output,
//!   then posts [`PaneEvent::Exited`]. So "exited" really means no more
//!   output, except when a background process keeps the terminal open.
//!
//! Fairness: the IO thread holds the lock for at most one 64 KiB chunk.
//! When the UI thread is waiting for the lock ([`Pane::lock`]) the IO
//! thread yields after its chunk, so a flooding child cannot starve input
//! handling or rendering. Engine replies are dropped while more than
//! [`MAX_QUEUED_REPLY_BYTES`] of input is queued for a child that does not
//! read its input (a reply flood cannot grow memory without bound); user
//! input is never dropped.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crabitty_pty::{Command, ExitStatus, WinSize};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::config::EngineRole;

use crabitty_session_proto::records::Record;

use crate::layout::PaneId;
use crate::plugins::{OutputSink, RecordSink};
use crate::{CoreError, Waker};

#[cfg(test)]
mod echo_tests;
pub mod gated;

/// Bytes read and parsed per lock (renderer spec section 4.2).
pub const READ_CHUNK: usize = 64 * 1024;

/// Read buffers in flight between the reader and the parser thread.
pub const READ_BUFFERS: usize = 4;

/// Size of one read. Larger than [`READ_CHUNK`] so a flood costs fewer
/// system calls; the parser still takes the lock for at most one
/// [`READ_CHUNK`] at a time.
pub const READ_BUFFER_BYTES: usize = 256 * 1024;

/// How long the waiter thread waits, after the child exited, for the rest
/// of its output before reporting the exit anyway.
pub const EXIT_DRAIN: Duration = Duration::from_secs(2);

/// Replies are dropped while more than this many bytes wait for the
/// child to read them.
pub const MAX_QUEUED_REPLY_BYTES: usize = 1 << 20;

/// Where a pane's bytes come from. Phase 2 implements the direct PTY;
/// Phase 5 adds the `sessiond` attach client. The renderer and the engine
/// never branch on which one they have (ADR 0112).
pub trait PaneSource: Send + Sync {
    /// Queues input bytes for the program. Never blocks.
    fn write(&self, bytes: Vec<u8>);
    /// Applies a new size.
    fn resize(&self, size: WinSize);
    /// Ends the program or detaches. Idempotent.
    fn terminate(&self);
    /// Whether this side answers device queries: `Owner` for a direct
    /// PTY, `Mirror` for an attached session whose daemon answers (ADR
    /// 0112: only the engine that owns the PTY answers).
    fn engine_role(&self) -> EngineRole;

    /// Whether the window decides this pane's grid size. `false` for a
    /// remote session pane: its daemon decides sizes, which arrive as
    /// `Resized` records, and the window never resizes its engine
    /// (remote-sessions spec 10.1; ADR 0112 amendment).
    fn owns_geometry(&self) -> bool {
        true
    }

    /// The process id of the pane's own program (the shell), when the
    /// source runs one locally. Phase 3 uses it for the close
    /// confirmation and the working-directory fallback.
    fn process_id(&self) -> Option<u32> {
        None
    }

    /// Whether a program other than the pane's own one runs in the
    /// foreground (daily-driver spec section 3.5); `None` when it cannot be
    /// told. The default asks the operating system about
    /// [`process_id`](Self::process_id): on Linux the terminal's
    /// foreground process group (`tpgid` in `/proc/<pid>/stat`, which is
    /// what `tcgetpgrp` on the master returns) differs from the shell's
    /// process group; macOS reads the same two numbers from its process
    /// table. On Windows the pane's foreground program
    /// (`crabitty_pty::winprocess::foreground`: the youngest descendant of
    /// the shell that is not a console host) is not the shell. Elsewhere:
    /// `None`.
    fn program_running(&self) -> Option<bool> {
        self.process_id().and_then(proc_info::program_running)
    }

    /// The working directory of the pane's own program (Linux
    /// `/proc/<pid>/cwd`, macOS `proc_pidinfo`, Windows the process's
    /// parameters; our child only), for new tabs and splits when the shell
    /// sent no usable OSC 7. Never for PowerShell, on any system: its
    /// process folder does not follow its `cd`.
    fn process_cwd(&self) -> Option<std::path::PathBuf> {
        self.process_id().and_then(proc_info::cwd)
    }
}

/// Facts about our own child process, read without `unsafe`: through the
/// proc file system on Linux, through the pty crate's
/// [`crabitty_pty::process`] on macOS (not run on a Mac yet), and through
/// its `winprocess` on Windows, which has no foreground process group: there
/// the foreground program is the youngest live descendant of the pane's
/// program that is not a console host, else the pane's program itself.
pub(crate) mod proc_info {
    use std::path::PathBuf;

    /// What the system says of `pid` (macOS); `None` when it says nothing.
    #[cfg(target_os = "macos")]
    fn facts(pid: u32) -> Option<crabitty_pty::process::Facts> {
        crabitty_pty::process::facts(pid).ok().flatten()
    }

    /// A command line for showing: empty arguments dropped, at most 32
    /// arguments of at most 256 bytes, lossy UTF-8 without control
    /// characters; `None` when no argument is left.
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    pub fn shown_argv<'a>(args: impl IntoIterator<Item = &'a [u8]>) -> Option<Vec<String>> {
        let argv: Vec<String> = args
            .into_iter()
            .filter(|a| !a.is_empty())
            .take(32)
            .map(|a| {
                String::from_utf8_lossy(&a[..a.len().min(256)])
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect()
            })
            .collect();
        (!argv.is_empty()).then_some(argv)
    }

    /// `Some(true)` when the terminal's foreground process group is not
    /// the process's own group.
    #[cfg(target_os = "linux")]
    pub fn program_running(pid: u32) -> Option<bool> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_stat(&stat)
    }

    /// Fields after the command name (which may contain spaces and
    /// parentheses): state, ppid, pgrp, session, tty_nr, tpgid (proc(5)).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn parse_stat(stat: &str) -> Option<bool> {
        let rest = &stat[stat.rfind(')')? + 1..];
        let f: Vec<&str> = rest.split_whitespace().collect();
        let pgrp: i64 = f.get(2)?.parse().ok()?;
        let tpgid: i64 = f.get(5)?.parse().ok()?;
        Some(tpgid > 0 && tpgid != pgrp)
    }

    /// Windows: the pane's foreground program is not its own program.
    #[cfg(windows)]
    pub fn program_running(pid: u32) -> Option<bool> {
        Some(crabitty_pty::winprocess::foreground(pid)?.pid != pid)
    }

    /// macOS: the terminal's foreground process group (`e_tpgid`, the
    /// same number `tcgetpgrp` on the terminal gives) is not the
    /// process's own group.
    #[cfg(target_os = "macos")]
    pub fn program_running(pid: u32) -> Option<bool> {
        let f = facts(pid)?;
        Some(f.tpgid.is_some_and(|t| t != f.pgid))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn program_running(_pid: u32) -> Option<bool> {
        None
    }

    /// The command name (`/proc/<pgid>/comm`, at most 15 bytes) of the
    /// terminal's foreground process group leader, for plugins'
    /// `pane-info.foreground` (plugins spec 6.4). Program-controlled:
    /// untrusted.
    #[cfg(target_os = "linux")]
    pub fn foreground_name(pid: u32) -> Option<String> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        let tpgid: i64 = rest.split_whitespace().nth(5)?.parse().ok()?;
        let leader = if tpgid > 0 { tpgid } else { i64::from(pid) };
        let comm = std::fs::read_to_string(format!("/proc/{leader}/comm")).ok()?;
        let name: String = comm
            .trim_end()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        (!name.is_empty()).then_some(name)
    }

    /// macOS: the process table's name of the foreground group's leader
    /// (`pbi_name`, at most 32 bytes, else `pbi_comm`, at most 15); for a
    /// leader that runs a `#!` script the script's file name, as Linux
    /// names it (macOS names it after its interpreter).
    #[cfg(target_os = "macos")]
    pub fn foreground_name(pid: u32) -> Option<String> {
        let f = facts(pid)?;
        let (leader, name) = match f.tpgid {
            Some(leader) if leader != pid => (leader, facts(leader)?.name),
            _ => (pid, f.name),
        };
        crabitty_pty::process::running_script(leader).or(name)
    }

    /// Windows: the image name of the foreground program (`ping.exe`).
    #[cfg(windows)]
    pub fn foreground_name(pid: u32) -> Option<String> {
        crabitty_pty::winprocess::foreground(pid)?.name
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn foreground_name(_pid: u32) -> Option<String> {
        None
    }

    /// The command line (`/proc/<pgid>/cmdline`, at most 32 arguments of
    /// at most 256 bytes) of the terminal's foreground process group
    /// leader, for tab titles. Program-controlled: untrusted, only shown.
    #[cfg(target_os = "linux")]
    pub fn foreground_argv(pid: u32) -> Option<Vec<String>> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        let tpgid: i64 = rest.split_whitespace().nth(5)?.parse().ok()?;
        let leader = if tpgid > 0 { tpgid } else { i64::from(pid) };
        let raw = std::fs::read(format!("/proc/{leader}/cmdline")).ok()?;
        shown_argv(raw.split(|&b| b == 0))
    }

    /// macOS: the arguments (`sysctl` `KERN_PROCARGS2`) of the foreground
    /// group's leader, shaped as on Linux.
    #[cfg(target_os = "macos")]
    pub fn foreground_argv(pid: u32) -> Option<Vec<String>> {
        let leader = facts(pid)?.tpgid.unwrap_or(pid);
        let raw = crabitty_pty::process::command_line(leader)?;
        shown_argv(raw.iter().map(Vec::as_slice))
    }

    /// Windows: the foreground program's command line, split as the C
    /// runtime splits it, shaped as on Linux.
    #[cfg(windows)]
    pub fn foreground_argv(pid: u32) -> Option<Vec<String>> {
        let fg = crabitty_pty::winprocess::foreground(pid)?;
        let raw = crabitty_pty::winprocess::command_line(fg.pid)?;
        shown_argv(raw.iter().map(String::as_bytes))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn foreground_argv(_pid: u32) -> Option<Vec<String>> {
        None
    }

    /// [`foreground_argv`] when the foreground process group is not the
    /// one of the pane's own program `pid`: what a shell runs, and `None`
    /// for a shell at its prompt. Program-controlled: untrusted.
    #[cfg(target_os = "linux")]
    pub fn foreground_command(pid: u32) -> Option<Vec<String>> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        let mut fields = rest.split_whitespace();
        let own: i64 = fields.nth(2)?.parse().ok()?;
        let tpgid: i64 = fields.nth(2)?.parse().ok()?;
        if tpgid <= 0 || tpgid == own || tpgid == i64::from(pid) {
            return None;
        }
        foreground_argv(pid)
    }

    #[cfg(target_os = "macos")]
    pub fn foreground_command(pid: u32) -> Option<Vec<String>> {
        let f = facts(pid)?;
        let tpgid = f.tpgid?;
        if tpgid == f.pgid || tpgid == pid {
            return None;
        }
        foreground_argv(pid)
    }

    /// Windows: [`foreground_argv`] when the foreground program is not the
    /// pane's own.
    #[cfg(windows)]
    pub fn foreground_command(pid: u32) -> Option<Vec<String>> {
        let fg = crabitty_pty::winprocess::foreground(pid)?;
        if fg.pid == pid {
            return None;
        }
        let raw = crabitty_pty::winprocess::command_line(fg.pid)?;
        shown_argv(raw.iter().map(String::as_bytes))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn foreground_command(_pid: u32) -> Option<Vec<String>> {
        None
    }

    /// Linux: `/proc/<pid>/cwd`. Not for PowerShell (`pwsh`), as on
    /// Windows below.
    #[cfg(target_os = "linux")]
    pub fn cwd(pid: u32) -> Option<PathBuf> {
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        if is_powershell(comm.trim_end()) {
            return None;
        }
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    /// macOS: `proc_pidinfo` with `PROC_PIDVNODEPATHINFO` (this account's
    /// processes only). Not for PowerShell (`pwsh`), as on Windows below.
    #[cfg(target_os = "macos")]
    pub fn cwd(pid: u32) -> Option<PathBuf> {
        if facts(pid)
            .and_then(|f| f.name)
            .is_some_and(|n| is_powershell(&n))
        {
            return None;
        }
        crabitty_pty::process::current_folder(pid)
    }

    /// Windows: the current directory in the process's parameters. Not for
    /// PowerShell (`powershell.exe`, `pwsh.exe`): its `cd` moves its own
    /// location and leaves the process's folder where it started, so there
    /// the folder it reports is the one to use (the caller's fallback).
    #[cfg(windows)]
    pub fn cwd(pid: u32) -> Option<PathBuf> {
        let name = crabitty_pty::winprocess::image_name(pid)?;
        if is_powershell(&name) {
            return None;
        }
        crabitty_pty::winprocess::current_folder(pid)
    }

    /// Whether a program's name is PowerShell's (`powershell.exe`,
    /// `pwsh.exe`, with or without `.exe`, case aside).
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    pub fn is_powershell(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        let base = lower.strip_suffix(".exe").unwrap_or(&lower);
        matches!(base, "powershell" | "pwsh")
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn cwd(_pid: u32) -> Option<PathBuf> {
        None
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn command_lines_are_shaped_for_showing() {
            let raw = b"vim\0\0a\x1b[2Jb\0";
            assert_eq!(
                shown_argv(raw.split(|&b| b == 0)),
                Some(vec!["vim".to_owned(), "a[2Jb".to_owned()])
            );
            assert_eq!(shown_argv([&b""[..], b""]), None);
            let long = vec![b'x'; 300];
            let many: Vec<&[u8]> = std::iter::repeat_n(&long[..], 40).collect();
            let shown = shown_argv(many).unwrap();
            assert_eq!(shown.len(), 32);
            assert!(shown.iter().all(|a| a.len() == 256));
        }

        #[test]
        fn powershell_is_known_by_its_names() {
            for name in [
                "powershell.exe",
                "PowerShell.EXE",
                "pwsh.exe",
                "pwsh",
                "powershell",
            ] {
                assert!(is_powershell(name), "{name}");
            }
            for name in ["cmd.exe", "powershell_ise.exe", "pwsh.exe.bak", ""] {
                assert!(!is_powershell(name), "{name}");
            }
        }

        /// Windows (CI): the facts of a real `cmd` on a real
        /// pseudoconsole: idle, nothing else runs and its folder is the one
        /// it started in; with a `ping` it starts, the ping is the
        /// foreground with its command line; after a `cd`, the new folder.
        /// PowerShell's folder is never read from the system.
        #[cfg(windows)]
        #[test]
        fn a_foreground_program_its_command_line_and_its_folder_are_seen_on_windows() {
            use std::io::Write as _;
            use std::time::{Duration, Instant};
            let dir = std::env::temp_dir().join(format!("proc-info-{}", std::process::id()));
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            let shown = std::fs::canonicalize(&dir).unwrap().display().to_string();
            let dir = PathBuf::from(shown.strip_prefix(r"\\?\").unwrap_or(&shown));
            let mut pty = crabitty_pty::spawn(&crabitty_pty::SpawnOptions {
                command: crabitty_pty::Command {
                    program: "cmd.exe".into(),
                    args: vec!["/d".into()],
                    cwd: Some(dir.clone()),
                    inherit_env: true,
                    ..crabitty_pty::Command::default()
                },
                size: crabitty_pty::WinSize {
                    cols: 80,
                    rows: 24,
                    ..crabitty_pty::WinSize::default()
                },
                ..crabitty_pty::SpawnOptions::default()
            })
            .unwrap();
            // The pseudoconsole writes its first frame and waits until it
            // is read.
            let mut reader = pty.reader;
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while matches!(std::io::Read::read(&mut reader, &mut buf), Ok(n) if n > 0) {}
            });
            let shell = pty.child.id();
            let end = Instant::now() + Duration::from_secs(20);
            let wait = |what: &str, f: &dyn Fn() -> bool| {
                while !f() {
                    assert!(Instant::now() < end, "{what}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            };
            wait("cmd is seen", &|| program_running(shell).is_some());
            println!(
                "OBSERVED: idle cmd: running {:?} name {:?} argv {:?} command {:?} cwd {:?}",
                program_running(shell),
                foreground_name(shell),
                foreground_argv(shell),
                foreground_command(shell),
                cwd(shell)
            );
            assert_eq!(program_running(shell), Some(false));
            assert!(
                foreground_name(shell).is_some_and(|n| n.eq_ignore_ascii_case("cmd.exe")),
                "{:?}",
                foreground_name(shell)
            );
            assert_eq!(foreground_command(shell), None);
            assert_eq!(cwd(shell), Some(dir.clone()));
            pty.writer
                .write_all(b"cd sub\rping -n 30 127.0.0.1\r")
                .unwrap();
            wait("ping in the foreground", &|| {
                program_running(shell) == Some(true)
            });
            println!(
                "OBSERVED: cmd running ping: name {:?} command {:?} cwd {:?}",
                foreground_name(shell),
                foreground_command(shell),
                cwd(shell)
            );
            assert!(
                foreground_name(shell).is_some_and(|n| n.eq_ignore_ascii_case("ping.exe")),
                "{:?}",
                foreground_name(shell)
            );
            assert_eq!(
                foreground_command(shell).map(|a| a[1..].to_vec()),
                Some(vec![
                    "-n".to_owned(),
                    "30".to_owned(),
                    "127.0.0.1".to_owned()
                ])
            );
            assert_eq!(cwd(shell), Some(dir.join("sub")));
            pty.control.terminate();
            let _ = pty.child.wait();
            // PowerShell: its folder is not read from the system.
            let ps = crabitty_pty::spawn(&crabitty_pty::SpawnOptions {
                command: crabitty_pty::Command {
                    program: "powershell.exe".into(),
                    args: vec!["-NoLogo".into(), "-NoProfile".into()],
                    cwd: Some(dir.clone()),
                    inherit_env: true,
                    ..crabitty_pty::Command::default()
                },
                size: crabitty_pty::WinSize {
                    cols: 80,
                    rows: 24,
                    ..crabitty_pty::WinSize::default()
                },
                ..crabitty_pty::SpawnOptions::default()
            });
            if let Ok(mut ps) = ps {
                let mut reader = ps.reader;
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    while matches!(std::io::Read::read(&mut reader, &mut buf), Ok(n) if n > 0) {}
                });
                let pid = ps.child.id();
                wait("PowerShell is seen", &|| program_running(pid).is_some());
                println!(
                    "OBSERVED: PowerShell: name {:?} cwd {:?}",
                    foreground_name(pid),
                    cwd(pid)
                );
                assert_eq!(cwd(pid), None);
                ps.control.terminate();
                let _ = ps.child.wait();
            }
            let nobody = u32::MAX - 7;
            assert_eq!(program_running(nobody), None);
            assert_eq!(foreground_name(nobody), None);
            assert_eq!(foreground_argv(nobody), None);
            assert_eq!(foreground_command(nobody), None);
            assert_eq!(cwd(nobody), None);
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// The facts of a real program on a real pseudoterminal, written to
        /// run unchanged on Linux (`/proc`) and macOS (the process table):
        /// a shell with job control runs `sleep` in the foreground, in a
        /// folder of the test's own.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[test]
        fn a_foreground_program_its_command_line_and_its_folder_are_seen() {
            use std::time::{Duration, Instant};
            let dir = std::env::temp_dir().join(format!("proc-info-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            // macOS's temporary folder is reached through a link
            // (`/var` is `/private/var`); the system names the real one.
            let dir = std::fs::canonicalize(&dir).unwrap();
            let pty = crabitty_pty::spawn(&crabitty_pty::SpawnOptions {
                command: crabitty_pty::Command {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "set -m; sleep 31; exit 0".into()],
                    cwd: Some(dir.clone()),
                    inherit_env: true,
                    ..crabitty_pty::Command::default()
                },
                size: crabitty_pty::WinSize {
                    cols: 80,
                    rows: 24,
                    ..crabitty_pty::WinSize::default()
                },
                ..crabitty_pty::SpawnOptions::default()
            })
            .unwrap();
            let shell = pty.child.id();
            assert_eq!(cwd(shell), Some(dir.clone()));
            let end = Instant::now() + Duration::from_secs(10);
            while program_running(shell) != Some(true) {
                assert!(Instant::now() < end, "sleep never came to the foreground");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(foreground_name(shell).as_deref(), Some("sleep"));
            assert_eq!(
                foreground_command(shell),
                Some(vec!["sleep".to_owned(), "31".to_owned()])
            );
            assert_eq!(foreground_argv(shell), foreground_command(shell));
            // No such process: nothing is claimed.
            let nobody = i32::MAX.unsigned_abs() - 7;
            assert_eq!(program_running(nobody), None);
            assert_eq!(foreground_name(nobody), None);
            assert_eq!(foreground_argv(nobody), None);
            assert_eq!(foreground_command(nobody), None);
            assert_eq!(cwd(nobody), None);
            pty.control.terminate();
            drop(pty);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Something that happened to a pane, delivered to the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneEvent {
    /// An engine event (title, bell, OSC 52, notifications, size, mode
    /// changes), in order.
    Engine(crabitty_vt_core::Event),
    /// The program exited; no more output will arrive.
    Exited(Option<ExitStatus>),
    /// The source failed (read error, daemon gone).
    Failed(String),
}

/// How to start a local pane.
#[derive(Clone, Debug)]
pub struct PaneOptions {
    /// The program and its environment (see [`crate::env`]).
    pub command: Command,
    /// Initial size.
    pub size: WinSize,
    /// Engine configuration (limits, policies, identity from the brand
    /// crate, theme colours).
    pub engine: crabitty_vt_core::Config,
}

/// Flags shared between a pane's threads and the UI thread.
#[derive(Debug, Default)]
struct Shared {
    /// Output arrived since the UI thread last captured.
    dirty: AtomicBool,
    /// A wake was requested and `on_wake` has not run since.
    wake_pending: AtomicBool,
    /// Any output arrived at all.
    had_output: AtomicBool,
    /// The UI thread is waiting for the terminal lock.
    ui_waiting: AtomicUsize,
    /// Bytes queued for the writer.
    queued: AtomicUsize,
    /// The reader reached end of output.
    eof: Mutex<bool>,
    eof_cv: Condvar,
    /// Plugin output taps (lines, recording): one atomic load per chunk
    /// while nobody listens.
    tap: Arc<crate::tap::Tap>,
    /// The echo of typed keys the pane expects ([`crate::echo`]), and the
    /// output its reader has read so far.
    echo: Mutex<EchoState>,
    /// The writer told the ledger of a write at least once: from then on
    /// every chunk is shown to the ledger, so that its positions follow
    /// the whole stream. Never set on a pane whose writer marks nothing
    /// (Windows, a pane over another source).
    echo_used: AtomicBool,
    /// Notified after a chunk was judged while the writer waits for the
    /// echo of a piece it wrote (macOS paces a paste), and when its write
    /// gate closes.
    echo_cv: Condvar,
    /// The writer waits on [`Shared::echo_cv`]: a chunk notifies only
    /// then.
    echo_waiting: AtomicBool,
}

/// [`Shared::echo`].
#[derive(Debug, Default)]
struct EchoState {
    ledger: crate::echo::EchoLedger,
    /// Bytes of output the reader has read (the start of the stream is
    /// 0; the prelude is not part of it).
    read: u64,
}

impl Shared {
    /// Whether the writer should read the terminal's echo settings and the
    /// output position around its writes ([`crate::echo::EchoLedger::wanted`]):
    /// never while no recording and no capture is on.
    fn echo_wanted(&self) -> bool {
        let taps = self.tap.records_or_captures();
        taps && lock(&self.echo).ledger.wanted(taps)
    }

    /// The reader read `n` more bytes of output.
    fn echo_read(&self, n: usize) {
        let mut e = lock(&self.echo);
        e.read += n as u64;
        e.ledger.read(n);
    }

    /// The bytes read so far ([`EchoState::read`]): the first half of a
    /// write's anchor, read before the bytes waiting to be read.
    fn echo_read_so_far(&self) -> u64 {
        lock(&self.echo).read
    }

    /// The writer wrote `bytes` ([`crate::echo::EchoLedger::written`]):
    /// the number of the expectation the ledger added, if any.
    fn echo_written(
        &self,
        bytes: &[u8],
        before: Option<crabitty_pty::EchoModes>,
        after: Option<crabitty_pty::EchoModes>,
        anchor: u64,
    ) -> Option<u64> {
        let now = std::time::Instant::now();
        let seq = lock(&self.echo)
            .ledger
            .written(bytes, before, after, anchor, now);
        self.echo_used.store(true, Ordering::Release);
        seq
    }

    /// The parser judged a chunk: a writer that waits for echo looks
    /// again. The ledger changed under the lock and the writer looks under
    /// it, so a writer that began to wait after the change sees it.
    fn echo_judged(&self) {
        if self.echo_waiting.load(Ordering::SeqCst) {
            self.echo_cv.notify_all();
        }
    }
}

/// Feeds bytes from a source into a pane's engine: the IO path shared by
/// the local PTY's IO thread and any other [`PaneSource`] (Phase 5 attach
/// client, tests). Lives on the source's reader thread.
pub struct PaneInput {
    terminal: Arc<Mutex<Terminal>>,
    shared: Arc<Shared>,
    events: Sender<PaneEvent>,
    waker: Arc<dyn Waker>,
    replies: Box<dyn FnMut(Vec<u8>) + Send>,
    reply_buf: Vec<u8>,
    event_buf: Vec<crabitty_vt_core::Event>,
    /// What the engine recorded for capture in the chunk being fed
    /// (reused).
    marks: Vec<crate::capture::CaptureMark>,
    seen_output: bool,
    /// Inline-image decode jobs (`crate::images`).
    images: crate::images::ImageGlue,
    /// The record ring of a streamed pane (remote-sessions spec 6.5).
    stream: Option<Arc<crate::stream::StreamTap>>,
    /// Parsing panicked: the pane reported [`PaneEvent::Failed`] and
    /// discards further output.
    failed: bool,
    /// What leaving the echo of typed keys out of the taps needs between
    /// chunks.
    echo: EchoCut,
    /// Tests: a chunk containing this byte panics under the terminal lock.
    #[cfg(test)]
    panic_on: Option<u8>,
}

/// [`PaneInput::echo`]: the output position and the prompt-mark phase at
/// the next chunk, the byte ranges of the chunk being fed that are echo,
/// and reused buffers.
#[derive(Debug, Default)]
struct EchoCut {
    /// The output position of the next chunk of the program's output (the
    /// reader's count of the same bytes: [`EchoState::read`]).
    pos: u64,
    /// Where the prompt marks said the stream was at the next chunk.
    phase: crate::echo::Phase,
    /// The prompt marks of the chunk being fed, in order.
    marks: Vec<crate::echo::PromptMark>,
    /// The ranges of the chunk being fed to leave out (in order, without
    /// overlaps, inside the chunk).
    holes: Vec<std::ops::Range<usize>>,
    /// The chunk without its holes, for the capture.
    kept: Vec<u8>,
    /// The bytes being fed are the prelude, not the program's output.
    prelude: bool,
    /// When the reader read the bytes being fed (`None`: now).
    read_at: Option<std::time::Instant>,
    /// Tests: the holes of the next chunk, in place of the ledger's.
    #[cfg(test)]
    injected: Option<Vec<std::ops::Range<usize>>>,
}

impl std::fmt::Debug for PaneInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneInput").finish_non_exhaustive()
    }
}

impl PaneInput {
    /// Parses `bytes` (callers pass at most [`READ_CHUNK`] at a time),
    /// forwards replies and events, and wakes the UI thread.
    ///
    /// A streamed pane appends each chunk as a `Data` record, then any
    /// stalled-upload abort as `ImageUploadAborted` and, every
    /// [`DIGEST_EVERY`](crate::stream::DIGEST_EVERY) bytes, a `Digest`, all
    /// in the lock hold that advances the engine (spec 6.5, 6.6).
    ///
    /// A panic while parsing is caught here: the pane posts
    /// [`PaneEvent::Failed`] once and discards all later output (the
    /// source keeps being drained, so its program never blocks on a full
    /// terminal). Other panes and the process are unaffected; the terminal
    /// lock, poisoned by the panic, is recovered by every user.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || self.failed {
            return;
        }
        if !self.seen_output {
            self.seen_output = true;
            crate::trace::mark_once("first_pty_output");
        }
        for chunk in bytes.chunks(READ_CHUNK) {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.feed_chunk(chunk);
            }));
            if let Err(payload) = r {
                self.failed = true;
                self.reply_buf.clear();
                self.event_buf.clear();
                self.post(PaneEvent::Failed(panic_message(payload.as_ref())));
                return;
            }
        }
    }

    fn feed_chunk(&mut self, chunk: &[u8]) {
        let tapped = self.shared.tap.active();
        let (lines, capture) = {
            let mut t = lock(&self.terminal);
            // Read under this lock hold: capture switched on in between
            // started from the engine's state after the previous chunk.
            let capture = if tapped {
                self.shared.tap.capture_handle().map(|c| (c, t.size()))
            } else {
                None
            };
            if let Some(s) = &self.stream {
                s.append(&Record::Data(chunk));
            }
            #[cfg(test)]
            if let Some(b) = self.panic_on
                && chunk.contains(&b)
            {
                panic!("injected parser panic");
            }
            t.advance(chunk);
            t.take_replies(&mut self.reply_buf);
            self.event_buf.extend(t.drain_events());
            let aborted = self.images.after_advance(&mut t);
            if let Some(s) = &self.stream {
                if aborted {
                    s.append(&Record::ImageUploadAborted);
                }
                if s.digest_due() {
                    s.append(&Record::Digest(t.digest()));
                }
            }
            let lines = if tapped {
                self.shared.tap.collect(&t)
            } else {
                (Vec::new(), 0)
            };
            // What the engine recorded for capture, copied out of the lock.
            let capture = capture.map(|(c, size)| {
                let k = crate::capture::Chunk::of(&t, (size.cols, size.rows));
                self.marks.clear();
                self.marks.extend_from_slice(k.marks);
                (c, k.size, k.overflow, k.last_ground, k.ground)
            });
            (lines, capture)
        };
        // The terminal's echo of typed keys in this chunk, left out of the
        // recording and the capture (`crate::echo`); the engine, the record
        // ring, the lines and session clients have the chunk whole.
        self.echo_holes(chunk);
        if tapped {
            // After the terminal lock: a recording sink may take it.
            self.shared.tap.record_parts(chunk, &self.echo.holes);
        }
        self.shared.tap.deliver(&lines);
        if let Some((c, size, overflow, last_ground, ground)) = capture {
            let holes = &self.echo.holes;
            let (bytes, last_ground) = if holes.is_empty() {
                (chunk, last_ground)
            } else {
                echo_cut::keep(chunk, holes, &mut self.echo.kept);
                echo_cut::shift_marks(&mut self.marks, holes);
                (
                    &self.echo.kept[..],
                    last_ground.map(|o| echo_cut::shift(o, holes)),
                )
            };
            let k = crate::capture::Chunk {
                size,
                marks: &self.marks,
                overflow,
                last_ground,
                ground,
            };
            c.feed(bytes, &k);
        }
        self.images.dispatch();
        // Set after parsing, so a frame that sees the flag shows output.
        self.shared.had_output.store(true, Ordering::Release);
        if !self.reply_buf.is_empty() {
            (self.replies)(std::mem::take(&mut self.reply_buf));
        }
        for e in self.event_buf.drain(..) {
            let _ = self.events.send(PaneEvent::Engine(e));
        }
        self.shared.dirty.store(true, Ordering::Release);
        self.wake();
        // Let a waiting UI thread take the lock first.
        let mut spins = 0;
        while self.shared.ui_waiting.load(Ordering::Acquire) > 0 && spins < 1000 {
            std::thread::yield_now();
            spins += 1;
        }
    }

    /// Fills `self.echo.holes` with the ranges of `chunk` (just parsed;
    /// its events are in `event_buf`) that are the terminal's echo of
    /// typed keys, and moves the output position and the prompt-mark
    /// phase past it. Asks the ledger only on a pane whose writer told it
    /// of a write; the prelude is not output and is never cut.
    fn echo_holes(&mut self, chunk: &[u8]) {
        let e = &mut self.echo;
        e.holes.clear();
        if e.prelude {
            return;
        }
        let pos = e.pos;
        e.pos += chunk.len() as u64;
        let phase = e.phase;
        e.marks.clear();
        for ev in &self.event_buf {
            if let crabitty_vt_core::Event::PromptMark { kind, .. } = ev {
                e.marks.push(echo_cut::prompt_mark(*kind));
            }
        }
        e.phase = echo_cut::phase_after(phase, &e.marks);
        #[cfg(test)]
        if let Some(h) = e.injected.take() {
            e.holes = h;
            echo_cut::clean(&mut e.holes, chunk.len());
            return;
        }
        if !self.shared.echo_used.load(Ordering::Acquire) {
            return;
        }
        let now = e.read_at.unwrap_or_else(std::time::Instant::now);
        lock(&self.shared.echo)
            .ledger
            .holes(chunk, pos, phase, &e.marks, now, &mut e.holes);
        self.shared.echo_judged();
        // The ledger promises ordered ranges inside the chunk; the
        // recording and the capture leave out the same bytes either way.
        echo_cut::clean(&mut e.holes, chunk.len());
    }

    /// [`feed`](Self::feed) of bytes the reader read at `at` (the ledger
    /// judges how long an echo took from then, not from when the parser
    /// got to them).
    pub(crate) fn feed_read_at(&mut self, bytes: &[u8], at: std::time::Instant) {
        self.echo.read_at = Some(at);
        self.feed(bytes);
        self.echo.read_at = None;
    }

    /// Tests: the next chunk leaves out `holes` from the recording and the
    /// capture, as if the ledger had named them.
    #[cfg(test)]
    pub(crate) fn inject_echo_holes(&mut self, holes: Vec<std::ops::Range<usize>>) {
        self.echo.injected = Some(holes);
    }

    /// Feeds output that is not the program's, before the program's own
    /// (a resurrected pane's saved scrollback, remote-sessions spec 5.10;
    /// [`crate::restore::styled_rows`]): parsed and, on a streamed pane,
    /// recorded exactly as [`feed`](Self::feed) does, so every mirror and
    /// every later snapshot shows it, but it does not count as the
    /// program's first output ([`Pane::had_output`] stays as it was).
    /// The bytes should hold no queries: replies go to the program.
    pub fn feed_prelude(&mut self, bytes: &[u8]) {
        let had = self.shared.had_output.load(Ordering::Acquire);
        let seen = std::mem::replace(&mut self.seen_output, true);
        self.echo.prelude = true;
        self.feed(bytes);
        self.echo.prelude = false;
        self.seen_output = seen;
        self.shared.had_output.store(had, Ordering::Release);
    }

    /// Whether parsing panicked and the pane failed (see
    /// [`feed`](Self::feed)).
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Makes a chunk containing `byte` panic under the terminal lock
    /// (tests of the panic isolation).
    #[cfg(test)]
    pub(crate) fn inject_panic_on(&mut self, byte: u8) {
        self.panic_on = Some(byte);
    }

    /// Shortens the stalled-upload timeout (tests).
    #[cfg(test)]
    pub(crate) fn set_upload_stall(&mut self, stall: Duration) {
        self.images.set_stall(stall);
    }

    /// The engine changed outside [`feed`](Self::feed) (a mirror applied a
    /// resize, a snapshot, a history page or image data; remote-sessions
    /// spec 6.5 to 6.7): hands newly runnable image decodes to the decoder,
    /// marks the pane dirty and wakes the UI thread so the next frame draws
    /// the change.
    pub fn engine_changed(&mut self) {
        {
            let mut t = lock(&self.terminal);
            let _ = self.images.after_advance(&mut t);
        }
        self.images.dispatch();
        self.shared.dirty.store(true, Ordering::Release);
        self.wake();
    }

    /// Reports that the source ended: no more bytes will come.
    pub fn end_of_output(&mut self) {
        *lock(&self.shared.eof) = true;
        self.shared.eof_cv.notify_all();
    }

    /// Reports an event that is not from the engine (exit, failure).
    pub fn post(&mut self, event: PaneEvent) {
        let _ = self.events.send(event);
        self.wake();
    }

    fn wake(&self) {
        if !self.shared.wake_pending.swap(true, Ordering::AcqRel) {
            self.waker.wake();
        }
    }
}

/// The text of a caught panic, for [`PaneEvent::Failed`]: its message
/// when it has one (control characters removed, at most 256 characters).
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    let what = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown");
    let clean: String = what.chars().filter(|c| !c.is_control()).take(256).collect();
    format!("the pane's parser failed: {clean}")
}

/// Leaving byte ranges (the terminal's echo of typed keys,
/// [`crate::echo`]) out of a chunk for the capture, and following the
/// prompt marks for the ledger.
pub(crate) mod echo_cut {
    use std::ops::Range;

    use crabitty_vt_core::grid::PromptKind;

    use crate::capture::CaptureMark;
    use crate::echo::{Phase, PromptMark};

    /// Keeps only the ranges that are in order, do not overlap, are not
    /// empty and lie inside a chunk of `len` bytes (the rule
    /// [`Tap::record_parts`](crate::tap::Tap::record_parts) applies), so
    /// that the recording and the capture leave out the same bytes.
    pub(crate) fn clean(holes: &mut Vec<Range<usize>>, len: usize) {
        let mut at = 0;
        holes.retain(|h| {
            let ok = h.start >= at && h.start < h.end && h.end <= len;
            if ok {
                at = h.end;
            }
            ok
        });
    }

    /// `chunk` without `holes` (as [`clean`] leaves them) into `out`.
    pub(crate) fn keep(chunk: &[u8], holes: &[Range<usize>], out: &mut Vec<u8>) {
        out.clear();
        let mut at = 0;
        for h in holes {
            out.extend_from_slice(&chunk[at..h.start]);
            at = h.end;
        }
        out.extend_from_slice(&chunk[at..]);
    }

    /// Where offset `o` of the chunk lands once `holes` are left out: `o`
    /// less the bytes of the holes before it. An offset inside a hole
    /// lands where the hole was.
    pub(crate) fn shift(o: usize, holes: &[Range<usize>]) -> usize {
        let gone: usize = holes.iter().map(|h| o.min(h.end) - o.min(h.start)).sum();
        o - gone
    }

    /// The offsets of the engine's capture marks moved as [`shift`] moves
    /// them.
    pub(crate) fn shift_marks(marks: &mut [CaptureMark], holes: &[Range<usize>]) {
        for m in marks {
            match m {
                CaptureMark::Prompt { before, after, .. }
                | CaptureMark::Screen { before, after, .. } => {
                    *before = before.map(|o| shift(o, holes));
                    *after = shift(*after, holes);
                }
            }
        }
    }

    /// The ledger's name of an OSC 133 mark.
    pub(crate) fn prompt_mark(kind: PromptKind) -> PromptMark {
        match kind {
            PromptKind::PromptStart => PromptMark::PromptStart,
            PromptKind::CommandStart => PromptMark::CommandStart,
            PromptKind::OutputStart => PromptMark::OutputStart,
            PromptKind::CommandEnd => PromptMark::CommandEnd,
        }
    }

    /// Where the stream is after `marks`, from `phase`.
    pub(crate) fn phase_after(phase: Phase, marks: &[PromptMark]) -> Phase {
        marks.last().map_or(phase, |m| match m {
            PromptMark::PromptStart => Phase::Prompt,
            PromptMark::CommandStart => Phase::CommandLine,
            PromptMark::OutputStart => Phase::Output,
            PromptMark::CommandEnd => Phase::Ended,
        })
    }
}

/// The source of [`Pane::message`]: no program; input and replies are
/// dropped.
#[derive(Debug)]
struct MessageSource;

impl PaneSource for MessageSource {
    fn write(&self, _: Vec<u8>) {}
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }
}

/// A pane's input path ([`Pane::input_handle`]). Cheap to clone; every
/// method is non-blocking.
#[derive(Clone)]
pub struct PaneInputHandle {
    source: Arc<dyn PaneSource>,
    shared: Arc<Shared>,
    /// The pane has a connection's fact ([`PaneLaunch::remote`]).
    via: bool,
}

impl std::fmt::Debug for PaneInputHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneInputHandle").finish_non_exhaustive()
    }
}

impl PaneInputHandle {
    /// Queues input bytes for the program ([`PaneSource::write`]).
    pub fn write(&self, bytes: Vec<u8>) {
        if self.via && bytes.contains(&b'\r') {
            self.shared.tap.enter_typed();
        }
        self.source.write(bytes);
    }

    /// Bytes queued for the program and not yet written
    /// ([`Pane::queued_input_bytes`]).
    pub fn queued(&self) -> usize {
        self.shared.queued.load(Ordering::Acquire)
    }
}

/// One terminal and its source.
pub struct Pane {
    terminal: Arc<Mutex<Terminal>>,
    source: Arc<dyn PaneSource>,
    events: Receiver<PaneEvent>,
    shared: Arc<Shared>,
    waker: Arc<dyn Waker>,
    relay: Arc<RelayWaker>,
    launch: PaneLaunch,
    /// The pane was started with a command line of its own in place of its
    /// profile's program ([`Pane::custom_program`]).
    custom_program: bool,
    /// The command line the pane was started with in place of its
    /// profile's program ([`Pane::started_with`]); empty without one.
    started_with: Vec<std::ffi::OsString>,
    /// The record ring of a streamed pane.
    stream: Option<Arc<crate::stream::StreamTap>>,
    /// The state of a local PTY pane ([`gated::start`]).
    gated: Option<Arc<gated::Live>>,
    /// The kept-text flag ([`Pane::kept_mark`]); never made while kept
    /// text is off.
    kept: std::sync::OnceLock<Arc<crate::kept_text::ChangeMark>>,
}

/// How a pane was started: its profile and whether shell integration was
/// injected (daily-driver spec sections 7 and 8). Set by whoever builds the
/// pane's command ([`Startup::spawn_pane`](crate::Startup::spawn_pane),
/// [`crate::instance::spawn_request`], or a custom spawner through
/// [`Pane::set_launch`]); the window keeps it per pane.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneLaunch {
    /// The profile it was started with (user name or `auto:` id).
    pub profile: Option<String>,
    /// Our integration script was injected (`env::PaneCommand::integrated`),
    /// so prompt marks are expected. Without it the prompt actions say
    /// that they need shell integration.
    pub integrated: bool,
    /// Why integration was wanted but could not be prepared (shown once
    /// per process as a banner; the pane started without it).
    pub integration_error: Option<String>,
    /// Another start-up problem the window shows as a warning banner (an
    /// unknown `--profile`, which falls back to the default).
    pub warning: Option<String>,
    /// The file name of the program the pane runs (the tab title's last
    /// fallback, spec section 3.7), control characters removed; empty when
    /// the spawner did not say.
    pub program: String,
    /// The secret the shell's job reports must carry
    /// (`docs/specs/background-tasks.md` 7.2); `None`: the pane reports no
    /// jobs. Its `Debug` form hides the value.
    pub jobs_token: Option<crate::jobs::JobsToken>,
    /// The connection the terminal started in this pane because a plugin
    /// asked for it (`env::PaneCommand::remote`): known from the launch,
    /// never learnt from output. `None` for every other pane.
    pub remote: Option<crate::remote_launch::RemoteLaunch>,
}

impl PaneLaunch {
    /// The file name of `program` as a tab title fallback: the last path
    /// component (either separator, so a Windows path from any host
    /// works), control characters removed.
    pub fn program_name(program: &std::ffi::OsStr) -> String {
        let s = program.to_string_lossy();
        let name = s.rsplit(['/', '\\']).next().unwrap_or_default();
        name.chars().filter(|c| !c.is_control()).collect()
    }
}

/// Forwards wakes to a waker that can be replaced (a tab moved to another
/// window wakes that window from then on).
struct RelayWaker(Mutex<Arc<dyn Waker>>);

impl Waker for RelayWaker {
    fn wake(&self) {
        let w = lock(&self.0).clone();
        w.wake();
    }
}

impl std::fmt::Debug for Pane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pane").finish_non_exhaustive()
    }
}

/// Locks, recovering from a poisoned lock (a panic on another thread must
/// not take the window down with it).
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A UI-thread lock on the terminal that makes the IO thread yield to it.
#[derive(Debug)]
pub struct TerminalGuard<'a> {
    guard: MutexGuard<'a, Terminal>,
}

impl std::ops::Deref for TerminalGuard<'_> {
    type Target = Terminal;
    fn deref(&self) -> &Terminal {
        &self.guard
    }
}

impl std::ops::DerefMut for TerminalGuard<'_> {
    fn deref_mut(&mut self) -> &mut Terminal {
        &mut self.guard
    }
}

impl Pane {
    /// Tests: how many expected echoes the pane's ledger matched and how
    /// many it gave up on (`crate::echo::EchoLedger::counters`). Only the
    /// real-terminal tests ask, and those run on Unix.
    #[cfg(all(test, unix))]
    pub(crate) fn echo_counters(&self) -> (u64, u64) {
        lock(&self.shared.echo).ledger.counters()
    }

    /// Spawns the program on a direct PTY and starts the pane's threads.
    /// Called as early as possible during startup, in parallel with
    /// toolkit initialisation (renderer spec section 12).
    pub fn spawn_local(options: PaneOptions, waker: Arc<dyn Waker>) -> Result<Self, CoreError> {
        Self::spawn_pty(options, waker, None, &[])
    }

    /// [`Pane::spawn_local`] whose engine first parses `prelude`, so the
    /// program's first output lands below it.
    pub fn spawn_local_with_prelude(
        options: PaneOptions,
        waker: Arc<dyn Waker>,
        prelude: &[u8],
    ) -> Result<Self, CoreError> {
        Self::spawn_pty(options, waker, None, prelude)
    }

    fn spawn_pty(
        options: PaneOptions,
        waker: Arc<dyn Waker>,
        ring: Option<crate::stream::RingConfig>,
        prelude: &[u8],
    ) -> Result<Self, CoreError> {
        let mut engine = options.engine;
        engine.size = crabitty_vt_core::Size::new(options.size.cols, options.size.rows);
        engine.role = EngineRole::Owner;
        let mut terminal = Terminal::new(engine);
        // The secret the shell signs its marks with, before any output.
        terminal.set_mark_key(crate::integration::mark_key(&options.command.env).as_deref());
        let spawn = crabitty_pty::SpawnOptions {
            command: options.command,
            size: options.size,
            conpty: crabitty_pty::ConptySource::Auto,
        };
        // Windows: every pane is kept by a pane host when the host program
        // is there, so that it can be handed to another process; without
        // it (a build without the host, some tests) the pane is started
        // here and can never be.
        #[cfg(windows)]
        let (pty, hosted) = {
            // The host program is looked for here, not left to
            // `spawn_hosted`: that starts the pane in this process when
            // there is none (or hosts are turned off) and does not say so.
            let off = std::env::var_os(crabitty_pty::hosted::host_switch_variable())
                .is_some_and(|v| v.eq_ignore_ascii_case("off"));
            let host = if off {
                None
            } else {
                crabitty_pty::hosted::host_program()
            };
            match host.map(|h| crabitty_pty::hosted::spawn_hosted_at(&spawn, &h)) {
                Some(Ok(pty)) => (pty, true),
                // No host program, or the host could not be started or
                // did not answer: the pane must still open. It is started
                // here and can never be given to another process (the
                // window says so when it is asked to become a session). A
                // failed hosted start leaves nothing running: the host
                // ends its program when it ends.
                other => {
                    crate::trace::mark_with(
                        "pane_host_unused",
                        &[crate::trace::Field::Bool("missing", other.is_none())],
                    );
                    (crabitty_pty::spawn(&spawn)?, false)
                }
            }
        };
        #[cfg(not(windows))]
        let pty = crabitty_pty::spawn(&spawn)?;
        let (pane, live) = gated::start(
            pty,
            terminal,
            waker,
            ring,
            options.size,
            prelude,
            Vec::new(),
        )
        .map_err(|e| CoreError::Pty(crabitty_pty::PtyError::Io(e)))?;
        #[cfg(windows)]
        if !hosted {
            live.not_movable();
        }
        #[cfg(not(windows))]
        drop(live);
        crate::trace::mark_with("pty_spawned", &[crate::trace::Field::Str("thread", "pty")]);
        Ok(pane)
    }

    /// A pane that runs no program and only shows `text` (renderer spec
    /// section 8.5: a spawn failure shows the error in the window instead
    /// of closing it). `text` is parsed by a fresh engine of `engine`'s
    /// configuration, so it may carry SGR colours and line ends (`\r\n`).
    /// Input is discarded. The pane reports [`PaneEvent::Failed`] with
    /// `status` once, so the window shows `status` in its banner and
    /// closes on the next key press. No thread is started.
    pub fn message(
        text: &str,
        status: &str,
        engine: crabitty_vt_core::Config,
        waker: Arc<dyn Waker>,
    ) -> Self {
        let (pane, mut input) =
            Self::from_source(Terminal::new(engine), Arc::new(MessageSource), waker);
        input.feed(text.as_bytes());
        input.post(PaneEvent::Failed(status.to_owned()));
        input.end_of_output();
        pane
    }

    /// A pane over any [`PaneSource`] (Phase 5 attach client, tests). The
    /// returned [`PaneInput`] feeds the source's output into the engine;
    /// engine replies go to `source.write` (the engine discards them itself
    /// when `terminal` was configured as a mirror).
    pub fn from_source(
        terminal: Terminal,
        source: Arc<dyn PaneSource>,
        waker: Arc<dyn Waker>,
    ) -> (Self, PaneInput) {
        let replies = {
            let s = source.clone();
            Box::new(move |b: Vec<u8>| s.write(b))
        };
        Self::assemble(
            terminal,
            source,
            Arc::new(Shared::default()),
            waker,
            replies,
            None,
        )
    }

    /// [`Pane::from_source`] with a record ring: every engine change made
    /// through the returned [`PaneInput`] and the pane's recorded methods
    /// is appended to it (spec 6.5). The daemon's own panes use
    /// [`Pane::spawn_streamed`]; this serves other sources and tests.
    pub fn from_source_streamed(
        terminal: Terminal,
        source: Arc<dyn PaneSource>,
        waker: Arc<dyn Waker>,
        ring: crate::stream::RingConfig,
    ) -> (Self, PaneInput) {
        let replies = {
            let s = source.clone();
            Box::new(move |b: Vec<u8>| s.write(b))
        };
        Self::assemble(
            terminal,
            source,
            Arc::new(Shared::default()),
            waker,
            replies,
            Some(Arc::new(crate::stream::StreamTap::new(ring))),
        )
    }

    fn assemble(
        terminal: Terminal,
        source: Arc<dyn PaneSource>,
        shared: Arc<Shared>,
        waker: Arc<dyn Waker>,
        replies: Box<dyn FnMut(Vec<u8>) + Send>,
        stream: Option<Arc<crate::stream::StreamTap>>,
    ) -> (Self, PaneInput) {
        let relay = Arc::new(RelayWaker(Mutex::new(waker)));
        let waker: Arc<dyn Waker> = relay.clone();
        let terminal = Arc::new(Mutex::new(terminal));
        let (etx, erx) = mpsc::channel();
        let images = {
            let shared = shared.clone();
            let waker = waker.clone();
            crate::images::ImageGlue::new(
                &terminal,
                &source,
                Arc::new(move || {
                    shared.dirty.store(true, Ordering::Release);
                    if !shared.wake_pending.swap(true, Ordering::AcqRel) {
                        waker.wake();
                    }
                }),
            )
        };
        let input = PaneInput {
            terminal: terminal.clone(),
            shared: shared.clone(),
            events: etx,
            waker: waker.clone(),
            replies,
            reply_buf: Vec::new(),
            event_buf: Vec::new(),
            marks: Vec::new(),
            seen_output: false,
            images,
            stream: stream.clone(),
            failed: false,
            echo: EchoCut::default(),
            #[cfg(test)]
            panic_on: None,
        };
        (
            Self {
                terminal,
                source,
                events: erx,
                shared,
                waker,
                relay,
                launch: PaneLaunch::default(),
                custom_program: false,
                started_with: Vec::new(),
                stream,
                gated: None,
                kept: std::sync::OnceLock::new(),
            },
            input,
        )
    }

    /// The engine. Lock it briefly: the IO thread holds it while parsing at
    /// most 64 KiB, the renderer while capturing damaged rows. Prefer
    /// [`Pane::lock`] on the UI thread.
    pub fn terminal(&self) -> &Arc<Mutex<Terminal>> {
        &self.terminal
    }

    /// Locks the engine from the UI thread; the IO thread yields to it
    /// between chunks.
    pub fn lock(&self) -> TerminalGuard<'_> {
        self.shared.ui_waiting.fetch_add(1, Ordering::AcqRel);
        let guard = lock(&self.terminal);
        self.shared.ui_waiting.fetch_sub(1, Ordering::AcqRel);
        TerminalGuard { guard }
    }

    /// Queues input bytes.
    pub fn write(&self, bytes: Vec<u8>) {
        // A pane connected by the terminal: an Enter typed is where its
        // capture cuts while no marks come (the boundary only).
        if self.launch.remote.is_some() && bytes.contains(&b'\r') {
            self.shared.tap.enter_typed();
        }
        self.source.write(bytes);
    }

    /// The pane's input path on its own (remote-sessions spec 3.3): a
    /// session daemon's connection readers hand client input to it without
    /// locking or owning the pane (a `Pane` is not `Sync`), and read how
    /// many bytes still wait for the program's writer.
    pub fn input_handle(&self) -> PaneInputHandle {
        PaneInputHandle {
            source: self.source.clone(),
            shared: self.shared.clone(),
            via: self.launch.remote.is_some(),
        }
    }

    /// Resizes the source. The caller resizes the engine first, under the
    /// lock, so output produced after `SIGWINCH` is parsed at the new size.
    pub fn resize(&self, size: WinSize) {
        self.source.resize(size);
    }

    /// A local pane whose engine changes are also appended, as records of
    /// the remote-sessions stream (spec 6.5), to an output ring under the
    /// same terminal-lock hold: the daemon's panes. Threads, flow and the
    /// engine role are those of [`Pane::spawn_local`]. Resize such a pane
    /// with [`Pane::resize_recorded`] only: an engine change made through
    /// [`Pane::lock`] is not recorded and would make mirrors diverge.
    pub fn spawn_streamed(
        options: PaneOptions,
        waker: Arc<dyn Waker>,
        ring: crate::stream::RingConfig,
    ) -> Result<Self, CoreError> {
        Self::spawn_streamed_with_prelude(options, waker, ring, &[])
    }

    /// [`Pane::spawn_streamed`] whose engine first parses `prelude` (a
    /// resurrected pane's saved scrollback, remote-sessions spec 5.10):
    /// recorded in the ring before any byte of the program, so the
    /// program's first output always lands below it and a client that
    /// attaches later sees the same (see [`PaneInput::feed_prelude`]).
    pub fn spawn_streamed_with_prelude(
        options: PaneOptions,
        waker: Arc<dyn Waker>,
        ring: crate::stream::RingConfig,
        prelude: &[u8],
    ) -> Result<Self, CoreError> {
        Self::spawn_pty(options, waker, Some(ring), prelude)
    }

    /// The pane's record ring, when it was spawned streamed.
    pub fn stream(&self) -> Option<&Arc<crate::stream::StreamTap>> {
        self.stream.as_ref()
    }

    /// The engine's state, its state-affecting parameters and the stream
    /// position it reflects, all under one lock hold (spec 6.5): replaying
    /// the ring's records from that position onto a restore of the state
    /// gives the engine's later states exactly. The position is 0 for a
    /// pane that is not streamed.
    pub fn snapshot(
        &self,
        options: &crabitty_vt_core::snapshot::SaveOptions,
    ) -> (
        crabitty_vt_core::snapshot::SavedState,
        crabitty_vt_core::EngineParams,
        u64,
    ) {
        let t = self.lock();
        let seq = self.stream.as_ref().map_or(0, |s| s.head());
        (t.save_state(options), t.engine_params(), seq)
    }

    /// Resizes the engine and sets its cell pixels (the pixel size divided
    /// by the cells; 0 when unknown), appends `Resized` (the size the
    /// engine adopted, after its clamping) and `Digest` records under the
    /// same lock hold, then resizes the PTY (spec 6.5, 6.6). On a pane
    /// that is not streamed: the engine and PTY resize alone.
    pub fn resize_recorded(&self, size: WinSize) {
        {
            let mut t = self.lock();
            t.resize(crabitty_vt_core::Size::new(size.cols, size.rows));
            let cell = |px: u16, n: u16| px.checked_div(n).unwrap_or(0);
            let (cell_w, cell_h) = (
                cell(size.pixel_width, size.cols),
                cell(size.pixel_height, size.rows),
            );
            t.set_cell_pixels(cell_w, cell_h);
            if let Some(s) = &self.stream {
                let adopted = t.size();
                s.append(&Record::Resized {
                    cols: adopted.cols,
                    rows: adopted.rows,
                    cell_w,
                    cell_h,
                });
                s.append(&Record::Digest(t.digest()));
            }
        }
        self.resize(size);
    }

    /// Appends a `Digest` record of the engine now (spec 6.6; a client's
    /// request). Does nothing on a pane that is not streamed.
    pub fn append_digest(&self) {
        if let Some(s) = &self.stream {
            let t = self.lock();
            s.append(&Record::Digest(t.digest()));
        }
    }

    /// Whether the window decides this pane's grid size
    /// ([`PaneSource::owns_geometry`]).
    pub fn owns_geometry(&self) -> bool {
        self.source.owns_geometry()
    }

    /// The next event, if any. Never blocks.
    pub fn try_event(&self) -> Option<PaneEvent> {
        self.events.try_recv().ok()
    }

    /// Ends the pane.
    pub fn terminate(&self) {
        self.source.terminate();
    }

    /// Whether output arrived since the last [`Pane::take_dirty`].
    pub fn is_dirty(&self) -> bool {
        self.shared.dirty.load(Ordering::Acquire)
    }

    /// Clears and returns the dirty flag (the UI thread, before capture).
    /// Output taken here also marks the pane's kept text as changed, when
    /// it has a flag ([`Pane::kept_mark`]).
    pub fn take_dirty(&self) -> bool {
        let dirty = self.shared.dirty.swap(false, Ordering::AcqRel);
        if dirty && let Some(mark) = self.kept.get() {
            mark.mark();
        }
        dirty
    }

    /// The pane's kept-text flag, made with `store` the first time: set
    /// whenever its window takes output ([`Pane::take_dirty`]) and cleared
    /// when the store saves the pane (`docs/specs/window-restore.md` 22.4).
    /// A pane keeps the same flag for its life.
    pub fn kept_mark(
        &self,
        store: &crate::kept_text::KeptText,
    ) -> Arc<crate::kept_text::ChangeMark> {
        self.kept.get_or_init(|| store.new_mark()).clone()
    }

    /// Marks the pane's kept text as changed when output arrived that its
    /// window has not taken yet (a quit saves it).
    pub fn mark_untaken_output(&self) {
        if self.is_dirty()
            && let Some(mark) = self.kept.get()
        {
            mark.mark();
        }
    }

    /// Whether the program has written anything yet.
    pub fn had_output(&self) -> bool {
        self.shared.had_output.load(Ordering::Acquire)
    }

    /// Re-arms the wake-up: called at the start of `on_wake`, so the next
    /// output or event wakes the UI thread again.
    pub fn wake_handled(&self) {
        self.shared.wake_pending.store(false, Ordering::Release);
    }

    /// The waker the pane wakes the UI thread with.
    pub fn waker(&self) -> &Arc<dyn Waker> {
        &self.waker
    }

    /// Sends the pane's wakes (output, events, exit, search results) to
    /// `waker` from now on, and wakes it once (a tab moved to another
    /// window).
    pub fn set_waker(&self, waker: Arc<dyn Waker>) {
        *lock(&self.relay.0) = waker;
        self.shared.wake_pending.store(false, Ordering::Release);
        self.waker.wake();
    }

    /// The source's role.
    pub fn engine_role(&self) -> EngineRole {
        self.source.engine_role()
    }

    /// Bytes queued for the program and not yet written.
    pub fn queued_input_bytes(&self) -> usize {
        self.shared.queued.load(Ordering::Acquire)
    }

    /// The pane's own program's process id ([`PaneSource::process_id`]).
    pub fn process_id(&self) -> Option<u32> {
        self.source.process_id()
    }

    /// Whether another program runs in the foreground
    /// ([`PaneSource::program_running`]).
    pub fn program_running(&self) -> Option<bool> {
        self.source.program_running()
    }

    /// The program's working directory ([`PaneSource::process_cwd`]).
    pub fn process_cwd(&self) -> Option<std::path::PathBuf> {
        self.source.process_cwd()
    }

    /// A reader of the program's working directory that does not keep the
    /// pane alive: the window registry asks it at each write, off the UI
    /// thread, and gets `None` once the pane is gone.
    pub fn folder_probe(&self) -> crate::window_registry::FolderProbe {
        let source = Arc::downgrade(&self.source);
        crate::window_registry::FolderProbe::new(move || source.upgrade()?.process_cwd())
    }

    /// The pane was started with a command line of its own (`-e`) in place
    /// of its profile's program. The command itself is not kept.
    pub fn custom_program(&self) -> bool {
        self.custom_program
    }

    /// Records that the pane runs a command line of its own (the core's
    /// spawn paths set it; custom spawners may).
    pub fn set_custom_program(&mut self, custom: bool) {
        self.custom_program = custom;
    }

    /// The command line the pane was started with in place of its
    /// profile's program; `None` for a pane of its profile's program.
    /// Only a saved layout that was asked to hold the commands reads it.
    pub fn started_with(&self) -> Option<&[std::ffi::OsString]> {
        (!self.started_with.is_empty()).then_some(self.started_with.as_slice())
    }

    /// Records the command line the pane was started with; an empty one
    /// says it runs its profile's program. Sets
    /// [`custom_program`](Self::custom_program) to match.
    pub fn set_started_with(&mut self, command: &[std::ffi::OsString]) {
        self.started_with = command.to_vec();
        self.custom_program = !command.is_empty();
    }

    /// The command name of the program in the terminal's foreground (the
    /// leader of its foreground process group; the pane's own program when
    /// nothing else runs). `None` where the system does not tell it (no
    /// process id, or neither Linux nor macOS). The program chose it:
    /// untrusted.
    pub fn foreground_name(&self) -> Option<String> {
        proc_info::foreground_name(self.process_id()?)
    }

    /// What the pane's shell runs in its foreground, if it runs
    /// something: the program's own account of itself, untrusted.
    pub fn foreground_command(&self) -> Option<Vec<String>> {
        proc_info::foreground_command(self.process_id()?)
    }

    /// How the pane was started.
    pub fn launch(&self) -> &PaneLaunch {
        &self.launch
    }

    /// Records how the pane was started (custom spawners; the core's own
    /// spawn paths set it).
    pub fn set_launch(&mut self, launch: PaneLaunch) {
        // The capture of a pane with a connection's fact keeps what lies
        // between commands (`crate::capture`).
        self.shared.tap.set_via(launch.remote.is_some());
        // The shell signs its marks with the pane's secret (also a pane
        // taken over with its program).
        if let Some(t) = launch
            .jobs_token
            .as_ref()
            .filter(|_| launch.remote.is_none())
        {
            self.lock().set_mark_key(Some(t.as_str().as_bytes()));
        }
        self.launch = launch;
    }

    /// Whether shell integration was injected into this pane's program.
    pub fn integrated(&self) -> bool {
        self.launch.integrated
    }

    /// Starts (or with `None` stops) completed-line delivery of this pane
    /// to `sink`, under the id `id` (plugins spec 6.5; the session
    /// daemon's `output.matched` triggers, remote-sessions spec 13.3).
    /// Lines start at the cursor's row now; earlier output is never
    /// replayed. One sink at a time: a new one replaces the old (the
    /// core's trigger subscriber, [`set_trigger_lines`](Self::set_trigger_lines),
    /// is separate).
    pub fn set_output_lines(&self, id: PaneId, sink: Option<Arc<dyn OutputSink>>) {
        let t = lock(&self.terminal);
        self.shared.tap.set_lines(id, sink, &t);
    }

    /// Starts (or with `None` stops) the core's own completed-line
    /// delivery of this pane to `sink` (the GUI's local `output.matched`
    /// triggers, remote-sessions spec 13.3): a second subscriber beside
    /// [`set_output_lines`](Self::set_output_lines)'s, which it never
    /// replaces; each receives every line once.
    pub fn set_trigger_lines(&self, id: PaneId, sink: Option<Arc<dyn OutputSink>>) {
        let t = lock(&self.terminal);
        self.shared.tap.set_core_lines(id, sink, &t);
    }

    /// Starts (or with `None` stops) raw output recording of this pane to
    /// `sink`, under the id `id` (the audit seam, plugins spec 6.5 and
    /// 9.5): every chunk of program output before parsing, with its
    /// running offset. A previous recording ends first
    /// ([`RecordSink::ended`]).
    pub fn set_record_output(&self, id: PaneId, sink: Option<Arc<dyn RecordSink>>) {
        self.shared.tap.set_record(id, sink);
    }

    /// Starts (with a hub) or stops capture of this pane's command
    /// output under the id `id` (API 1.3 `capture.set-capture`, plugins
    /// spec 26). The scanner starts from the engine's state now.
    pub fn set_capture_output(
        &self,
        id: PaneId,
        hub: Option<&Arc<crate::capture::CaptureHub>>,
    ) -> Option<Arc<crate::capture::PaneCapture>> {
        let mut t = lock(&self.terminal);
        self.shared.tap.set_capture(id, hub, &mut t)
    }

    /// The engine side made capture id `capture` for the output start
    /// mark on `row` (plugins spec 26.4): binds that mark's captured
    /// output to the command. `false` when capture is off or nothing was
    /// captured for that mark.
    pub fn bind_capture(&self, row: crabitty_vt_core::grid::RowId, capture: u64) -> bool {
        self.shared.tap.bind_capture(row, capture)
    }

    /// Whether this pane's capture keeps the output of panes without
    /// marks (`capture.capture-options.unmarked` in force); `None` while
    /// capture is off.
    pub fn capture_unmarked(&self) -> Option<bool> {
        self.shared
            .tap
            .capture_handle()
            .map(|c| c.hub().options().unmarked)
    }

    /// The plugin output taps (lines and recording) of this pane.
    pub(crate) fn tap(&self) -> &Arc<crate::tap::Tap> {
        &self.shared.tap
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn stat_foreground_group() {
        // pid (comm) state ppid pgrp session tty_nr tpgid ...
        let at_prompt = "4242 (ba) sh) S 1 4242 4242 34816 4242 4194304 0";
        assert_eq!(proc_info::parse_stat(at_prompt), Some(false));
        let running = "4242 (bash) S 1 4242 4242 34816 4300 4194304 0";
        assert_eq!(proc_info::parse_stat(running), Some(true));
        let no_tty = "4242 (bash) S 1 4242 4242 0 -1 4194304 0";
        assert_eq!(proc_info::parse_stat(no_tty), Some(false));
        assert_eq!(proc_info::parse_stat("garbage"), None);
    }

    #[derive(Default)]
    struct CountingWaker(AtomicU32);
    impl Waker for CountingWaker {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    struct Sink(Mutex<Vec<u8>>);
    impl PaneSource for Sink {
        fn write(&self, bytes: Vec<u8>) {
            lock(&self.0).extend(bytes);
        }
        fn resize(&self, _: WinSize) {}
        fn terminate(&self) {}
        fn engine_role(&self) -> EngineRole {
            EngineRole::Owner
        }
    }

    #[test]
    fn the_input_handle_writes_to_the_source_without_the_pane() {
        let sink = Arc::new(Sink::default());
        let (pane, _input) = Pane::from_source(
            Terminal::new(Default::default()),
            sink.clone(),
            Arc::new(CountingWaker::default()),
        );
        let h = pane.input_handle();
        let t = std::thread::spawn(move || {
            h.write(b"ls\r".to_vec());
            h.queued()
        });
        assert_eq!(t.join().unwrap(), 0);
        assert_eq!(&*lock(&sink.0), b"ls\r");
        assert_eq!(pane.input_handle().queued(), pane.queued_input_bytes());
    }

    #[derive(Default)]
    struct Taps {
        lines: Mutex<Vec<(PaneId, String)>>,
        bytes: Mutex<Vec<u8>>,
        ended: Mutex<Vec<u64>>,
    }
    impl OutputSink for Taps {
        fn lines(&self, pane: PaneId, lines: &[String]) {
            lock(&self.lines).extend(lines.iter().map(|l| (pane, l.clone())));
        }
    }
    impl RecordSink for Taps {
        fn bytes(&self, _: PaneId, offset: u64, data: &[u8]) {
            assert_eq!(offset, lock(&self.bytes).len() as u64);
            lock(&self.bytes).extend_from_slice(data);
        }
        fn ended(&self, _: PaneId, total: u64) {
            lock(&self.ended).push(total);
        }
    }

    #[test]
    fn output_lines_and_recording_are_switched_on_the_pane() {
        let (pane, mut input) = Pane::from_source(
            Terminal::new(Default::default()),
            Arc::new(Sink::default()),
            Arc::new(CountingWaker::default()),
        );
        input.feed(b"before\r\n");
        let taps = Arc::new(Taps::default());
        let id = PaneId(7);
        pane.set_output_lines(id, Some(taps.clone()));
        pane.set_record_output(id, Some(taps.clone()));
        input.feed(b"\x1b[31mred\x1b[m line\r\npartial");
        assert_eq!(*lock(&taps.lines), vec![(id, "red line".to_owned())]);
        assert_eq!(&*lock(&taps.bytes), b"\x1b[31mred\x1b[m line\r\npartial");
        pane.set_output_lines(id, None);
        pane.set_record_output(id, None);
        assert_eq!(*lock(&taps.ended), vec![25]);
        input.feed(b"\r\nmore\r\n");
        assert_eq!(lock(&taps.lines).len(), 1);
        assert_eq!(lock(&taps.bytes).len(), 25);
    }

    #[test]
    fn feed_parses_replies_events_and_coalesces_wakes() {
        let waker = Arc::new(CountingWaker::default());
        let sink = Arc::new(Sink::default());
        let (pane, mut input) = Pane::from_source(
            Terminal::new(Default::default()),
            sink.clone(),
            waker.clone(),
        );
        input.feed(b"hi\x07\x1b[6n");
        input.feed(b"\x1b]2;title\x07");
        // One wake until the UI thread handles it.
        assert_eq!(waker.0.load(Ordering::SeqCst), 1);
        assert!(pane.take_dirty());
        assert!(!pane.take_dirty());
        assert!(pane.had_output());
        // The DSR reply went to the source.
        assert_eq!(&*lock(&sink.0), b"\x1b[1;3R");
        let events: Vec<_> = std::iter::from_fn(|| pane.try_event()).collect();
        assert!(events.contains(&PaneEvent::Engine(crabitty_vt_core::Event::Bell)));
        assert!(events.contains(&PaneEvent::Engine(crabitty_vt_core::Event::TitleChanged)));
        pane.wake_handled();
        input.feed(b"x");
        assert_eq!(waker.0.load(Ordering::SeqCst), 2);
        input.post(PaneEvent::Exited(None));
        pane.wake_handled();
        input.post(PaneEvent::Failed("x".into()));
        assert_eq!(waker.0.load(Ordering::SeqCst), 3);
        assert_eq!(
            pane.lock().grid().active_row(0).unwrap().text().trim_end(),
            "hix"
        );
    }

    #[test]
    fn message_pane_shows_text_and_fails_once() {
        let waker = Arc::new(CountingWaker::default());
        let pane = Pane::message(
            "\x1b[31mcannot start\r\nsecond\x1b[6n",
            "status",
            Default::default(),
            waker.clone(),
        );
        assert_eq!(waker.0.load(Ordering::SeqCst), 1);
        assert!(pane.had_output() && pane.is_dirty());
        {
            let t = pane.lock();
            assert_eq!(
                t.grid().active_row(0).unwrap().text().trim_end(),
                "cannot start"
            );
            assert_eq!(t.grid().active_row(1).unwrap().text().trim_end(), "second");
        }
        let events: Vec<_> = std::iter::from_fn(|| pane.try_event()).collect();
        assert_eq!(events, [PaneEvent::Failed("status".into())]);
        // Input goes nowhere and does not panic.
        pane.write(b"x".to_vec());
        pane.resize(WinSize {
            cols: 10,
            rows: 2,
            pixel_width: 0,
            pixel_height: 0,
        });
        pane.terminate();
    }

    #[test]
    fn mirror_engine_sends_no_replies() {
        let sink = Arc::new(Sink::default());
        let term = Terminal::new(crabitty_vt_core::Config {
            role: EngineRole::Mirror,
            ..Default::default()
        });
        let (_pane, mut input) =
            Pane::from_source(term, sink.clone(), Arc::new(CountingWaker::default()));
        input.feed(b"\x1b[c\x1b[6n");
        assert!(lock(&sink.0).is_empty());
    }

    // ------------------------------------------------ streamed panes (WP-PANE)

    use crate::stream::tests::split;
    use crate::stream::{MIN_RING_BYTES, Overwritten, RingConfig};
    use crabitty_session_proto::records::{
        TAG_DATA, TAG_DIGEST, TAG_IMAGE_UPLOAD_ABORTED, TAG_RESIZED,
    };
    use crabitty_vt_core::graphics::{DecodeJob, ImagePixels, ImageState};
    use crabitty_vt_core::snapshot::{SaveOptions, SavedState};

    const FULL: SaveOptions = SaveOptions { history_rows: None };

    fn daemon_config(cols: u16, rows: u16) -> crabitty_vt_core::Config {
        let mut c = crabitty_vt_core::Config {
            size: crabitty_vt_core::Size::new(cols, rows),
            cell_pixels: (8, 16),
            ..Default::default()
        };
        c.limits.scrollback_rows = 100;
        c
    }

    fn streamed(cols: u16, rows: u16, ring: RingConfig) -> (Pane, PaneInput) {
        Pane::from_source_streamed(
            Terminal::new(daemon_config(cols, rows)),
            Arc::new(Sink::default()),
            Arc::new(CountingWaker::default()),
            ring,
        )
    }

    fn win(cols: u16, rows: u16, cell_w: u16, cell_h: u16) -> WinSize {
        WinSize {
            cols,
            rows,
            pixel_width: cols * cell_w,
            pixel_height: rows * cell_h,
        }
    }

    /// A client's mirror as spec 6.5 byte mode describes it: a restore of
    /// the snapshot with the daemon's engine parameters and the mirror
    /// role, then every record applied in order; images decoded by its own
    /// (here synchronous) decoder.
    struct Replay {
        t: Terminal,
        seq: u64,
        digests: usize,
        aborts: usize,
        budget: Arc<crabitty_image::Budget>,
    }

    impl Replay {
        fn new((state, params, seq): (SavedState, crabitty_vt_core::EngineParams, u64)) -> Self {
            let (config, adopted) = crabitty_vt_core::Config {
                role: EngineRole::Mirror,
                ..Default::default()
            }
            .with_engine_params(&params);
            assert!(adopted, "the daemon's parameters are within the defaults");
            let mut r = Self {
                t: Terminal::restore_state(&state, config).expect("restore"),
                seq,
                digests: 0,
                aborts: 0,
                budget: crabitty_image::Budget::new(1 << 30),
            };
            r.decode();
            r
        }

        fn decode(&mut self) {
            let mut jobs: Vec<DecodeJob> = Vec::new();
            self.t.take_image_decodes(&mut jobs);
            for j in jobs {
                let result =
                    crabitty_image::decode(&j, &self.budget).map(|p| -> Arc<dyn ImagePixels> { p });
                self.t.finish_image_decode(j.key, result);
            }
        }

        fn apply(&mut self, buf: &[u8]) {
            for (_, tag, p) in split(buf) {
                match tag {
                    TAG_DATA => {
                        self.t.advance(&p);
                        self.decode();
                    }
                    TAG_RESIZED => {
                        let v = |i: usize| u16::from_le_bytes([p[i], p[i + 1]]);
                        self.t.resize(crabitty_vt_core::Size::new(v(0), v(2)));
                        self.t.set_cell_pixels(v(4), v(6));
                    }
                    TAG_DIGEST => {
                        let d = u64::from_le_bytes(p[..8].try_into().unwrap());
                        assert_eq!(self.t.digest(), d, "digest at record {}", self.digests);
                        self.digests += 1;
                    }
                    TAG_IMAGE_UPLOAD_ABORTED => {
                        self.t.abort_image_upload();
                        self.aborts += 1;
                    }
                    t => panic!("tag {t}"),
                }
            }
            self.seq += buf.len() as u64;
        }

        /// Applies the records up to `seq` (a record boundary).
        fn catch_up(&mut self, pane: &Pane, seq: u64) {
            let max = usize::try_from(seq - self.seq).unwrap();
            if max > 0 {
                let recs = pane.stream().unwrap().read_from(self.seq, max).unwrap();
                self.apply(&recs);
            }
            assert_eq!(self.seq, seq);
        }
    }

    /// Waits until the daemon pane's image decodes finished (decode
    /// completions are not records: each side decodes for itself).
    fn wait_decoded(pane: &Pane) {
        for _ in 0..2000 {
            if pane.lock().images().all(|i| i.state != ImageState::Pending) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("decodes did not finish");
    }

    /// The daemon's state now equals the mirror's after replaying to the
    /// snapshot's position: compared whole (with all history, which is
    /// canonical: vt-core spec 8) and as its printed form, byte for byte.
    fn check(pane: &Pane, replay: &mut Replay) {
        wait_decoded(pane);
        let (state, _, seq) = pane.snapshot(&FULL);
        replay.catch_up(pane, seq);
        let mine = replay.t.save_state(&FULL);
        assert_eq!(format!("{mine:?}"), format!("{state:?}"), "at seq {seq}");
        assert!(mine == state);
    }

    fn tags(pane: &Pane, from: u64) -> Vec<u8> {
        let s = pane.stream().unwrap();
        split(&s.read_from(from, usize::MAX).unwrap())
            .into_iter()
            .map(|r| r.1)
            .collect()
    }

    #[test]
    fn replayed_records_reproduce_the_saved_state_at_every_digest() {
        let (pane, mut input) = streamed(20, 6, RingConfig::default());
        assert!(pane.stream().is_some());
        assert!(pane.owns_geometry());
        input.feed(b"\x1b]2;title\x07before the snapshot\r\n");
        let mut replay = Replay::new(pane.snapshot(&FULL));
        assert_eq!(replay.seq, pane.stream().unwrap().head());
        assert!(replay.seq > 0);

        // Text, colours, links and history.
        for i in 0..40 {
            input.feed(
                format!(
                    "\x1b[3{}mline {i}\x1b[m \x1b]8;;https://e.x/{i}\x07link\x1b]8;;\x07\r\n",
                    i % 8
                )
                .as_bytes(),
            );
        }
        check(&pane, &mut replay);

        // Resizes: grid and cell pixels in one record, then a digest.
        let at = pane.stream().unwrap().head();
        pane.resize_recorded(win(30, 8, 8, 16));
        assert_eq!(tags(&pane, at), [TAG_RESIZED, TAG_DIGEST]);
        check(&pane, &mut replay);
        input.feed("wide 日本語 text that wraps over the edge\r\n".as_bytes());
        // Narrower and shorter: reflow, rows into history.
        pane.resize_recorded(win(12, 4, 10, 20));
        check(&pane, &mut replay);
        // Taller again: rows come back from history.
        pane.resize_recorded(win(12, 9, 10, 20));
        check(&pane, &mut replay);
        // Only the cell size changes: still a record (spec 6.5).
        let at = pane.stream().unwrap().head();
        pane.resize_recorded(win(12, 9, 9, 18));
        let recs = split(&pane.stream().unwrap().read_from(at, usize::MAX).unwrap());
        assert_eq!(recs[0].2, [12, 0, 9, 0, 9, 0, 18, 0]);
        assert_eq!(pane.lock().engine_params().cell_pixels, (9, 18));
        check(&pane, &mut replay);
        // A size beyond the engine's maxima is recorded as adopted.
        pane.resize_recorded(win(0, 0, 0, 0));
        let adopted = pane.lock().size();
        check(&pane, &mut replay);
        assert_eq!(replay.t.size(), adopted);
        pane.resize_recorded(win(16, 6, 8, 16));

        // An image transmitted and placed, then a client's digest request.
        input.feed(b"\x1b_Ga=T,i=1,f=32,s=1,v=1;AQID/w==\x1b\\after image\r\n");
        let at = pane.stream().unwrap().head();
        pane.append_digest();
        assert_eq!(tags(&pane, at), [TAG_DIGEST]);
        check(&pane, &mut replay);
        assert_eq!(replay.t.images().count(), 1);

        // A stalled chunked upload: the daemon's timer aborts it and the
        // abort is a record at the exact point (spec 5.8).
        input.set_upload_stall(Duration::ZERO);
        input.feed(b"\x1b_Gi=2,f=32,s=1,v=1,m=1;AQID\x1b\\");
        assert!(pane.lock().image_upload_in_progress());
        check(&pane, &mut replay);
        assert!(replay.t.image_upload_in_progress());
        std::thread::sleep(Duration::from_millis(5));
        let at = pane.stream().unwrap().head();
        input.feed(b"x");
        assert_eq!(tags(&pane, at), [TAG_DATA, TAG_IMAGE_UPLOAD_ABORTED]);
        assert!(!pane.lock().image_upload_in_progress());
        check(&pane, &mut replay);
        assert_eq!(replay.aborts, 1);
        assert!(!replay.t.image_upload_in_progress());
        // The rest of the aborted upload starts an anonymous one.
        input.feed(b"\x1b_Gm=0;/w==\x1b\\done\r\n");
        input.set_upload_stall(crate::images::UPLOAD_STALL);
        check(&pane, &mut replay);

        // The alternate screen, resized while active.
        input.feed(b"\x1b[?1049h\x1b[2J\x1b[Halt screen");
        pane.resize_recorded(win(18, 5, 8, 16));
        input.feed(b" more\x1b[?1049l");
        check(&pane, &mut replay);

        // A sequence split between chunks: the snapshot carries the parser
        // tail.
        input.feed(b"\x1b[3");
        check(&pane, &mut replay);
        input.feed(b"1mred\x1b[m\r\n");
        check(&pane, &mut replay);

        // More than a mebibyte of output: a digest every mebibyte.
        let before = replay.digests;
        let line = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd\r\n";
        let block: Vec<u8> = line.iter().copied().cycle().take(READ_CHUNK).collect();
        for _ in 0..20 {
            input.feed(&block);
        }
        check(&pane, &mut replay);
        assert_eq!(
            replay.digests,
            before + 1,
            "20 × 64 KiB: one automatic digest"
        );
    }

    #[test]
    fn a_full_ring_tells_the_reader_to_resynchronise_and_never_waits() {
        let (pane, mut input) = streamed(20, 6, RingConfig { bytes: 0 });
        let ring = pane.stream().unwrap().clone();
        assert_eq!(ring.config().bytes, MIN_RING_BYTES);
        let mut stale = Replay::new(pane.snapshot(&FULL));
        assert_eq!(stale.seq, 0);
        // Nobody reads: the producer is never held up.
        let block = vec![b'y'; 1000];
        for i in 0..2000 {
            input.feed(&block);
            if i % 100 == 0 {
                pane.resize_recorded(win(20 + (i / 100) % 3, 6, 8, 16));
            }
        }
        let oldest = ring.oldest();
        assert!(oldest > 0);
        assert!(ring.head() - oldest <= MIN_RING_BYTES as u64);
        assert_eq!(
            ring.read_from(stale.seq, 1 << 20),
            Err(Overwritten { oldest })
        );
        // The reader resynchronises from a fresh snapshot and follows the
        // stream from its position on.
        stale = Replay::new(pane.snapshot(&FULL));
        assert_eq!(stale.seq, ring.head());
        input.feed(b"\r\nafter the resync\r\n");
        pane.resize_recorded(win(25, 7, 8, 16));
        check(&pane, &mut stale);
        assert_eq!(stale.digests, 1);
    }

    #[test]
    fn snapshots_name_their_exact_position_under_a_concurrent_flood() {
        let (pane, mut input) = streamed(
            24,
            6,
            RingConfig {
                bytes: crate::stream::MAX_RING_BYTES,
            },
        );
        let first = pane.snapshot(&FULL);
        assert_eq!(first.2, 0);
        // Fragments with sequences that a chunk boundary may split.
        let parts: [&[u8]; 9] = [
            b"plain text ",
            b"\x1b[1;32mgreen\x1b[0m ",
            b"\r\n",
            b"\x1b[2;5r\x1b[5;1H\n\n\x1b[r",
            "日本 ".as_bytes(),
            b"\x1b]8;;https://x.y/\x07L\x1b]8;;\x07",
            b"\x1b[?1049hALT\x1b[?1049l",
            b"\x1b[K\x1b[3D\x1b[2@",
            b"\x1b]2;t\x07\t",
        ];
        let done = Arc::new(AtomicBool::new(false));
        let flood = {
            let done = done.clone();
            std::thread::spawn(move || {
                let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
                let mut next = move || {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x
                };
                let mut stream = Vec::new();
                while stream.len() < 1_500_000 {
                    stream.extend_from_slice(parts[(next() % 9) as usize]);
                }
                let mut at = 0;
                while at < stream.len() {
                    let n = (1 + next() % 3000) as usize;
                    let end = (at + n).min(stream.len());
                    input.feed(&stream[at..end]);
                    at = end;
                }
                done.store(true, Ordering::Release);
            })
        };
        let mut snaps = Vec::new();
        let mut i = 0u16;
        while !done.load(Ordering::Acquire) {
            snaps.push(pane.snapshot(&FULL));
            i += 1;
            match i % 7 {
                0 => pane.resize_recorded(win(20 + i % 9, 4 + i % 5, 8, 16)),
                3 => pane.append_digest(),
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        flood.join().unwrap();
        snaps.push(pane.snapshot(&FULL));
        let mut seqs: Vec<u64> = snaps.iter().map(|s| s.2).collect();
        seqs.dedup();
        assert!(seqs.len() > 3, "snapshots during the flood: {seqs:?}");

        let mut replay = Replay::new(first);
        for (state, _, seq) in snaps {
            assert!(seq >= replay.seq);
            replay.catch_up(&pane, seq);
            let mine = replay.t.save_state(&FULL);
            assert!(mine == state, "state differs at seq {seq}");
        }
        assert!(replay.digests > 0);
    }

    #[test]
    fn a_mirror_never_runs_its_own_stall_timer() {
        let start = b"\x1b_Gi=2,f=32,s=1,v=1,m=1;AQID\x1b\\";
        for (role, aborted) in [(EngineRole::Owner, true), (EngineRole::Mirror, false)] {
            let term = Terminal::new(crabitty_vt_core::Config {
                role,
                ..Default::default()
            });
            let (pane, mut input) = Pane::from_source(
                term,
                Arc::new(Sink::default()),
                Arc::new(CountingWaker::default()),
            );
            input.set_upload_stall(Duration::ZERO);
            input.feed(start);
            std::thread::sleep(Duration::from_millis(5));
            input.feed(b"x");
            std::thread::sleep(Duration::from_millis(5));
            input.feed(b"y");
            assert_eq!(!pane.lock().image_upload_in_progress(), aborted, "{role:?}");
        }
    }

    #[test]
    fn a_panic_while_parsing_fails_that_pane_only() {
        let waker = Arc::new(CountingWaker::default());
        let (bad, mut bad_in) = streamed(20, 4, RingConfig::default());
        let (good, mut good_in) = Pane::from_source(
            Terminal::new(Default::default()),
            Arc::new(Sink::default()),
            waker,
        );
        bad_in.inject_panic_on(b'!');
        bad_in.feed(b"ok ");
        bad_in.feed(b"boom! and the rest");
        assert!(bad_in.failed());
        let events: Vec<_> = std::iter::from_fn(|| bad.try_event()).collect();
        let failed: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                PaneEvent::Failed(m) => Some(m.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(failed.len(), 1, "{events:?}");
        assert!(failed[0].contains("injected parser panic"), "{failed:?}");
        // Later output is discarded; the poisoned lock still works.
        bad_in.feed(b"ignored");
        assert!(bad.try_event().is_none());
        assert_eq!(
            bad.lock().grid().active_row(0).unwrap().text().trim_end(),
            "ok"
        );
        let _ = bad.snapshot(&FULL);
        bad.append_digest();
        // The other pane is unaffected.
        good_in.feed(b"fine");
        assert!(!good_in.failed());
        assert_eq!(
            good.lock().grid().active_row(0).unwrap().text().trim_end(),
            "fine"
        );
        assert!(panic_message(&"a\x1bb" as &(dyn std::any::Any + Send)).ends_with("ab"));
        assert!(panic_message(&String::from("s") as &(dyn std::any::Any + Send)).ends_with('s'));
        assert!(panic_message(&5u8 as &(dyn std::any::Any + Send)).ends_with("unknown"));
    }

    #[test]
    fn panes_not_streamed_keep_their_behaviour() {
        let sink = Arc::new(Sink::default());
        let (pane, mut input) = Pane::from_source(
            Terminal::new(daemon_config(10, 3)),
            sink,
            Arc::new(CountingWaker::default()),
        );
        assert!(pane.stream().is_none());
        input.feed(b"abc");
        let (state, params, seq) = pane.snapshot(&FULL);
        assert_eq!(seq, 0);
        assert_eq!(params, pane.lock().engine_params());
        assert_eq!(state, pane.lock().save_state(&FULL));
        pane.resize_recorded(win(12, 5, 7, 14));
        pane.append_digest();
        let t = pane.lock();
        assert_eq!((t.size().cols, t.size().rows), (12, 5));
        assert_eq!(t.engine_params().cell_pixels, (7, 14));
    }

    #[test]
    fn owns_geometry_follows_the_source() {
        struct Remote;
        impl PaneSource for Remote {
            fn write(&self, _: Vec<u8>) {}
            fn resize(&self, _: WinSize) {}
            fn terminate(&self) {}
            fn engine_role(&self) -> EngineRole {
                EngineRole::Mirror
            }
            fn owns_geometry(&self) -> bool {
                false
            }
        }
        let (pane, _) = Pane::from_source(
            Terminal::new(Default::default()),
            Arc::new(Remote),
            Arc::new(CountingWaker::default()),
        );
        assert!(!pane.owns_geometry());
        let (pane, _) = Pane::from_source(
            Terminal::new(Default::default()),
            Arc::new(Sink::default()),
            Arc::new(CountingWaker::default()),
        );
        assert!(pane.owns_geometry());
    }

    #[cfg(unix)]
    #[test]
    fn spawn_streamed_records_a_real_program() {
        let options = |args: &[&str]| PaneOptions {
            command: crabitty_pty::Command {
                program: "/bin/sh".into(),
                args: args.iter().map(Into::into).collect(),
                inherit_env: true,
                ..Default::default()
            },
            size: win(30, 5, 0, 0),
            engine: Default::default(),
        };
        let pane = Pane::spawn_streamed(
            options(&["-c", "printf streamed-out; sleep 1"]),
            Arc::new(CountingWaker::default()),
            RingConfig::default(),
        )
        .expect("spawn");
        let stream = pane.stream().unwrap().clone();
        let mut seen = false;
        for _ in 0..1000 {
            let row = pane.lock().grid().active_row(0).unwrap().text();
            if row.contains("streamed-out") {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(seen, "the program's output arrived");
        let (_, _, seq) = pane.snapshot(&FULL);
        assert!(seq > 0);
        let data: Vec<u8> = split(&stream.read_from(0, usize::MAX).unwrap())
            .into_iter()
            .filter(|r| r.1 == TAG_DATA)
            .flat_map(|r| r.2)
            .collect();
        assert!(
            data.windows(12).any(|w| w == b"streamed-out"),
            "{:?}",
            String::from_utf8_lossy(&data)
        );
        let at = stream.head();
        pane.resize_recorded(win(40, 6, 8, 16));
        let recs = split(&stream.read_from(at, usize::MAX).unwrap());
        assert_eq!(recs[0].1, TAG_RESIZED);
        assert_eq!(recs[0].2, [40, 0, 6, 0, 8, 0, 16, 0]);
        assert_eq!(recs[1].1, TAG_DIGEST);
        pane.terminate();

        let local = Pane::spawn_local(options(&["-c", "true"]), Arc::new(CountingWaker::default()))
            .expect("spawn");
        assert!(local.stream().is_none());
        assert_eq!(local.snapshot(&FULL).2, 0);
        local.terminate();
    }

    // Unix only, like `spawn_streamed_records_a_real_program`: the program
    // is `/bin/sh`.
    #[cfg(unix)]
    #[test]
    fn a_prelude_is_recorded_before_the_programs_first_output() {
        // The program prints at once; the prelude still comes first, in
        // the engine and in the ring, and is not the program's output.
        let mut prelude = b"\x1b[0;31mrestored\x1b[m\r\n".to_vec();
        prelude.extend_from_slice(b"\x1b[0;2m--- separator ---\x1b[m\r\n");
        let pane = Pane::spawn_streamed_with_prelude(
            PaneOptions {
                command: crabitty_pty::Command {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "printf first-out; sleep 1".into()],
                    inherit_env: true,
                    ..Default::default()
                },
                size: win(30, 5, 0, 0),
                engine: Default::default(),
            },
            Arc::new(CountingWaker::default()),
            RingConfig::default(),
            &prelude,
        )
        .expect("spawn");
        let stream = pane.stream().unwrap().clone();
        let mut seen = false;
        for _ in 0..1000 {
            if pane.had_output() {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(seen, "the program's output arrived");
        {
            let t = pane.lock();
            let row = |r: u16| t.grid().active_row(r).unwrap().text();
            assert_eq!(row(0).trim_end(), "restored");
            assert_eq!(row(1).trim_end(), "--- separator ---");
            assert!(row(2).starts_with("first-out"), "{:?}", row(2));
            let red = t.grid().active_row(0).unwrap().cell(0).unwrap();
            assert_eq!(red.style().fg, crabitty_vt_core::grid::Color::Palette(1));
        }
        let data: Vec<u8> = split(&stream.read_from(0, usize::MAX).unwrap())
            .into_iter()
            .filter(|r| r.1 == TAG_DATA)
            .flat_map(|r| r.2)
            .collect();
        assert!(
            data.starts_with(&prelude),
            "{:?}",
            String::from_utf8_lossy(&data)
        );
        pane.terminate();
    }

    // The two tests of a real program again, with the pane's gates woken
    // through a pipe as on macOS (`gated::with_pipe_gate`).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn spawn_streamed_records_a_real_program_on_the_pipe_gate() {
        gated::with_pipe_gate(spawn_streamed_records_a_real_program);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_prelude_is_recorded_before_the_programs_first_output_on_the_pipe_gate() {
        gated::with_pipe_gate(a_prelude_is_recorded_before_the_programs_first_output);
    }

    #[test]
    fn a_prelude_is_not_the_programs_output() {
        let (pane, mut input) = Pane::from_source_streamed(
            Terminal::new(Default::default()),
            Arc::new(Sink::default()),
            Arc::new(CountingWaker::default()),
            RingConfig::default(),
        );
        input.feed_prelude(b"saved\r\n");
        assert!(!pane.had_output());
        assert!(pane.stream().unwrap().head() > 0);
        input.feed(b"x");
        assert!(pane.had_output());
    }
}
