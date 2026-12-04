//! Unix PTY integration tests (renderer spec section 13.3). Programs used:
//! `sh`, `cat`, `env`, `stty`, `seq`, `head`, `ls`, `sleep` (POSIX or GNU
//! coreutils, present on the CI runners and on this machine).

#![cfg(unix)]

mod common;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

#[cfg(target_os = "linux")]
use common::shell;
use common::{Collector, command, options, send, with_timeout};
use crabitty_pty::{ExitStatus, PtyBackend, PtyError, WinSize, spawn};

const SIGHUP: i32 = 1;
const SIGKILL: i32 = 9;

fn sh(script: &str) -> crabitty_pty::Command {
    command("sh", &["-c", script])
}

fn wait(child: crabitty_pty::Child) -> ExitStatus {
    with_timeout("child wait", move || {
        let mut child = child;
        child.wait().unwrap()
    })
}

#[test]
fn backend_is_unix() {
    let pty = spawn(&options(command("true", &[]))).unwrap();
    assert_eq!(pty.control.backend(), PtyBackend::Unix);
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    out.wait_eof();
}

#[test]
fn output_then_eof() {
    let pty = spawn(&options(sh("printf 'ok\\n'"))).unwrap();
    let out = Collector::start(pty.reader);
    let status = wait(pty.child);
    assert_eq!(
        status,
        ExitStatus {
            code: Some(0),
            signal: None
        }
    );
    let bytes = out.wait_eof();
    // OPOST + ONLCR: the line discipline turns \n into \r\n.
    assert_eq!(bytes, b"ok\r\n");
}

#[test]
fn read_after_eof_keeps_returning_zero() {
    let mut pty = spawn(&options(sh("printf x"))).unwrap();
    let mut child = pty.child;
    let (bytes, again) = with_timeout("read to EOF", move || {
        let mut all = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = pty.reader.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n]);
        }
        let again = pty.reader.read(&mut buf).unwrap();
        (all, again)
    });
    assert_eq!(bytes, b"x");
    assert_eq!(again, 0);
    assert!(child.wait().unwrap().success());
}

#[test]
fn echo_round_trip() {
    let mut pty = spawn(&options(command("cat", &[]))).unwrap();
    let out = Collector::start(pty.reader);
    send(&mut pty.writer, b"hello\n");
    // Once from the line discipline's echo, once from cat.
    out.wait_contains("hello\r\nhello\r\n");
    // VEOF at the start of a line: cat sees end of input and exits.
    send(&mut pty.writer, b"\x04");
    assert!(wait(pty.child).success());
    out.wait_eof();
}

#[test]
fn large_output_is_exact() {
    const N: u32 = 200_000;
    // Output processing off (`stty -opost`): the bytes are the program's
    // own. With it on, macOS's line discipline was seen to write the
    // carriage return of a newline twice now and then ("421\r\r\n", a few
    // in 200 000 lines, not in every run): the system's doing, and this
    // test is about what the reader passes on.
    let script = format!("stty -opost && exec seq 1 {N}");
    let pty = spawn(&options(command("sh", &["-c", &script]))).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let bytes = out.wait_eof();
    let mut expected = Vec::new();
    for n in 1..=N {
        writeln!(expected, "{n}").unwrap();
    }
    if bytes != expected {
        let at = bytes
            .iter()
            .zip(&expected)
            .position(|(a, b)| a != b)
            .unwrap_or(bytes.len().min(expected.len()));
        let around = |v: &[u8]| {
            String::from_utf8_lossy(&v[at.saturating_sub(40)..(at + 40).min(v.len())]).into_owned()
        };
        panic!(
            "{} bytes read, {} expected; first difference at {at}:\nread     {:?}\nexpected {:?}",
            bytes.len(),
            expected.len(),
            around(&bytes),
            around(&expected)
        );
    }
}

#[test]
fn large_binary_output_without_loss() {
    const LEN: usize = 32 * 1024 * 1024;
    let started = std::time::Instant::now();
    let pty = spawn(&options(command(
        "head",
        &["-c", &LEN.to_string(), "/dev/zero"],
    )))
    .unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let bytes = out.wait_eof();
    let elapsed = started.elapsed();
    assert_eq!(bytes.len(), LEN);
    assert!(bytes.iter().all(|&b| b == 0));
    eprintln!(
        "32 MiB through the PTY in {elapsed:?} ({:.0} MB/s)",
        LEN as f64 / 1e6 / elapsed.as_secs_f64()
    );
}

