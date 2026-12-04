//! The daemon's idle budget (remote-sessions spec 22: "10 idle panes, one
//! idle client attached: at most 1 wake-up per second in total"), held by
//! the real daemon: the session executable as the daemon in a private
//! root, ten `/bin/sh` panes, the in-terminal client attached. Every
//! thread of the daemon is counted over a quiet window: its voluntary
//! context switches from `/proc/<pid>/task/*/status`, one each time it
//! waits again after a wake-up. Involuntary switches are other work
//! taking the core from a running thread (a loaded host), not a wake-up
//! the daemon asked for: they are printed, not counted. The keepalive
//! (spec 6.11: a `Ping` after 5 s without sending, either side) is the
//! only expected traffic.
//!
//! A debug build measures wake-ups as well as a release build does (they
//! are the code's structure, not its speed); its CPU time is only checked
//! loosely.

#![cfg(target_os = "linux")]

#[macro_use]
mod support;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use support::Root;

/// Spec 22's budget.
const WAKEUPS_PER_SECOND: f64 = 1.0;
/// What a second idle connection adds: its keep-alive, a ping each 5 s
/// that wakes its reader and its scheduler (three switches at most).
const KEEPALIVE_PER_SECOND: f64 = 0.6;
/// The window measured.
const WINDOW: Duration = Duration::from_secs(12);

fn field(text: &str, key: &str) -> u64 {
    text.lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Context switches per thread (`name/tid`): voluntary (the thread
/// waited: once per wake-up) and involuntary (preempted).
fn switches(pid: u32) -> BTreeMap<String, (u64, u64)> {
    let mut out = BTreeMap::new();
    let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return out;
    };
    for t in rd.flatten() {
        let status = std::fs::read_to_string(t.path().join("status")).unwrap_or_default();
        let name = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
        let n = (
            field(&status, "voluntary_ctxt_switches:"),
            field(&status, "nonvoluntary_ctxt_switches:"),
        );
        out.insert(
            format!("{}/{}", name.trim(), t.file_name().to_string_lossy()),
            n,
        );
    }
    out
}

/// User plus system CPU time of the process, in clock ticks.
fn cpu_ticks(pid: u32) -> u64 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let f: Vec<&str> = s
        .rsplit(')')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect();
    // After the command: state is field 0, utime 11, stime 12.
    let at = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    at(11) + at(12)
}

#[test]
fn an_idle_daemon_with_ten_panes_and_a_client_wakes_at_most_once_a_second() {
    idle_daemon(false);
}

/// The same with every pane followed by one `stream`: a screen that does
/// not change costs the daemon nothing per interval.
#[test]
fn an_idle_daemon_whose_ten_panes_are_streamed_wakes_at_most_once_a_second() {
    idle_daemon(true);
}

fn idle_daemon(streamed: bool) {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    let pid = root.daemon_pid().expect("daemon pid");

    let a = root.client(&["new", "-s", "idle"], 200, 60);
    a.attached("idle");
    a.shows("$");
    for i in 0..9 {
        a.prefix(if i % 2 == 0 { '%' } else { '"' });
        let want = i + 2;
        root.wait_until(&format!("{want} panes"), || {
            root.session("idle").is_some_and(|s| s["panes"] == want)
        });
    }
    // Let the shells print their prompts and the client settle.
    std::thread::sleep(Duration::from_secs(3));
    // One stream of all ten panes, at its shortest interval; its lines
    // are counted.
    let lines = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let _stream = streamed.then(|| {
        let mut args = vec!["ctl", "stream", "--json", "--interval", "50"];
        let targets: Vec<String> = (1..=10).map(|i| format!("idle:1.{i}")).collect();
        for t in &targets {
            args.extend(["-t", t.as_str()]);
        }
        let mut child = root
            .command(&args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("stream");
        let out = child.stdout.take().expect("stdout");
        let n = std::sync::Arc::clone(&lines);
        std::thread::spawn(move || {
            use std::io::BufRead as _;
            for _ in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });
        root.wait_until("the first frame of each pane", || {
            lines.load(std::sync::atomic::Ordering::Relaxed) >= 10
        });
        // The one look after each first frame.
        std::thread::sleep(Duration::from_secs(1));
        KillOnDrop(child)
    });
    let printed = lines.load(std::sync::atomic::Ordering::Relaxed);

    let (s0, t0) = (switches(pid), cpu_ticks(pid));
    let start = Instant::now();
    std::thread::sleep(WINDOW);
    let (s1, t1) = (switches(pid), cpu_ticks(pid));
    let secs = start.elapsed().as_secs_f64();

    let delta = |pick: fn(&(u64, u64)) -> u64| {
        let mut v: Vec<(String, u64)> = s1
            .iter()
            .map(|(k, n)| {
                let before = s0.get(k).map_or(0, pick);
                (k.clone(), pick(n).saturating_sub(before))
            })
            .filter(|(_, n)| *n > 0)
            .collect();
        v.sort_by_key(|b| std::cmp::Reverse(b.1));
        v
    };
    let busy = delta(|n| n.0);
    let preempted = delta(|n| n.1);
    let total: u64 = busy.iter().map(|(_, n)| n).sum();
    let rate = total as f64 / secs;
    // `CLK_TCK` is 100 on Linux.
    let cpu = (t1.saturating_sub(t0)) as f64 / 100.0 / secs * 100.0;
    eprintln!(
        "daemon idle: {rate:.2} wake-ups/s ({total} in {secs:.1} s), CPU {cpu:.3} % of a core, \
         {} threads; by thread: {busy:?}; preempted (not counted): {preempted:?}",
        s1.len()
    );
    // The stream is one more idle connection: its keep-alive is all it
    // may add. No frame is read, so neither the actor nor the pump wakes
    // for it.
    let budget = WAKEUPS_PER_SECOND + if streamed { KEEPALIVE_PER_SECOND } else { 0.0 };
    assert!(
        rate <= budget,
        "{rate:.2} wake-ups per second (budget {budget}); by thread: {busy:?}; \
         preempted (not counted): {preempted:?}"
    );
    if streamed {
        assert!(
            busy.iter().all(|(name, _)| name.starts_with("conn-")),
            "threads beside the connections woke: {busy:?}"
        );
    }
    // Clock-tick resolution (10 ms over the window) and a debug build: a
    // loose bound that a poll would still break.
    assert!(cpu <= 0.5, "CPU {cpu:.3} % of a core");
    // Nothing changed, so nothing was streamed.
    assert_eq!(
        lines.load(std::sync::atomic::Ordering::Relaxed),
        printed,
        "lines while idle"
    );
    drop(a);
}

/// A child process ended when the test is done with it.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
