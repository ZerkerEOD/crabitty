//! The machine's figures through the daemon: no sampling without a
//! subscriber, each subscriber at its own period, what a guest and a
//! read-only connection are refused, commands only by this machine's own
//! names, and the sampler thread that ends with the last subscriber. A
//! private daemon with scripted panes (the samples are the real
//! machine's), in-process connections.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crabitty_session_proto::features;
use crabitty_session_proto::host_stats::{
    HostSample, STATS_ALL, STATS_CPU, STATS_DISK, STATS_MEM, STATS_UPTIME,
};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{
    Area, AttachParams, ClientKind, ControlMsg, Message, Role, SessionTarget,
};

use super::{COMMAND_EVERY, battery_state, disk_path};
use crate::msg::ActorMsg;
use crate::testing::{TestConn, TestDaemon, TestEvent, TestOptions, attach_params, eventually};

/// The command `up` of this machine's configuration: it prints a line.
fn config() -> String {
    let argv = if cfg!(windows) {
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        format!(
            r#"["{}\\System32\\cmd.exe", "/d", "/c", "echo figures-ok"]"#,
            system.replace('\\', "\\\\")
        )
    } else {
        r#"["/bin/sh", "-c", "echo figures-ok; echo second line"]"#.to_owned()
    };
    format!("sessiond.status_command.up.argv = {argv}\n")
}

fn daemon() -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        config_toml: config(),
        ..TestOptions::default()
    })
    .unwrap()
}

/// Sampler threads alive, samples taken.
fn counts(td: &TestDaemon) -> (usize, u64) {
    let (tx, rx) = mpsc::channel();
    assert!(td.handle().post(ActorMsg::TestStats(tx)));
    rx.recv_timeout(Duration::from_secs(10)).unwrap()
}

fn subscribe(c: &TestConn, every_ms: u32, what: u32, disks: &[&str], commands: &[&str]) {
    c.send(ControlMsg::StatsSubscribe {
        every_ms,
        what,
        disks: disks.iter().map(|d| (*d).to_owned()).collect(),
        commands: commands.iter().map(|d| (*d).to_owned()).collect(),
    });
}

/// The samples that came within `wait`.
fn samples(c: &TestConn, wait: Duration) -> Vec<HostSample> {
    let until = Instant::now() + wait;
    let mut out = Vec::new();
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match c.recv(left) {
            Some(TestEvent::Msg(Message::Control(ControlMsg::HostStats(s)))) => out.push(s),
            Some(_) => {}
            None => break,
        }
    }
    out
}

/// The next sample, within ten seconds.
fn sample(c: &TestConn) -> HostSample {
    match c.expect("HostStats", |m| matches!(m, ControlMsg::HostStats(_))) {
        ControlMsg::HostStats(s) => s,
        _ => unreachable!(),
    }
}

/// A folder every system has.
fn folder() -> String {
    std::env::temp_dir().to_string_lossy().into_owned()
}

/// Broken, this shows the daemon sampling (or a thread waiting) while
/// nobody subscribes, no sample at once on a subscription, or the thread
/// left running after the last subscriber left.
#[test]
fn nothing_is_sampled_without_a_subscriber_and_the_thread_ends_with_the_last() {
    let td = daemon();
    let c = td.connect();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(counts(&td), (0, 0), "no thread, no sample");
    subscribe(&c, 1000, STATS_MEM | STATS_UPTIME, &[], &[]);
    let s = sample(&c);
    assert!(s.at_ms > 0);
    assert!(s.disks.is_empty() && s.commands.is_empty());
    // Only what was asked for.
    assert_eq!(s.cpu_permille, None);
    assert_eq!(s.load_x100, None);
    assert_eq!(counts(&td).0, 1);
    // Unsubscribed: the thread ends, no sample comes, none is taken.
    c.send(ControlMsg::StatsUnsubscribe);
    eventually("the sampler thread ends", || counts(&td).0 == 0);
    let taken = counts(&td).1;
    assert!(samples(&c, Duration::from_millis(1500)).is_empty());
    assert_eq!(counts(&td).1, taken);
    // A connection that goes takes its subscription with it.
    let d = td.connect();
    subscribe(&d, 1000, STATS_ALL, &[], &[]);
    let _ = sample(&d);
    assert_eq!(counts(&td).0, 1);
    d.close();
    eventually("the sampler thread ends on disconnect", || {
        counts(&td).0 == 0
    });
    let _ = td.stop();
}

/// Broken, this shows a subscriber sent samples at another's period, a
/// period outside one second to a minute used as asked, or a new
/// subscription that did not replace the connection's last one.
#[test]
fn each_subscriber_gets_its_own_period() {
    let td = daemon();
    let fast = td.connect();
    let slow = td.connect();
    // Under the shortest period: one second.
    subscribe(&fast, 10, STATS_CPU | STATS_MEM, &[], &[]);
    subscribe(&slow, 60_000, STATS_MEM, &[], &[]);
    let got_fast = samples(&fast, Duration::from_millis(3400));
    let got_slow = samples(&slow, Duration::from_millis(100));
    assert!(
        (3..=5).contains(&got_fast.len()),
        "{} samples in 3.4 s at one a second",
        got_fast.len()
    );
    assert_eq!(got_slow.len(), 1, "one at once, the next a minute later");
    // From the second sample on, the processor's share is there.
    assert!(
        got_fast.iter().skip(1).any(|s| s.cpu_permille.is_some())
            || cfg!(not(any(target_os = "linux", target_os = "macos", windows)))
    );
    assert!(
        got_fast
            .iter()
            .all(|s| s.cpu_permille.is_none_or(|p| p <= 1000))
    );
    // A new subscription replaces the last: the fast one slows down.
    subscribe(&fast, 60_000, STATS_MEM, &[], &[]);
    let _ = samples(&fast, Duration::from_millis(200));
    assert!(samples(&fast, Duration::from_millis(1500)).is_empty());
    assert_eq!(counts(&td).0, 1, "one thread for every subscriber");
    let _ = td.stop();
}