#[test]
fn initial_size_and_resize_seen_by_child() {
    let mut pty = spawn(&options(sh("stty size; read x; stty size; read x"))).unwrap();
    let out = Collector::start(pty.reader);
    out.wait_contains("24 80\r\n");
    pty.control
        .resize(WinSize {
            cols: 132,
            rows: 40,
            pixel_width: 1320,
            pixel_height: 800,
        })
        .unwrap();
    send(&mut pty.writer, b"\n");
    out.wait_contains("40 132\r\n");
    send(&mut pty.writer, b"\n");
    assert!(wait(pty.child).success());
    out.wait_eof();
}

#[test]
fn resize_sends_sigwinch() {
    let pty = spawn(&options(sh(
        "trap 'echo WINCH; stty size' WINCH; echo ready; while :; do sleep 0.05; done",
    )))
    .unwrap();
    let out = Collector::start(pty.reader);
    out.wait_contains("ready");
    pty.control
        .resize(WinSize {
            cols: 100,
            rows: 30,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    out.wait_contains("WINCH\r\n30 100\r\n");
    pty.control.terminate();
    let status = wait(pty.child);
    assert_eq!(status.signal, Some(SIGHUP), "{status:?}");
    out.wait_eof();
    drop(pty.writer);
}

#[test]
fn exit_code() {
    let pty = spawn(&options(sh("exit 7"))).unwrap();
    let out = Collector::start(pty.reader);
    let status = wait(pty.child);
    assert_eq!(
        status,
        ExitStatus {
            code: Some(7),
            signal: None
        }
    );
    assert!(!status.success());
    out.wait_eof();
}

#[test]
fn signal_exit() {
    let pty = spawn(&options(sh("kill -s KILL $$"))).unwrap();
    let out = Collector::start(pty.reader);
    let status = wait(pty.child);
    assert_eq!(
        status,
        ExitStatus {
            code: None,
            signal: Some(SIGKILL)
        }
    );
    out.wait_eof();
}

#[test]
fn wait_twice_returns_the_same_status() {
    let pty = spawn(&options(sh("exit 3"))).unwrap();
    let out = Collector::start(pty.reader);
    let mut child = pty.child;
    let first = child.wait().unwrap();
    let second = child.wait().unwrap();
    assert_eq!(first, second);
    assert_eq!(first.code, Some(3));
    out.wait_eof();
}

#[test]
fn terminate_hangs_up_and_is_idempotent() {
    let pty = spawn(&options(command("sleep", &["1000"]))).unwrap();
    let out = Collector::start(pty.reader);
    pty.control.terminate();
    pty.control.terminate();
    let status = wait(pty.child);
    assert_eq!(status.signal, Some(SIGHUP), "{status:?}");
    out.wait_eof();
    // Resizing a terminated PTY is an error, not a panic.
    assert!(pty.control.resize(common::SIZE).is_err());
    pty.control.terminate();
}

#[cfg(target_os = "linux")]
#[test]
fn terminate_ends_the_foreground_job() {
    // An interactive shell runs the job in its own process group as the
    // foreground job; terminate must end it as well as the shell.
    let pidfile = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("pty-job.pid");
    let _ = std::fs::remove_file(&pidfile);
    let mut pty = spawn(&options(shell(&["-i"]))).unwrap();
    let out = Collector::start(pty.reader);
    let line = format!(
        "sh -c 'echo $$ > \"$0\"; echo st''arted; exec sleep 1000' '{}'\n",
        pidfile.display()
    );
    send(&mut pty.writer, line.as_bytes());
    out.wait_contains("started");
    let job: u32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    pty.control.terminate();
    let status = wait(pty.child);
    assert_eq!(status.signal, Some(SIGHUP), "{status:?}");
    out.wait_eof();
    let deadline = std::time::Instant::now() + common::TIMEOUT;
    loop {
        match std::fs::read_to_string(format!("/proc/{job}/stat")) {
            Err(_) => break,
            Ok(stat) if stat[stat.rfind(')').unwrap() + 2..].starts_with('Z') => break,
            Ok(_) => {
                assert!(std::time::Instant::now() < deadline, "job {job} survived");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
}

#[test]
fn dropping_control_hangs_up() {
    let pty = spawn(&options(command("sleep", &["1000"]))).unwrap();
    let out = Collector::start(pty.reader);
    drop(pty.control);
    let status = wait(pty.child);
    assert_eq!(status.signal, Some(SIGHUP), "{status:?}");
    out.wait_eof();
}

#[test]
fn argv_passed_exactly() {
    let pty = spawn(&options(command(
        "sh",
        &[
            "-c",
            "for a; do printf '<%s>' \"$a\"; done; printf '\\n'",
            "sh",
            "a b",
            "$HOME",
            "",
            "'q' \"d\"",
            "*",
            ";exit 3",
        ],
    )))
    .unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let bytes = out.wait_eof();
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "<a b><$HOME><><'q' \"d\"><*><;exit 3>\r\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn login_sets_dash_argv0() {
    let mut cmd = command("cat", &["/proc/self/cmdline"]);
    cmd.login = true;
    let pty = spawn(&options(cmd)).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    assert_eq!(out.wait_eof(), b"-cat\0/proc/self/cmdline\0");
}

fn env_entries(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut entries: Vec<Vec<u8>> = bytes
        .split(|&b| b == 0)
        .filter(|e| !e.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    entries.sort();
    entries
}

#[test]
fn environment_exact_when_not_inherited() {
    let odd = OsString::from_vec(b"x y\t$HOME \"q\" 'r' ;`id` \xff\xc3(".to_vec());
    let mut cmd = command("/usr/bin/env", &["-0"]);
    cmd.inherit_env = false;
    cmd.env = vec![
        ("PATH".into(), Some("/usr/bin:/bin".into())),
        ("PTY_ODD".into(), Some(odd.clone())),
        ("PTY_GONE".into(), Some("1".into())),
        ("PTY_GONE".into(), None),
        ("PTY_TWICE".into(), Some("first".into())),
        ("PTY_TWICE".into(), Some("second".into())),
    ];
    let pty = spawn(&options(cmd)).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let mut odd_entry = b"PTY_ODD=".to_vec();
    odd_entry.extend_from_slice(odd.as_bytes());
    let mut expected = vec![
        b"PATH=/usr/bin:/bin".to_vec(),
        odd_entry,
        b"PTY_TWICE=second".to_vec(),
    ];
    expected.sort();
    assert_eq!(env_entries(&out.wait_eof()), expected);
}

#[test]
fn environment_inherited_with_removals() {
    let mut cmd = command("env", &["-0"]);
    cmd.env = vec![("PTY_SET".into(), Some("1".into())), ("HOME".into(), None)];
    let pty = spawn(&options(cmd)).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let entries = env_entries(&out.wait_eof());
    assert!(entries.iter().any(|e| e == b"PTY_SET=1"));
    assert!(!entries.iter().any(|e| e.starts_with(b"HOME=")));
    assert!(entries.iter().any(|e| e.starts_with(b"PATH=")));
}

#[test]
fn working_directory() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("pty cwd 'x'");
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let mut cmd = sh("pwd -P");
    cmd.cwd = Some(dir.clone());
    let pty = spawn(&options(cmd)).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let mut expected = dir.as_os_str().as_bytes().to_vec();
    expected.extend_from_slice(b"\r\n");
    assert_eq!(out.wait_eof(), expected);
}

/// The folder a program starts in is in its `PWD` as it was given, also
/// through a link, so a shell's `pwd` prints it unresolved (as on Linux,
/// where `/tmp` is no link); a `PWD` the command sets itself wins.
#[test]
fn pwd_names_the_folder_as_given() {
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("pty pwd");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("real")).unwrap();
    std::os::unix::fs::symlink("real", base.join("link")).unwrap();
    let link = base.join("link");
    let run = |cmd: crabitty_pty::Command| {
        let pty = spawn(&options(cmd)).unwrap();
        let out = Collector::start(pty.reader);
        assert!(wait(pty.child).success());
        String::from_utf8(out.wait_eof()).unwrap()
    };
    let mut cmd = sh("printf '%s|' \"$PWD\"; pwd");
    cmd.cwd = Some(link.clone());
    let want = format!("{0}|{0}\r\n", link.display());
    assert_eq!(run(cmd), want);
    // Not inherited either: the environment is exactly what was given,
    // and the folder.
    let mut cmd = sh("printf '%s|' \"$PWD\"; pwd");
    cmd.cwd = Some(link.clone());
    cmd.inherit_env = false;
    cmd.env = vec![("PATH".into(), Some("/usr/bin:/bin".into()))];
    assert_eq!(run(cmd), want);
    // The command's own value is what the program gets (a shell would
    // check it against its folder; `env` shows it as given).
    let mut cmd = command("env", &[]);
    cmd.cwd = Some(link.clone());
    cmd.env = vec![("PWD".into(), Some("/elsewhere".into()))];
    let said = run(cmd);
    assert!(
        said.lines().any(|l| l.trim_end() == "PWD=/elsewhere"),
        "{said}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Fields 1..=8 of `/proc/<pid>/stat`: pid, state, ppid, pgrp, session,
/// tty_nr, tpgid (the command name in parentheses is skipped).
#[cfg(target_os = "linux")]
fn stat_fields(stat: &str) -> (i64, i64, i64, i64, i64) {
    let close = stat.rfind(')').unwrap();
    let pid: i64 = stat[..stat.find(' ').unwrap()].parse().unwrap();
    let rest: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    let num = |i: usize| rest[i].parse::<i64>().unwrap();
    // rest[0] state, [1] ppid, [2] pgrp, [3] session, [4] tty_nr, [5] tpgid
    (pid, num(2), num(3), num(4), num(5))
}

#[cfg(target_os = "linux")]
#[test]
fn child_is_session_leader_with_controlling_tty() {
    let pty = spawn(&options(command("cat", &["/proc/self/stat"]))).unwrap();
    let id = i64::from(pty.child.id());
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let text = String::from_utf8(out.wait_eof()).unwrap();
    let (pid, pgrp, session, tty_nr, tpgid) = stat_fields(&text);
    assert_eq!(pid, id);
    assert_eq!(pgrp, id, "own process group");
    assert_eq!(session, id, "session leader");
    assert_ne!(tty_nr, 0, "has a controlling terminal");
    assert_eq!(tpgid, id, "foreground process group of its terminal");
}

#[test]
fn dev_tty_is_the_pty() {
    let pty = spawn(&options(sh("echo via-tty > /dev/tty"))).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    assert_eq!(out.wait_eof(), b"via-tty\r\n");
}

#[cfg(target_os = "linux")]
#[test]
fn signal_mask_empty_and_nothing_ignored() {
    // The Rust runtime ignores SIGPIPE in this process; the child must not
    // inherit that, nor any blocked signal.
    let pty = spawn(&options(command("cat", &["/proc/self/status"]))).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let text = String::from_utf8(out.wait_eof()).unwrap();
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))
            .unwrap_or_else(|| panic!("{name} missing in {text}"))
            .trim()
            .to_owned()
    };
    assert_eq!(field("SigBlk:"), "0000000000000000");
    assert_eq!(field("SigIgn:"), "0000000000000000");
}

/// Lists the child's open descriptors as `(fd, target)`, without the one
/// `ls` opens to read the directory.
#[cfg(target_os = "linux")]
fn child_fds() -> Vec<(u32, String)> {
    let pty = spawn(&options(command("ls", &["-l", "/proc/self/fd/"]))).unwrap();
    let id = pty.child.id();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let text = String::from_utf8(out.wait_eof()).unwrap();
    let own_dir = format!("/proc/{id}/fd");
    text.lines()
        .filter_map(|l| {
            let (left, target) = l.split_once(" -> ")?;
            let fd = left.split_whitespace().last()?.parse().ok()?;
            Some((fd, target.trim().to_owned()))
        })
        .filter(|(fd, target)| *fd <= 2 || *target != own_dir)
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn only_stdio_descriptors_inherited() {
    let fds = child_fds();
    let mut numbers: Vec<u32> = fds.iter().map(|(fd, _)| *fd).collect();
    numbers.sort_unstable();
    assert_eq!(numbers, vec![0, 1, 2], "{fds:?}");
    let tty = &fds[0].1;
    assert!(tty.starts_with("/dev/pts/"), "{fds:?}");
    assert!(fds.iter().all(|(_, t)| t == tty), "{fds:?}");
}

#[test]
fn missing_program_is_a_spawn_error() {
    let err = spawn(&options(command("/nonexistent/program-xyz", &[]))).unwrap_err();
    match &err {
        PtyError::Spawn { program, source } => {
            assert_eq!(program, "/nonexistent/program-xyz");
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("unexpected error {other:?}"),
    }
    assert!(err.to_string().contains("program-xyz"));

    let err = spawn(&options(command("program-xyz-not-on-path", &[]))).unwrap_err();
    assert!(matches!(err, PtyError::Spawn { .. }), "{err:?}");
}

#[test]
fn missing_working_directory_is_a_spawn_error() {
    let mut cmd = command("true", &[]);
    cmd.cwd = Some("/nonexistent/dir-xyz".into());
    let err = spawn(&options(cmd)).unwrap_err();
    match err {
        PtyError::Spawn { source, .. } => {
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("unexpected error {other:?}"),
    }
}

#[test]
fn non_executable_program_is_a_spawn_error() {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("pty-not-executable");
    std::fs::write(&path, b"#!/bin/sh\necho no\n").unwrap();
    let err = spawn(&options(command(path.to_str().unwrap(), &[]))).unwrap_err();
    match err {
        PtyError::Spawn { source, .. } => {
            assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
        }
        other => panic!("unexpected error {other:?}"),
    }
}

#[test]
fn nul_in_argument_is_rejected() {
    let mut cmd = command("true", &[]);
    cmd.args.push(OsString::from_vec(b"a\0b".to_vec()));
    let err = spawn(&options(cmd)).unwrap_err();
    assert!(matches!(err, PtyError::Spawn { .. }), "{err:?}");
}

#[test]
fn write_after_exit_does_not_hang() {
    let pty = spawn(&options(command("true", &[]))).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    out.wait_eof();
    let mut writer = pty.writer;
    // Either accepted into the buffer or refused; it must return.
    let _ = with_timeout("write after exit", move || writer.write(b"x\n"));
}
