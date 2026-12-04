//! The process groups of a pane's terminal session, for a close with a
//! grace: after the hang-up and the grace, what is left of the session is
//! ended, and nothing outside it.
//!
//! A pane's program is the leader of a terminal session of its own (the
//! Unix backend makes it one), so the session's id is the program's process
//! id. Every process that stayed in that session (a job, a child that
//! ignored the hang-up) is in one of its process groups; a process that
//! started a session of its own on purpose (`setsid`, a daemon) is not, and
//! is never touched. The number cannot name another session while any
//! process is still in this one: the kernel does not hand out an id that a
//! live session or group still carries.
//!
//! Linux reads the groups from `/proc/<pid>/stat` (fields 5 and 6, after the
//! command name in parentheses). macOS has no `/proc`: it lists every
//! process ([`crate::process::all_pids`]), asks each one's session
//! (`getsid`) and, for those in the session, the group and whether it
//! ended ([`crate::process::facts`]); that code has not run on a Mac yet.
//! A process the system will not answer about is left out, so on any doubt
//! nothing is signalled.
//!
//! Windows has no terminal sessions: there the "session" of a pane is the
//! job object its first program was put in before it ran (`sys/winproc.rs`),
//! and the number that names it is still the first program's process id.
//! The "groups" are the processes still in that job, and ending them ends
//! the job (`TerminateJobObject`). A process that left the job on purpose
//! (`CREATE_BREAKAWAY_FROM_JOB`) is never touched; nor is any process of a
//! pane that another process started. A first program that could not be
//! put in a job is said so ([`NOT_AVAILABLE`]).
//!
//! Elsewhere the calls fail with [`std::io::ErrorKind::Unsupported`] and
//! say so.

use std::io;

/// The sentence of the failure where the groups cannot be read.
pub const NOT_AVAILABLE: &str = "ending what is left of a pane after a grace is not available on \
     this system";

/// The process groups that still have a live member in terminal session
/// `session` (the process id of its leader), each once, in ascending
/// order. Processes that already ended and wait to be reaped do not
/// count. Never the group of the calling process.
///
/// # Errors
/// The process table (`/proc` on Linux) cannot be read, or the system has
/// no such list ([`io::ErrorKind::Unsupported`], [`NOT_AVAILABLE`]).
pub fn session_groups(session: u32) -> io::Result<Vec<u32>> {
    imp::session_groups(session)
}

/// Ends (`SIGKILL`) every process group still in terminal session
/// `session` (as [`session_groups`] finds them); returns how many groups
/// were signalled. Session 0 and 1 are refused (no pane's program is
/// either).
///
/// # Errors
/// As [`session_groups`]; an invalid session id is
/// [`io::ErrorKind::InvalidInput`].
pub fn terminate_groups(session: u32) -> io::Result<usize> {
    imp::terminate_groups(session)
}

/// Whether process `pid` is alive and leads a terminal session of its own
/// (its session's id is its own process id), as a pane's program does
/// while it runs. A close with a grace asks this before it remembers a
/// pane's session: the process id of a program that already ended may name
/// another program by now, and that one's session must never be ended in
/// its place. No such process: `false`.
///
/// # Errors
/// As [`session_groups`].
pub fn leads_session(pid: u32) -> io::Result<bool> {
    imp::leads_session(pid)
}

/// The process group and the session of one `/proc/<pid>/stat` line, and
/// whether the process ended (a zombie, or dead); `None` for a line that
/// does not parse. The command name may hold spaces and parentheses: the
/// fields after it start after the last `)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn stat_fields(line: &str) -> Option<(u32, u32, bool)> {
    let rest = &line[line.rfind(')')? + 1..];
    let mut f = rest.split_ascii_whitespace();
    let state = f.next()?;
    let _ppid = f.next()?;
    let group: u32 = f.next()?.parse().ok()?;
    let session: u32 = f.next()?.parse().ok()?;
    let ended = matches!(state, "Z" | "X" | "x");
    Some((group, session, ended))
}

