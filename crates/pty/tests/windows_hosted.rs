//! Panes kept by a pane host process (Windows), for the GitHub Windows
//! runner. Ordered cheapest first; each prints `OBSERVED:` lines so that
//! one run answers as much as it can.
//!
//! The pane host program must be built (a workspace build or test builds
//! it into the target folder beside `deps`; `cargo test -p` of this crate
//! alone does not): the tests look for it there, or where the variable
//! `PTY_TEST_PANE_HOST` points, and fail with that sentence when it is
//! missing. Some tests run a copy of this test binary as a second process
//! (a holder that dies, a claimant, a counter inside the pane); the copy
//! knows its part from a `PTY_TEST_*` variable.

#![cfg(windows)]

mod common;

use std::io::{BufRead, BufReader, Write as _};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{Collector, TIMEOUT, command, options, send, with_timeout};
use crabitty_pty::handover::{Gate, Gated, HostClaim, PtyHandover, adopt};
use crabitty_pty::hosted::{claim, spawn_hosted_at};
use crabitty_pty::hostwire::{TOKEN_LEN, Token};
use crabitty_pty::{Command, Pty, PtyError, spawn};

/// The pane host program the build made.
fn host() -> PathBuf {
    if let Some(p) = std::env::var_os("PTY_TEST_PANE_HOST") {
        return p.into();
    }
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().and_then(|d| d.parent()).unwrap();
    let p = dir.join(format!(
        "{}{}",
        crabitty_brand::PANE_HOST_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ));
    assert!(
        p.is_file(),
        "the pane host program is not built: {} is missing (build the package {} first)",
        p.display(),
        crabitty_brand::PANE_HOST_BINARY_NAME
    );
    p
}

fn hosted(command: Command) -> Pty {
    let t = Instant::now();
    let pty = spawn_hosted_at(&options(command), &host()).unwrap();
    eprintln!(
        "OBSERVED: a hosted pane started in {:?} (program {})",
        t.elapsed(),
        pty.child.id()
    );
    pty
}

fn cmd(script: &str) -> Command {
    command("cmd.exe", &["/d", "/c", script])
}

fn wait(child: crabitty_pty::Child) -> crabitty_pty::ExitStatus {
    with_timeout("child wait", move || {
        let mut child = child;
        child.wait().unwrap()
    })
}

/// Text with VT sequences and line breaks removed.
fn plain(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.peek() == Some(&'\\')) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if c != '\r' && c != '\n' {
            out.push(c);
        }
    }
    out
}

/// Whether process `pid` runs (asked of `tasklist`, so that the test
/// needs no system call of its own).
fn alive(pid: u32) -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
        .unwrap_or(false)
}