/// Broken, this shows a guest sent the free space of the owner's folders
/// or a command's output, or refused the figures it may have; or the
/// owner refused its disks.
#[test]
fn a_guest_gets_no_disks_and_no_commands_and_the_rest() {
    let td = daemon();
    let owner = td.connect();
    let g = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["work"]);
    let f = folder();
    subscribe(&owner, 1000, STATS_MEM | STATS_DISK, &[&f], &["up"]);
    subscribe(&g, 1000, STATS_MEM | STATS_DISK, &[&f], &["up"]);
    let mut owner_cmd = false;
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until && !owner_cmd {
        let s = sample(&owner);
        assert_eq!(s.disks.len(), 1, "{s:?}");
        assert_eq!(s.disks[0].index, 0);
        assert!(s.disks[0].total.is_some(), "{s:?}");
        owner_cmd = s
            .commands
            .iter()
            .any(|(n, o)| n == "up" && o == "figures-ok");
    }
    assert!(
        owner_cmd,
        "the owner's command ran and only its first line came"
    );
    // A guest's subscription is taken (its kind list allows it; an error
    // would be read by its client as the answer to another request).
    let got = samples(&g, Duration::from_millis(2500));
    assert!(!got.is_empty(), "the guest is served the rest");
    for s in got {
        assert!(s.disks.is_empty(), "{s:?}");
        assert!(s.commands.is_empty(), "{s:?}");
        assert!(
            s.mem_total.is_some()
                || cfg!(not(any(target_os = "linux", target_os = "macos", windows)))
        );
    }
    let _ = td.stop();
}

/// Broken, this shows a command run by a name this machine does not
/// define (or by an invalid name), or run for a connection that may not
/// write: attached read-only, or with a read-only ceiling.
#[test]
fn commands_run_only_by_this_machine_s_names_and_never_read_only() {
    let td = daemon();
    let c = td.connect();
    subscribe(&c, 1000, STATS_MEM, &[], &["nope", "bad name", "up"]);
    let mut seen_up = false;
    for s in samples(&c, Duration::from_millis(3500)) {
        for (n, _) in &s.commands {
            assert_eq!(n, "up", "{s:?}");
            seen_up = true;
        }
    }
    assert!(seen_up);
    // A read-only ceiling.
    let ro = td.connect_as(ClientKind::Tui, features::OFFERED, Role::ReadOnly);
    subscribe(&ro, 1000, STATS_MEM, &[], &["up"]);
    for s in samples(&ro, Duration::from_millis(2500)) {
        assert!(s.commands.is_empty(), "{s:?}");
    }
    // Attached read-only after subscribing.
    let owner = td.connect();
    owner.send(ControlMsg::NewSession {
        name: Some("work".into()),
        launch: Launch::default(),
        size: Some(Area { cols: 80, rows: 24 }),
        attach: None,
    });
    owner.expect("Created", |m| matches!(m, ControlMsg::Created { .. }));
    let late = td.connect_as(ClientKind::Tui, features::OFFERED, Role::ReadWrite);
    subscribe(&late, 1000, STATS_MEM, &[], &["up"]);
    late.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: AttachParams {
            role: Role::ReadOnly,
            ..attach_params(80, 24)
        },
    });
    late.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    let _ = samples(&late, Duration::from_millis(1100));
    for s in samples(&late, Duration::from_millis(2500)) {
        assert!(s.commands.is_empty(), "{s:?}");
    }
    let _ = td.stop();
}

/// Broken, this shows a relative folder or one outside the length rule
/// read (from the daemon's own folder), `~` not taken as the home folder,
/// a "not charging" battery told as full, or a command run more often
/// than its interval.
#[test]
fn folders_battery_states_and_the_command_interval() {
    assert_eq!(disk_path("relative/folder"), None);
    assert_eq!(disk_path(""), None);
    assert_eq!(disk_path("a\0b"), None);
    let abs = folder();
    assert_eq!(disk_path(&abs), Some(std::path::PathBuf::from(&abs)));
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    if let Some(h) = home.filter(|h| !h.is_empty()) {
        let h = std::path::PathBuf::from(h);
        if h.is_absolute() {
            assert_eq!(disk_path("~"), Some(h.clone()));
            assert_eq!(disk_path("~/x"), Some(h.join("x")));
        }
    }
    use crabitty_hoststat::BatteryState as B;
    use crabitty_session_proto::host_stats::BatteryState as W;
    assert_eq!(battery_state(B::NotCharging), W::Unknown);
    assert_eq!(battery_state(B::Full), W::Full);
    assert_eq!(battery_state(B::Charging), W::Charging);
    assert_eq!(battery_state(B::Discharging), W::Discharging);
    assert_eq!(battery_state(B::Unknown), W::Unknown);
    assert!(COMMAND_EVERY >= Duration::from_secs(1));
}