#[cfg(target_os = "linux")]
mod imp {
    use std::io;

    use rustix::process::{Pid, Signal};

    pub(super) fn session_groups(session: u32) -> io::Result<Vec<u32>> {
        let own = rustix::process::getpgrp()
            .as_raw_nonzero()
            .get()
            .unsigned_abs();
        let mut groups = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Some(pid) = name
                .to_str()
                .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
            else {
                continue;
            };
            // A process may end between the listing and the read.
            let Ok(line) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            if let Some((group, s, ended)) = super::stat_fields(&line)
                && s == session
                && !ended
                && group > 1
                && group != own
            {
                groups.push(group);
            }
        }
        groups.sort_unstable();
        groups.dedup();
        Ok(groups)
    }

    pub(super) fn leads_session(pid: u32) -> io::Result<bool> {
        if pid <= 1 {
            return Ok(false);
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(line) => Ok(super::stat_fields(&line)
                .is_some_and(|(_, session, ended)| session == pid && !ended)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(super) fn terminate_groups(session: u32) -> io::Result<usize> {
        if session <= 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a pane's terminal session",
            ));
        }
        let mut n = 0;
        for g in session_groups(session)? {
            let Some(pid) = i32::try_from(g).ok().and_then(Pid::from_raw) else {
                continue;
            };
            // A group that ended a moment ago is no failure.
            if rustix::process::kill_process_group(pid, Signal::KILL).is_ok() {
                n += 1;
            }
        }
        Ok(n)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::io;

    use rustix::process::{Pid, Signal};

    use crate::process;

    pub(super) fn session_groups(session: u32) -> io::Result<Vec<u32>> {
        let own = rustix::process::getpgrp()
            .as_raw_nonzero()
            .get()
            .unsigned_abs();
        let mut entries = Vec::new();
        for pid in process::all_pids()? {
            if pid <= 1 {
                continue;
            }
            // A process may end between the listing and the questions, and
            // one the system will not answer about is left out: it is never
            // signalled.
            if !matches!(process::session_of(pid), Ok(Some(s)) if s == session) {
                continue;
            }
            let Ok(Some(facts)) = process::facts(pid) else {
                continue;
            };
            // The session and the group are two questions here (Linux reads
            // both from one line): a process that left the session between
            // them (`setsid`) now leads a group of its own outside it, which
            // must not be taken for one of this session's.
            if !matches!(process::session_of(pid), Ok(Some(s)) if s == session) {
                continue;
            }
            entries.push((facts.pgid, session, facts.ended));
        }
        Ok(process::select_groups(entries, session, own))
    }

    pub(super) fn leads_session(pid: u32) -> io::Result<bool> {
        if pid <= 1 {
            return Ok(false);
        }
        if process::session_of(pid)? != Some(pid) {
            return Ok(false);
        }
        Ok(process::facts(pid)?.is_some_and(|f| !f.ended))
    }

    pub(super) fn terminate_groups(session: u32) -> io::Result<usize> {
        if session <= 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a pane's terminal session",
            ));
        }
        let mut n = 0;
        for g in session_groups(session)? {
            let Some(pid) = i32::try_from(g).ok().and_then(Pid::from_raw) else {
                continue;
            };
            // A group that ended a moment ago is no failure.
            if rustix::process::kill_process_group(pid, Signal::KILL).is_ok() {
                n += 1;
            }
        }
        Ok(n)
    }
}

#[cfg(windows)]
mod imp {
    pub(super) use crate::sys::winproc::{leads_session, session_groups, terminate_groups};
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use std::io;