/// Waits until process `pid` no longer runs; how long that took, or
/// `None` after `limit`.
fn ends_within(pid: u32, limit: Duration) -> Option<Duration> {
    let t = Instant::now();
    while t.elapsed() < limit {
        if !alive(pid) {
            return Some(t.elapsed());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
        .collect()
}

/// A claim as one line: host, pipe, secret, program.
fn claim_line(c: &HostClaim) -> String {
    format!(
        "CLAIM {} {} {} {}",
        c.host_pid,
        c.pipe,
        hex(&c.token.0),
        c.child_pid
    )
}

fn parse_claim(line: &str) -> Option<HostClaim> {
    let mut w = line.trim().strip_prefix("CLAIM ")?.split(' ');
    let host_pid = w.next()?.parse().ok()?;
    let pipe = w.next()?.to_owned();
    let token: [u8; TOKEN_LEN] = unhex(w.next()?).try_into().ok()?;
    let child_pid = w.next()?.parse().ok()?;
    Some(HostClaim {
        host_pid,
        pipe,
        token: Token(token),
        child_pid,
    })
}

/// Runs a copy of this test binary for test `name` with `role` set,
/// standard input and output piped.
fn helper(name: &str, role: &str, extra: &[(&str, String)]) -> std::process::Child {
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(role, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for (k, v) in extra {
        c.env(k, v);
    }
    c.spawn().unwrap()
}

/// The first line of `out` that holds `prefix`, from `prefix` on, within
/// [`TIMEOUT`]. Not only at the start of a line: run one test at a time,
/// the test harness of the helper writes `test <name> ... ` before the
/// test runs, so the helper's first line of its own follows on that line.
fn line_with(out: std::process::ChildStdout, prefix: &'static str) -> String {
    with_timeout(prefix, move || {
        for line in BufReader::new(out).lines() {
            let line = line.unwrap();
            if let Some(at) = line.find(prefix) {
                return line[at..].to_owned();
            }
        }
        panic!("the helper ended without a line holding {prefix}");
    })
}

// ------------------------------------------------------------- the tests

/// Broken, this shows a pane started in this process (no pane host)
/// claiming that it can be handed over, which would leave the receiver
/// with a pane that dies with us.
#[test]
fn a_pane_without_a_host_cannot_be_handed_over() {
    let pty = spawn(&options(cmd("pause"))).unwrap();
    let out = Collector::start(pty.reader);
    match pty.control.handover() {
        Err(PtyError::Unsupported(why)) => {
            eprintln!("OBSERVED: hand-over without a host: {why}");
            assert!(why.contains("missing"), "{why}");
        }
        other => panic!("expected unsupported, got {other:?}"),
    }
    pty.control.terminate();
    wait(pty.child);
    out.wait_eof();
}

/// Broken, this shows a hosted pane whose input does not reach its
/// program or whose output does not come back (pipe ends refused by the
/// pseudoconsole, handles not duplicated, wrong rights).
#[test]
fn a_hosted_pane_echoes_through_its_host() {
    let mut pty = hosted(command(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$l = [Console]::ReadLine(); Write-Output ('got:' + $l)",
        ],
    ));
    eprintln!("OBSERVED: hosted backend {:?}", pty.control.backend());
    eprintln!(
        "OBSERVED: this test process has descendants (the host): {:?}",
        crabitty_pty::has_child_processes(std::process::id())
    );
    let out = Collector::start(pty.reader);
    send(&mut pty.writer, b"abc\r");
    let status = wait(pty.child);
    let bytes = out.wait_eof();
    assert!(status.success(), "{status:?}");
    assert!(plain(&bytes).contains("got:abc"), "{bytes:?}");
}

/// Broken, this shows a hosted program's exit code lost, or the end of
/// output never coming once it exited (the host not closing the
/// pseudoconsole).
#[test]
fn exit_code_and_end_of_output_through_a_host() {
    let pty = hosted(cmd("echo bye-host & exit 7"));
    let out = Collector::start(pty.reader);
    let status = wait(pty.child);
    let bytes = out.wait_eof();
    eprintln!("OBSERVED: hosted exit status {status:?}");
    assert_eq!(status.code, Some(7));
    assert!(plain(&bytes).contains("bye-host"), "{bytes:?}");
}

/// Broken, this shows a resize sent to the host not reaching the
/// program.
#[test]
fn resize_reaches_a_hosted_program() {
    let mut pty = hosted(command(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Write-Output ('size1:' + $Host.UI.RawUI.WindowSize.Width + 'x' + $Host.UI.RawUI.WindowSize.Height); \
             [void][Console]::ReadLine(); \
             Write-Output ('size2:' + $Host.UI.RawUI.WindowSize.Width + 'x' + $Host.UI.RawUI.WindowSize.Height)",
        ],
    ));
    let out = Collector::start(pty.reader);
    out.wait_for("size1", |b| plain(b).contains("size1:80x24"));
    pty.control
        .resize(crabitty_pty::WinSize {
            cols: 100,
            rows: 30,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    send(&mut pty.writer, b"\r");
    out.wait_for("size2", |b| plain(b).contains("size2:100x30"));
    assert!(wait(pty.child).success());
    out.wait_eof();
}

/// Broken, this shows a gated read that does not wake when the gate
/// closes while it waits for a silent program, or bytes lost or doubled
/// across a pause (a cancelled read that took bytes and dropped them).
#[test]
fn pause_and_resume_with_a_read_pending() {
    let mut pty = hosted(command("cmd.exe", &["/d", "/q"]));
    let gate = std::sync::Arc::new(Gate::new().unwrap());
    let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<u8>, &'static str>>();
    let reader_gate = std::sync::Arc::clone(&gate);
    let mut reader = pty.reader;
    let reading = std::thread::spawn(move || {
        let mut buf = vec![0u8; 4096];
        loop {
            match reader.read_gated(&mut buf, &reader_gate) {
                Ok(Gated::Done(0)) => {
                    let _ = tx.send(Err("eof"));
                    return;
                }
                Ok(Gated::Done(n)) => {
                    let _ = tx.send(Ok(buf[..n].to_vec()));
                }
                Ok(Gated::Paused) => {
                    let _ = tx.send(Err("paused"));
                    while reader_gate.is_paused() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                Err(_) => {
                    let _ = tx.send(Err("error"));
                    return;
                }
            }
        }
    });
    let mut seen = Vec::new();
    let take_until = |what: &str, seen: &mut Vec<u8>| {
        let end = Instant::now() + TIMEOUT;
        while !plain(seen).contains(what) {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(Ok(b)) => seen.extend_from_slice(&b),
                other => panic!("waiting for {what}: {other:?}; so far {:?}", plain(seen)),
            }
        }
    };
    send(&mut pty.writer, b"echo first-mark\r");
    take_until("first-markfirst-mark", &mut seen);
    // Let the output settle so the reader waits with nothing to read.
    std::thread::sleep(Duration::from_millis(500));
    while let Ok(Ok(b)) = rx.try_recv() {
        seen.extend_from_slice(&b);
    }
    let t = Instant::now();
    gate.pause();
    // Bytes the console sent in the last moment may come first; then the
    // pending read must answer that it paused.
    loop {
        match rx.recv_timeout(TIMEOUT) {
            Ok(Ok(b)) => seen.extend_from_slice(&b),
            Ok(Err("paused")) => break,
            other => panic!("a pending gated read did not pause: {other:?}"),
        }
    }
    eprintln!(
        "OBSERVED: a pending gated read paused {:?} after the pause",
        t.elapsed()
    );
    send(&mut pty.writer, b"echo second-mark\r");
    std::thread::sleep(Duration::from_millis(700));
    assert!(rx.try_recv().is_err(), "read while paused");
    gate.resume();
    take_until("second-mark", &mut seen);
    let text = plain(&seen);
    eprintln!("OBSERVED: text across the pause: {text:?}");
    assert_eq!(text.matches("first-mark").count(), 2, "{text}");
    pty.control.terminate();
    wait(pty.child);
    let _ = reading.join();
}

/// The numbers of `L<n>E` lines in the order they appear.
fn numbers(bytes: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'L' {
            let mut j = i + 1;
            let mut n: u64 = 0;
            while j < bytes.len() && bytes[j].is_ascii_digit() && j - i < 12 {
                n = n * 10 + u64::from(bytes[j] - b'0');
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b'E' {
                out.push(n);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

const COUNTER: &str = "PTY_TEST_COUNTER";
const CLAIMANT: &str = "PTY_TEST_CLAIMANT";
const CLAIM_OUT: &str = "PTY_TEST_CLAIM_OUT";

/// Broken, this shows output lost or read twice when another process
/// claims a pane in the middle of its output (the live upgrade and a
/// window's pane becoming a session's), or the claimant not getting the
/// rest of the output and the program's exit.
#[test]
fn a_claim_mid_stream_loses_and_doubles_nothing() {
    // Inside the pane: print numbered lines for 5 s.
    if let Some(ms) = std::env::var_os(COUNTER) {
        let total: u64 = ms.to_str().and_then(|s| s.parse().ok()).unwrap_or(5000);
        let start = Instant::now();
        let mut out = std::io::stdout().lock();
        let mut k = 0u64;
        while start.elapsed() < Duration::from_millis(total) {
            let due = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            while k < due {
                k += 1;
                let _ = write!(out, "L{k}E\r\n");
            }
            let _ = out.flush();
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = write!(out, "COUNT-DONE {k}\r\n");
        let _ = out.flush();
        return;
    }
    // The claimant: a claim on standard input, everything read into a file.
    if std::env::var_os(CLAIMANT).is_some() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        let claim = parse_claim(&line).expect("a claim line");
        let pid = claim.child_pid;
        let pty = adopt(PtyHandover { claim, pid }).expect("claim the pane");
        let out = Collector::start(pty.reader);
        let status = wait(pty.child);
        let bytes = out.wait_eof();
        std::fs::write(std::env::var_os(CLAIM_OUT).unwrap(), &bytes).unwrap();
        println!("CLAIMANT-EXIT {:?}", status.code);
        return;
    }
    let file = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("pty-claimed.bin");
    let _ = std::fs::remove_file(&file);
    let mut counter = Command {
        program: std::env::current_exe().unwrap().into_os_string(),
        args: [
            "--exact",
            "a_claim_mid_stream_loses_and_doubles_nothing",
            "--nocapture",
            "--test-threads=1",
        ]
        .iter()
        .map(Into::into)
        .collect(),
        inherit_env: true,
        ..Command::default()
    };
    counter.env.push((COUNTER.into(), Some("5000".into())));
    let pty = hosted(counter);
    // The claimant waits before the hand-over, so that the pause is short.
    let mut claimant = helper(
        "a_claim_mid_stream_loses_and_doubles_nothing",
        CLAIMANT,
        &[(CLAIM_OUT, file.display().to_string())],
    );
    let gate = std::sync::Arc::new(Gate::new().unwrap());
    let reader_gate = std::sync::Arc::clone(&gate);
    let mut reader = pty.reader;
    let reading = std::thread::spawn(move || {
        let mut got = Vec::new();
        let mut buf = vec![0u8; 8192];
        loop {
            match reader.read_gated(&mut buf, &reader_gate) {
                Ok(Gated::Done(0)) | Err(_) => return (got, false),
                Ok(Gated::Done(n)) => got.extend_from_slice(&buf[..n]),
                Ok(Gated::Paused) => return (got, true),
            }
        }
    });
    std::thread::sleep(Duration::from_millis(2500));
    gate.pause();
    let (a, paused) = reading.join().unwrap();
    assert!(paused, "the reader ended before the pause");
    let h = pty.control.handover().unwrap();
    let mut stdin = claimant.stdin.take().unwrap();
    writeln!(stdin, "{}", claim_line(&h.claim)).unwrap();
    drop(stdin);
    pty.control.release();
    drop(pty.writer);
    drop(pty.control);
    let stdout = claimant.stdout.take().unwrap();
    let exit = line_with(stdout, "CLAIMANT-EXIT");
    let _ = with_timeout("claimant", move || claimant.wait());
    let b = std::fs::read(&file).unwrap();
    let (na, nb) = (numbers(&a), numbers(&b));
    // A read ends wherever the bytes waiting in the pipe end, not at a line
    // end, so one line may begin in `a` and end in `b`. The lines are
    // therefore counted in the two parts put back together, in order: a
    // byte lost or read twice at the hand-over still shows as a number
    // missing or doubled.
    let mut joined = a.clone();
    joined.extend_from_slice(&b);
    let all = numbers(&joined);
    let max = all.iter().copied().max().unwrap_or(0);
    let mut seen = vec![0u32; usize::try_from(max).unwrap() + 1];
    for &n in &all {
        seen[usize::try_from(n).unwrap()] += 1;
    }
    let missing: Vec<u64> = (1..=max).filter(|&n| seen[n as usize] == 0).collect();
    let doubled: Vec<u64> = (1..=max).filter(|&n| seen[n as usize] > 1).collect();
    eprintln!(
        "OBSERVED: before the claim {} lines ({:?}..{:?}), after it {} lines ({:?}..{:?}); \
         missing {} {:?}, doubled {} {:?}; {exit}",
        na.len(),
        na.first(),
        na.last(),
        nb.len(),
        nb.first(),
        nb.last(),
        missing.len(),
        &missing[..missing.len().min(10)],
        doubled.len(),
        &doubled[..doubled.len().min(10)],
    );
    assert!(!na.is_empty() && !nb.is_empty());
    assert!(
        String::from_utf8_lossy(&b).contains("COUNT-DONE"),
        "the claimant did not see the end"
    );
    assert!(missing.is_empty(), "{missing:?}");
    assert!(doubled.is_empty(), "{doubled:?}");
    assert_eq!(exit, "CLAIMANT-EXIT Some(0)");
    wait(pty.child);
}

const HOLDER: &str = "PTY_TEST_HOLDER";
const HOLDER_ARMS: &str = "PTY_TEST_HOLDER_ARMS";

/// The holder that dies: starts a hosted pane, says its program (and,
/// armed, the claim) and exits at once, without closing anything.
fn die_as_holder() {
    let program = if std::env::var_os(HOLDER_ARMS).is_some() {
        command("cmd.exe", &["/d", "/q"])
    } else {
        command("ping.exe", &["-n", "120", "127.0.0.1"])
    };
    let pty = spawn_hosted_at(&options(program), &host()).expect("hosted pane");
    println!("PROGRAM {}", pty.child.id());
    if std::env::var_os(HOLDER_ARMS).is_some() {
        let h = pty.control.handover().expect("arm");
        println!("{}", claim_line(&h.claim));
    }
    let _ = std::io::stdout().flush();
    std::process::exit(0);
}

/// Broken, this shows the program of a pane whose holder died (without
/// arming) left running where nobody can reach it.
#[test]
fn a_holder_gone_without_arm_ends_the_pane() {
    if std::env::var_os(HOLDER).is_some() {
        die_as_holder();
    }
    let mut h = helper("a_holder_gone_without_arm_ends_the_pane", HOLDER, &[]);
    let line = line_with(h.stdout.take().unwrap(), "PROGRAM ");
    let _ = with_timeout("holder", move || h.wait());
    let pid: u32 = line["PROGRAM ".len()..].trim().parse().unwrap();
    let took = ends_within(pid, Duration::from_secs(20));
    eprintln!("OBSERVED: holder gone without arm: the program ended after {took:?}");
    assert!(took.is_some(), "the program outlived its holder");
}

/// Broken, this shows an armed pane ended as soon as its holder died
/// (a live upgrade would lose it), a claim with a wrong secret
/// accepted, or a wrong secret using up the arm.
#[test]
fn a_holder_gone_with_arm_keeps_the_pane_for_its_claim() {
    if std::env::var_os(HOLDER).is_some() {
        die_as_holder();
    }
    let mut h = helper(
        "a_holder_gone_with_arm_keeps_the_pane_for_its_claim",
        HOLDER,
        &[(HOLDER_ARMS, "1".into())],
    );
    let out = h.stdout.take().unwrap();
    let line = line_with(out, "CLAIM ");
    let _ = with_timeout("holder", move || h.wait());
    let real = parse_claim(&line).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let still = alive(real.child_pid);
    eprintln!("OBSERVED: armed, holder gone 1 s ago: program still runs: {still}");
    assert!(still);
    let mut wrong = real.clone();
    wrong.token.0[0] ^= 1;
    let refused = claim(&wrong);
    eprintln!(
        "OBSERVED: a claim with a wrong secret: {:?}",
        refused.as_ref().err()
    );
    assert!(refused.is_err());
    let pid = real.child_pid;
    let mut pty = adopt(PtyHandover { claim: real, pid }).expect("claim");
    let out = Collector::start(pty.reader);
    send(&mut pty.writer, b"echo claimed-ok\r");
    out.wait_for("claimed-ok", |b| plain(b).contains("claimed-okclaimed-ok"));
    send(&mut pty.writer, b"exit 3\r");
    let status = wait(pty.child);
    assert_eq!(status.code, Some(3));
    out.wait_eof();
}

/// Broken, this shows a pane outliving its host (or its holder never
/// learning that it ended) when the host is killed.
#[test]
fn killing_the_host_ends_the_pane() {
    let pty = hosted(command("cmd.exe", &["/d", "/q"]));
    // An arm gives the claim, which names the host.
    let h = pty.control.handover().unwrap();
    let host_pid = h.claim.host_pid;
    let out = Collector::start(pty.reader);
    let t = Instant::now();
    let killed = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &host_pid.to_string()])
        .output()
        .unwrap();
    assert!(killed.status.success(), "{killed:?}");
    let status = wait(pty.child);
    let ended = t.elapsed();
    out.wait_eof();
    eprintln!(
        "OBSERVED: host killed: the program ended after {ended:?} with {status:?}; \
         end of output after {:?}",
        t.elapsed()
    );
}

/// Broken, this shows the job handle the host gave not reaching the
/// processes the program started (a close with a grace could not end
/// them) or not ending them.
#[test]
fn the_duplicated_job_handle_ends_the_job() {
    let pty = hosted(cmd(
        "start /min ping -n 120 127.0.0.1 & ping -n 120 127.0.0.1",
    ));
    let first = pty.child.id();
    let end = Instant::now() + TIMEOUT;
    let mut seen = crabitty_pty::session_groups(first).unwrap();
    while seen.len() < 3 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
        seen = crabitty_pty::session_groups(first).unwrap();
    }
    eprintln!("OBSERVED: the hosted pane's job: {seen:?} (first program {first})");
    assert!(seen.contains(&first) && seen.len() >= 3, "{seen:?}");
    assert!(crabitty_pty::leads_session(first).unwrap());
    let n = crabitty_pty::terminate_groups(first).unwrap();
    eprintln!("OBSERVED: ended {n} processes through the duplicated job");
    assert!(n >= 3);
    while !crabitty_pty::session_groups(first).unwrap().is_empty() {
        assert!(Instant::now() < end, "the job's processes outlived its end");
        std::thread::sleep(Duration::from_millis(50));
    }
    wait(pty.child);
}

/// Broken, this shows the foreground program or the folder of a hosted
/// shell not found (they are keyed on the shell's process id, whose
/// parent is now the host).
#[test]
fn foreground_program_and_folder_of_a_hosted_shell() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hosted cwd");
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    let shown = dir.display().to_string();
    let dir_plain = PathBuf::from(shown.strip_prefix(r"\\?\").unwrap_or(&shown));
    let mut c = command("cmd.exe", &["/d", "/q"]);
    c.cwd = Some(dir_plain.clone());
    let mut pty = hosted(c);
    let shell = pty.child.id();
    let out = Collector::start(pty.reader);
    send(&mut pty.writer, b"ping -n 30 127.0.0.1 >nul\r");
    let end = Instant::now() + TIMEOUT;
    let mut fg = crabitty_pty::winprocess::foreground(shell);
    while fg.as_ref().is_none_or(|f| f.pid == shell) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
        fg = crabitty_pty::winprocess::foreground(shell);
    }
    let folder = crabitty_pty::winprocess::current_folder(shell);
    eprintln!("OBSERVED: hosted shell's foreground {fg:?}, folder {folder:?}");
    assert!(
        fg.as_ref()
            .and_then(|f| f.name.as_deref())
            .is_some_and(|n| n.eq_ignore_ascii_case("ping.exe")),
        "{fg:?}"
    );
    assert_eq!(folder, Some(dir_plain));
    assert!(crabitty_pty::leads_session(shell).unwrap());
    pty.control.terminate();
    wait(pty.child);
    out.wait_eof();
}
