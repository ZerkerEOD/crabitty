//! The Phase 5 budgets of spec 22, measured (ignored by default; timings
//! mean nothing in a debug build). `scripts/phase5/bench.sh` builds the
//! workspace in release and runs these with the tui frame bench and the
//! rules bench, printing one table. Each bench prints lines
//! `BENCH|<metric>|<value>|<budget>|<note>`; nothing is asserted (the
//! budgets hold on the reference machine, ADR 0117; a CI host is only a
//! sanity check).
//!
//! ```text
//! cargo build --release --workspace --all-features --bins
//! cargo test --release -p <sessiond package> --test exit_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Not measured here: the GUI session window (warm window + 30 ms, needs
//! a display), flood fairness, the relay's heartbeat handling at 1 000
//! daemons (the Go relay's own benchmark in the services repository), and
//! the protocol attach through a delay-injecting transport (measured on
//! the local socket: the budget's "2 RTT" is then about zero).

#![cfg(target_os = "linux")]

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::{Pane, PaneOptions};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
use crabitty_session_proto::msg::ClientKind;
use crabitty_sessiond::testing::{TestDaemon, TestOptions, built_binary, private_root};
use crabitty_vt_core::Terminal;
use support::{Client, LocalDialer, NoWake, corpus_lines};

fn report(metric: &str, value: &str, budget: &str, note: &str) {
    println!("BENCH|{metric}|{value}|{budget}|{note}");
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Median and 95th percentile.
fn stats(mut v: Vec<f64>) -> (f64, f64) {
    v.sort_by(f64::total_cmp);
    let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    (at(0.5), at(0.95))
}

fn applied(o: &IntentOutcome) -> bool {
    matches!(o, IntentOutcome::Applied { .. })
}

/// A session of four panes (2×2) at 200×60, each with 1 000 rows of
/// coloured history; returns the panes.
fn four_panes(td: &TestDaemon, name: &str) -> Vec<PaneId> {
    let mut c = Client::attach(td, ClientKind::Gui, name, true, 200, 60, |_| {});
    let p1 = *td.scripts().started().last().expect("a pane");
    let mut panes = vec![p1];
    for (from, axis) in [
        (p1, Axis::Horizontal),
        (p1, Axis::Vertical),
        (p1, Axis::Vertical),
    ] {
        let core = c.core_of(from);
        let o = c.intent(Intent::Split {
            pane: PaneId(core.0),
            axis,
            launch: Launch::default(),
        });
        assert!(applied(&o), "{o:?}");
        panes.push(*td.scripts().started().last().expect("a pane"));
    }
    for (i, p) in panes.iter().enumerate() {
        td.scripts().output(*p, &corpus_lines(0, 1000));
        td.scripts()
            .output(*p, format!("pane-{i}-ready").as_bytes());
    }
    // Every pane's output is in its engine before the measurements.
    std::thread::sleep(Duration::from_millis(500));
    drop(c);
    panes
}

#[test]
#[ignore = "benchmark: scripts/phase5/bench.sh"]
fn protocol_attach() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .expect("daemon");
    let panes = four_panes(&td, "attach");
    let mut times = Vec::new();
    for _ in 0..30 {
        let start = Instant::now();
        let mut c = Client::attach(&td, ClientKind::Gui, "attach", false, 200, 60, |_| {});
        loop {
            c.pump();
            if panes.iter().all(|p| {
                c.view()
                    .facts
                    .iter()
                    .find(|(_, f)| f.pane == *p)
                    .is_some_and(|(core, _)| c.panes.contains_key(core))
            }) {
                break;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        times.push(ms(start.elapsed()));
        drop(c);
    }
    let (p50, p95) = stats(times);
    report(
        "protocol attach, 4 panes 200x60, local socket (ms p50 / p95)",
        &format!("{p50:.2} / {p95:.2}"),
        "<= 2 RTT + 20 ms",
        "transport ready to every visible pane restored; RTT about 0 here",
    );
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// An outer terminal running `client attach -t NAME` against `td`.
fn outer(td: &TestDaemon, exe: &Path, name: &str, cols: u16, rows: u16) -> Pane {
    let home = td.root.join("outer-home");
    let run = td.root.join("outer-run");
    for d in [&home, &run] {
        use std::os::unix::fs::DirBuilderExt as _;
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(d);
    }
    let mut line = String::from("exec env -i");
    for (k, v) in [
        ("HOME".to_owned(), home.display().to_string()),
        ("XDG_RUNTIME_DIR".to_owned(), run.display().to_string()),
        ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ("TERM".to_owned(), "xterm-256color".to_owned()),
        ("LANG".to_owned(), "C.UTF-8".to_owned()),
        (
            format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX),
            td.socket.display().to_string(),
        ),
    ] {
        line.push(' ');
        line.push_str(&quote(&format!("{k}={v}")));
    }
    line.push(' ');
    line.push_str(&quote(&exe.display().to_string()));
    line.push_str(" client attach -t ");
    line.push_str(&quote(name));
    let mut shell = crabitty_config::model::Shell {
        program: Some("/bin/sh".into()),
        args: vec!["-c".into(), line],
        ..crabitty_config::model::Shell::default()
    };
    shell.term = Some("xterm-256color".into());
    let mut command =
        crabitty_core::env::child_command(&shell, &crabitty_core::LaunchOptions::default(), &[]);
    command.cwd = Some(home);
    let mut opts = PaneOptions {
        command,
        size: Default::default(),
        engine: crabitty_vt_core::Config::default(),
    };
    opts.size.cols = cols;
    opts.size.rows = rows;
    Pane::spawn_local(opts, Arc::new(NoWake)).expect("spawn the client")
}

fn screen_has(t: &Terminal, needles: &[String]) -> bool {
    let g = t.grid();
    let mut text = String::new();
    let mut r = 0;
    while let Some(row) = g.active_row(r) {
        text.push_str(&row.text());
        text.push('\n');
        r += 1;
    }
    needles.iter().all(|n| text.contains(n.as_str()))
}

#[test]
#[ignore = "benchmark: scripts/phase5/bench.sh"]
fn in_terminal_attach() {
    let Some(exe) = built_binary(crabitty_brand::SESSION_BINARY_NAME) else {
        report(
            "in-terminal attach",
            "not run",
            "<= 60 ms p50, <= 100 ms p95",
            "session executable not built",
        );
        return;
    };
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .expect("daemon");
    let panes = four_panes(&td, "tattach");
    let mut needles: Vec<String> = (0..panes.len())
        .map(|i| format!("pane-{i}-ready"))
        .collect();
    needles.push("tattach".into());
    let mut times = Vec::new();
    for _ in 0..15 {
        let start = Instant::now();
        let o = outer(&td, &exe, "tattach", 200, 61);
        let end = start + Duration::from_secs(20);
        loop {
            if screen_has(&o.lock(), &needles) {
                break;
            }
            assert!(Instant::now() < end, "no complete first frame");
            std::thread::sleep(Duration::from_micros(500));
        }
        times.push(ms(start.elapsed()));
        drop(o);
        std::thread::sleep(Duration::from_millis(100));
    }
    let (p50, p95) = stats(times);
    report(
        "in-terminal attach, 4 panes 200x60 (ms p50 / p95)",
        &format!("{p50:.1} / {p95:.1}"),
        "<= 60 / <= 100",
        "exec of `client attach` to the first complete frame in an outer engine (includes the PTY and sh start)",
    );
}

/// Keystroke to echo through a pane running `cat`, until `moved` sees
/// the cursor move; `write` sends one byte.
fn echo_times(
    n: usize,
    write: &dyn Fn(&[u8]),
    cursor: &dyn Fn() -> (u16, u16),
    pump: &mut dyn FnMut(),
) -> Vec<f64> {
    let mut out = Vec::with_capacity(n);
    // Wait for the program to be ready: the first echo.
    write(b"x");
    let end = Instant::now() + Duration::from_secs(20);
    let start_pos = cursor();
    while cursor() == start_pos && Instant::now() < end {
        pump();
        std::thread::sleep(Duration::from_millis(1));
    }
    for i in 0..n {
        if i % 50 == 49 {
            let before = cursor();
            write(b"\r");
            while cursor() == before {
                pump();
                std::hint::spin_loop();
            }
        }
        let before = cursor();
        let start = Instant::now();
        write(b"k");
        while cursor() == before {
            pump();
            std::hint::spin_loop();
        }
        out.push(ms(start.elapsed()));
    }
    out
}

#[test]
#[ignore = "benchmark: scripts/phase5/bench.sh"]
fn keystroke_overhead() {
    let n = 400;
    // Direct: a core pane on a PTY running cat.
    let mut opts = PaneOptions {
        command: crabitty_core::env::child_command(
            &crabitty_config::model::Shell {
                program: Some("/bin/cat".into()),
                ..crabitty_config::model::Shell::default()
            },
            &crabitty_core::LaunchOptions::default(),
            &[],
        ),
        size: Default::default(),
        engine: crabitty_vt_core::Config::default(),
    };
    opts.size.cols = 80;
    opts.size.rows = 24;
    let direct = Pane::spawn_local(opts, Arc::new(NoWake)).expect("cat on a pty");
    let d = echo_times(
        n,
        &|b| direct.write(b.to_vec()),
        &|| {
            let c = direct.lock().cursor();
            (c.row, c.col)
        },
        &mut || {},
    );
    drop(direct);

    // Through the daemon: the same program in a session pane, a client.
    let td = TestDaemon::start().expect("daemon");
    let mut c = Client::attach_launch(
        &td,
        ClientKind::Gui,
        "keys",
        80,
        24,
        Launch {
            argv: Some(vec!["/bin/cat".into()]),
            ..Launch::default()
        },
    );
    let w = c.view().facts[0].1.pane;
    let core = c.core_of(w);
    c.wait("the mirror", |c| c.panes.contains_key(&core));
    let sink = c.link.input_sink(core).expect("a sink");
    let cell = std::cell::RefCell::new(c);
    let s = echo_times(
        n,
        &|b| sink.send(b.to_vec()),
        &|| {
            let c = cell.borrow();
            let t = c.panes[&core].lock();
            let k = t.cursor();
            (k.row, k.col)
        },
        &mut || cell.borrow_mut().pump(),
    );
    let (d50, d95) = stats(d);
    let (s50, s95) = stats(s);
    report(
        "keystroke echo, direct PTY (ms p50 / p95)",
        &format!("{d50:.3} / {d95:.3}"),
        "reference",
        "core pane running cat",
    );
    report(
        "keystroke echo through the daemon (ms p50 / p95)",
        &format!("{s50:.3} / {s95:.3}"),
        "reference",
        "client input to the mirror's echo, local socket",
    );
    report(
        "keystroke overhead (ms p50 / p95)",
        &format!("{:.3} / {:.3}", s50 - d50, s95 - d95),
        "<= 0.5 / <= 2",
        "through the daemon minus direct",
    );
}

/// An ASCII file of about `mib` MiB (79 printable characters per line).
fn flood_file(dir: &Path, mib: usize) -> PathBuf {
    let p = dir.join("flood.txt");
    let mut s = String::with_capacity(mib << 20);
    let mut i = 0u64;
    while s.len() < mib << 20 {
        let line =
            format!("{i:08} the quick brown fox jumps over the lazy dog 0123456789 abcdefghij\n");
        s.push_str(&line[..line.len().min(80)]);
        i += 1;
    }
    std::fs::write(&p, s).expect("flood file");
    p
}

#[test]
#[ignore = "benchmark: scripts/phase5/bench.sh"]
fn flood_throughput() {
    let mib = 64;
    let dir = private_root().expect("dir");
    let file = flood_file(&dir, mib);
    let marker = "END-OF-FLOOD";
    let script = format!("cat {}; printf '{marker}\\n'; sleep 30", file.display());

    // Direct: a core pane.
    let mut opts = PaneOptions {
        command: crabitty_core::env::child_command(
            &crabitty_config::model::Shell {
                program: Some("/bin/sh".into()),
                args: vec!["-c".into(), script.clone()],
                ..crabitty_config::model::Shell::default()
            },
            &crabitty_core::LaunchOptions::default(),
            &[],
        ),
        size: Default::default(),
        engine: crabitty_vt_core::Config::default(),
    };
    opts.size.cols = 200;
    opts.size.rows = 60;
    let needle = vec![marker.to_owned()];
    let start = Instant::now();
    let direct = Pane::spawn_local(opts, Arc::new(NoWake)).expect("spawn");
    while !screen_has(&direct.lock(), &needle) {
        std::thread::sleep(Duration::from_millis(2));
    }
    let direct_s = start.elapsed().as_secs_f64();
    drop(direct);

    let td = TestDaemon::start().expect("daemon");
    let start = Instant::now();
    let mut c = Client::attach_launch(
        &td,
        ClientKind::Gui,
        "flood",
        200,
        60,
        Launch {
            argv: Some(vec!["/bin/sh".into(), "-c".into(), script]),
            ..Launch::default()
        },
    );
    let w = c.view().facts[0].1.pane;
    let core = c.core_of(w);
    loop {
        c.pump();
        if c.panes
            .get(&core)
            .is_some_and(|p| screen_has(&p.lock(), &needle))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let session_s = start.elapsed().as_secs_f64();
    let rate = |s: f64| mib as f64 / s;
    report(
        "flood, direct PTY (MiB/s)",
        &format!("{:.1}", rate(direct_s)),
        "reference",
        &format!("{mib} MiB ASCII cat into a 200x60 core pane"),
    );
    report(
        "flood through the daemon, one client (MiB/s)",
        &format!("{:.1}", rate(session_s)),
        "reference",
        "until the client's mirror shows the end marker",
    );
    report(
        "flood throughput relative to direct",
        &format!("{:.0} %", 100.0 * direct_s / session_s),
        ">= 70 %",
        "",
    );
    drop(c);
    drop(td);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "benchmark: scripts/phase5/bench.sh"]
fn snapshot_size_and_time() {
    let mut t = Terminal::new(crabitty_vt_core::Config {
        size: crabitty_vt_core::Size::new(200, 60),
        ..crabitty_vt_core::Config::default()
    });
    t.advance(&corpus_lines(0, 1060));
    let params = t.engine_params();
    let mut times = Vec::new();
    let mut sizes = (0, 0);
    for _ in 0..50 {
        let start = Instant::now();
        let s = t.save_state(&support::FULL);
        let e = crabitty_session_proto::snapshot::encode(
            &s,
            &params,
            &crabitty_session_proto::snapshot::EncodeOptions {
                history_rows: Some(1000),
                inline_images: false,
                seq: 0,
                input_ack: 0,
            },
        )
        .expect("encode");
        let z = crabitty_session_proto::compress_body(&e.bytes);
        times.push(ms(start.elapsed()));
        sizes = (e.bytes.len(), z.len());
    }
    let (p50, p95) = stats(times);
    report(
        "snapshot save + encode + compress, 200x60 + 1000 history rows (ms p50 / p95)",
        &format!("{p50:.2} / {p95:.2}"),
        "<= 5 ms",
        "coloured, wide-character and hyperlinked corpus rows",
    );
    report(
        "snapshot size (KiB raw / compressed)",
        &format!(
            "{:.1} / {:.1}",
            sizes.0 as f64 / 1024.0,
            sizes.1 as f64 / 1024.0
        ),
        "<= 64 KiB compressed",
        "",
    );
}

// ------------------------------------------------------------ daemon idle

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn proc_field(path: &str, key: &str) -> Option<u64> {
    std::fs::read_to_string(path)
        .ok()?
        .lines()
        .find(|l| l.starts_with(key))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// PSS in KiB and what was measured: the daemon turns `PR_SET_DUMPABLE`
/// off (spec 4.3), which makes its `smaps_rollup` readable only by root,
/// so without access this falls back to `VmRSS` (an upper bound of PSS).
fn pss(pid: u32) -> (u64, &'static str) {
    match proc_field(&format!("/proc/{pid}/smaps_rollup"), "Pss:") {
        Some(v) if v > 0 => (v, "PSS"),
        _ => (
            proc_field(&format!("/proc/{pid}/status"), "VmRSS:").unwrap_or(0),
            "RSS (smaps_rollup unreadable: the daemon is not dumpable)",
        ),
    }
}

/// CPU ticks (user + system) of the process.
fn cpu_ticks(pid: u32) -> u64 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let rest = s.rsplit(')').next().unwrap_or("");
    let f: Vec<&str> = rest.split_whitespace().collect();
    // Fields after the command: state is index 0, utime 11, stime 12.
    f.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
        + f.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
}

/// Context switches of every thread (wake-ups).
fn switches(pid: u32) -> u64 {
    let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return 0;
    };
    rd.flatten()
        .map(|t| {
            let p = t.path().join("status");
            let p = p.to_string_lossy();
            proc_field(&p, "voluntary_ctxt_switches:").unwrap_or(0)
                + proc_field(&p, "nonvoluntary_ctxt_switches:").unwrap_or(0)
        })
        .sum()
}

fn clock_ticks() -> f64 {
    Command::new("getconf")
        .arg("CLK_TCK")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(100.0)
}

#[test]
#[ignore = "benchmark: scripts/phase5/bench.sh"]
fn daemon_idle_cpu_and_memory() {
    let Some(exe) = built_binary(crabitty_brand::SESSION_BINARY_NAME) else {
        report("daemon idle", "not run", "", "session executable not built");
        return;
    };
    use std::os::unix::fs::DirBuilderExt as _;
    let root = private_root().expect("root");
    for sub in ["home", "config", "state", "data", "cache", "run", "s"] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root.join(sub))
            .unwrap();
    }
    let cfg = root.join("config").join(crabitty_brand::DIR_NAME);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cfg)
        .unwrap();
    std::fs::write(
        cfg.join("config.toml"),
        "shell.program = \"/bin/sh\"\nshell_integration.enabled = false\n",
    )
    .unwrap();
    let socket = root
        .join("s")
        .join(format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME));
    let d = |s: &str| root.join(s);
    let child = Command::new(&exe)
        .args(["daemon", "--foreground"])
        .env_clear()
        .env("HOME", d("home"))
        .env("XDG_CONFIG_HOME", d("config"))
        .env("XDG_STATE_HOME", d("state"))
        .env("XDG_DATA_HOME", d("data"))
        .env("XDG_CACHE_HOME", d("cache"))
        .env("XDG_RUNTIME_DIR", d("run"))
        .env("PATH", "/usr/bin:/bin")
        .env(
            format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX),
            &socket,
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("daemon");
    let daemon = Proc(child);
    let pid = daemon.0.id();
    let end = Instant::now() + Duration::from_secs(30);
    while !socket.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_secs(2));
    let (base, what) = pss(pid);
    report(
        "daemon PSS, no sessions (KiB)",
        &base.to_string(),
        "<= 8192 KiB",
        &format!("plugin host not started; measured as {what}"),
    );

    // One session, one pane: then nine more panes; an idle client.
    let dialer = LocalDialer::for_socket(&socket);
    let mut c = Client::attach_full(
        dialer,
        ClientKind::Gui,
        "idle",
        Some(Launch::default()),
        200,
        60,
        |_| {},
    );
    std::thread::sleep(Duration::from_secs(2));
    let (one, _) = pss(pid);
    for i in 0..9 {
        let focused = c.view().layout.focused_pane().expect("a pane");
        let o = c.intent(Intent::Split {
            pane: PaneId(focused.0),
            axis: if i % 2 == 0 {
                Axis::Horizontal
            } else {
                Axis::Vertical
            },
            launch: Launch::default(),
        });
        assert!(applied(&o), "{o:?}");
    }
    std::thread::sleep(Duration::from_secs(3));
    let (ten, _) = pss(pid);
    report(
        "PSS per idle pane (KiB)",
        &format!("{:.0}", (ten.saturating_sub(one)) as f64 / 9.0),
        "<= 400 KiB",
        "(10 panes - 1 pane) / 9, 200x60 session, empty scrollback; shells are separate processes",
    );
    report(
        "daemon PSS, 1 session, 10 idle panes, 1 client (KiB)",
        &ten.to_string(),
        "",
        &format!("1 pane: {one} KiB"),
    );
    let window = Duration::from_secs(10);
    let (t0, s0) = (cpu_ticks(pid), switches(pid));
    let start = Instant::now();
    while start.elapsed() < window {
        c.pump();
        std::thread::sleep(Duration::from_millis(100));
    }
    let (t1, s1) = (cpu_ticks(pid), switches(pid));
    let secs = start.elapsed().as_secs_f64();
    let cpu = (t1 - t0) as f64 / clock_ticks() / secs * 100.0;
    report(
        "daemon idle CPU, 10 idle panes, 1 idle client (% of a core)",
        &format!("{cpu:.3}"),
        "<= 0.1 %",
        &format!("over {secs:.0} s; clock-tick resolution"),
    );
    report(
        "daemon idle wake-ups (per second, all threads)",
        &format!("{:.1}", (s1 - s0) as f64 / secs),
        "<= 1",
        "context switches of every daemon thread",
    );
    drop(c);
    drop(daemon);
    let _ = std::fs::remove_dir_all(&root);
}