    pub(super) fn session_groups(session: u32) -> io::Result<Vec<u32>> {
        let _ = session;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            super::NOT_AVAILABLE,
        ))
    }

    pub(super) fn terminate_groups(session: u32) -> io::Result<usize> {
        let _ = session;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            super::NOT_AVAILABLE,
        ))
    }

    pub(super) fn leads_session(pid: u32) -> io::Result<bool> {
        let _ = pid;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            super::NOT_AVAILABLE,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_lines_give_group_session_and_end() {
        assert_eq!(
            stat_fields("123 (sh) S 1 123 123 34816 123 4194560 0"),
            Some((123, 123, false))
        );
        // A name with spaces and parentheses.
        assert_eq!(
            stat_fields("77 (a) b (c)) R 5 70 60 0"),
            Some((70, 60, false))
        );
        assert_eq!(stat_fields("9 (x) Z 1 9 9 0"), Some((9, 9, true)));
        assert_eq!(stat_fields("9 x S 1 9 9"), None);
        assert_eq!(stat_fields("9 (x) S 1"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_session_and_its_groups_are_found_and_ended_and_nothing_else() {
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        // `setsid` makes its child (not a group leader) lead a session of
        // its own; the shell's background job stays in it.
        let Ok(mut lead) = Command::new("setsid")
            .args(["/bin/sh", "-c", "sleep 30 & exec sleep 30"])
            .stdin(Stdio::null())
            .spawn()
        else {
            eprintln!("skipped: setsid is not installed");
            return;
        };
        let session = lead.id();
        let end = Instant::now() + Duration::from_secs(10);
        while session_groups(session).unwrap().is_empty() {
            assert!(Instant::now() < end, "the session never showed");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(session_groups(session).unwrap(), [session]);
        // The leader leads its session; its background job does not lead
        // one, nor does a process id nobody has.
        assert!(leads_session(session).unwrap());
        assert!(!leads_session(u32::MAX - 7).unwrap());
        assert!(!leads_session(0).unwrap() && !leads_session(1).unwrap());
        // A session nobody leads has no groups; ours never lists our group.
        assert!(session_groups(u32::MAX - 7).unwrap().is_empty());
        let own = |id: rustix::process::Pid| id.as_raw_nonzero().get().unsigned_abs();
        let ours = session_groups(own(rustix::process::getsid(None).unwrap())).unwrap();
        assert!(!ours.contains(&own(rustix::process::getpgrp())), "{ours:?}");
        assert!(terminate_groups(0).is_err() && terminate_groups(1).is_err());
        assert_eq!(terminate_groups(session).unwrap(), 1);
        assert_eq!(lead.wait().unwrap().signal(), Some(9));
        // Ended and reaped: its process id leads nothing any more.
        assert!(!leads_session(session).unwrap());
        while !session_groups(session).unwrap().is_empty() {
            assert!(Instant::now() < end, "the background job outlived the end");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Windows (CI): a pane's program and what it starts are in the pane's
    /// job, a process started in a console of its own too, which the
    /// hang-up (closing the pseudoconsole) does not reach; ending the job
    /// ends it. A process id that is no pane's program names nothing.
    #[cfg(windows)]
    #[test]
    fn a_pane_job_holds_what_its_program_started_and_its_end_ends_it() {
        use std::time::{Duration, Instant};
        let pty = crate::spawn(&crate::SpawnOptions {
            command: crate::Command {
                program: "cmd.exe".into(),
                args: vec![
                    "/d".into(),
                    "/c".into(),
                    "start /min ping -n 120 127.0.0.1 & ping -n 120 127.0.0.1".into(),
                ],
                inherit_env: true,
                ..crate::Command::default()
            },
            size: crate::WinSize {
                cols: 80,
                rows: 24,
                ..crate::WinSize::default()
            },
            ..crate::SpawnOptions::default()
        })
        .unwrap();
        let first = pty.child.id();
        let end = Instant::now() + Duration::from_secs(20);
        let mut seen = session_groups(first).unwrap();
        while seen.len() < 3 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
            seen = session_groups(first).unwrap();
        }
        println!("OBSERVED: the pane's job before the hang-up: {seen:?} (first program {first})");
        assert!(seen.contains(&first) && seen.len() >= 3, "{seen:?}");
        assert!(leads_session(first).unwrap());
        assert!(!leads_session(u32::MAX - 7).unwrap());
        assert!(session_groups(u32::MAX - 7).unwrap().is_empty());
        assert!(terminate_groups(0).is_err() && terminate_groups(1).is_err());
        assert_eq!(terminate_groups(u32::MAX - 7).unwrap(), 0);
        // The hang-up: the program and the ping on its console end; the
        // ping in a console of its own does not.
        pty.control.terminate();
        let mut left = session_groups(first).unwrap();
        while left.contains(&first) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
            left = session_groups(first).unwrap();
        }
        println!("OBSERVED: the pane's job after the hang-up: {left:?}");
        assert!(!left.contains(&first) && !left.is_empty(), "{left:?}");
        assert!(!leads_session(first).unwrap());
        let n = terminate_groups(first).unwrap();
        println!("OBSERVED: ended {n} processes");
        assert!(n >= 1);
        while !session_groups(first).unwrap().is_empty() {
            assert!(Instant::now() < end, "the job's processes outlived its end");
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(pty);
    }

    /// The same through a pane's own pseudoterminal, whose program leads a
    /// terminal session of its own: written to run unchanged on Linux and
    /// macOS (which has no `setsid` program). The background job is a
    /// member of the leader's group, so ending the one group ends both.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_pane_session_and_its_background_job_are_ended_and_nothing_else() {
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("pty-groups-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut pty = crate::spawn(&crate::SpawnOptions {
            command: crate::Command {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "sleep 30 & echo $! > job.tmp && mv job.tmp job; exec sleep 30".into(),
                ],
                cwd: Some(dir.clone()),
                inherit_env: true,
                ..crate::Command::default()
            },
            size: crate::WinSize {
                cols: 80,
                rows: 24,
                ..crate::WinSize::default()
            },
            ..crate::SpawnOptions::default()
        })
        .unwrap();
        let session = pty.child.id();
        let end = Instant::now() + Duration::from_secs(10);
        let job: u32 = loop {
            if let Ok(s) = std::fs::read_to_string(dir.join("job")) {
                break s.trim().parse().unwrap();
            }
            if Instant::now() >= end {
                // What the pane's program is doing and what it left in its
                // folder, so a failure says where it stopped.
                let ps = std::process::Command::new("ps")
                    .args(["-o", "pid,ppid,pgid,stat,tty,command", "-p"])
                    .arg(session.to_string())
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
                let files: Vec<_> = std::fs::read_dir(&dir)
                    .map(|d| d.flatten().map(|e| e.file_name()).collect())
                    .unwrap_or_default();
                panic!(
                    "the background job never started; leads a session: {:?}; \
                     groups: {:?}; files: {files:?}; ps: {ps:?}",
                    leads_session(session),
                    session_groups(session),
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let alive = |pid: u32| {
            rustix::process::test_kill_process(
                rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap(),
            )
            .is_ok()
        };
        assert!(alive(job));
        assert!(leads_session(session).unwrap());
        assert!(!leads_session(job).unwrap(), "a job leads no session");
        assert_eq!(session_groups(session).unwrap(), [session]);
        // The test's own session is never this one, and never lists the
        // test's own group.
        let own = |id: rustix::process::Pid| id.as_raw_nonzero().get().unsigned_abs();
        let ours = session_groups(own(rustix::process::getsid(None).unwrap())).unwrap();
        assert!(!ours.contains(&own(rustix::process::getpgrp())), "{ours:?}");
        assert!(!ours.contains(&session), "{ours:?}");
        assert_eq!(terminate_groups(session).unwrap(), 1);
        assert_eq!(pty.child.wait().unwrap().signal, Some(9));
        assert!(!leads_session(session).unwrap());
        // (Not `alive(job)`: a killed job waits for whoever adopts it to
        // reap it, which a container's first process may never do.)
        while !session_groups(session).unwrap().is_empty() {
            assert!(Instant::now() < end, "the background job outlived the end");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(pty);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
