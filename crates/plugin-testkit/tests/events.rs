//! Event delivery (plugins spec 6.5): subscriptions per kind, batching,
//! loss counting, output lines through the pane sink, commands from the
//! audit seam with its gap marker.

use std::time::{Duration, Instant, SystemTime};

use crabitty_core::events::CommandRecord;
use crabitty_core::layout::{PaneId, TabId, WindowId};
use crabitty_core::plugins::CoreEvent;
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_testkit::{FakePanes, Testkit, fixtures_dir};

fn probe() -> Testkit {
    Testkit::load(fixtures_dir().join("probe.wasm"))
        .manifest_file(fixtures_dir().join("probe/plugin.toml"))
        .trust(TrustLevel::Bundled)
        .pane(FakePanes::pane(1, "shell"), &[])
        .pane(FakePanes::pane(2, "other"), &[])
        .start()
        .unwrap()
}

/// (events received, lost reported) from the probe's `EVENTS` lines.
fn totals(kit: &Testkit) -> (u64, u64, usize) {
    let mut n = 0;
    let mut lost = 0;
    let mut batches = 0;
    for l in kit.log() {
        if let Some(rest) = l.strip_prefix("[info] EVENTS n=") {
            let (a, b) = rest.split_once(" lost=").unwrap();
            n += a.parse::<u64>().unwrap();
            lost += b.parse::<u64>().unwrap();
            batches += 1;
        }
    }
    (n, lost, batches)
}

#[test]
fn a_flood_is_batched_and_losses_are_counted() {
    let mut kit = probe();
    kit.run_action("subscribe", Some("bell"));
    assert_eq!(kit.last_result("subscribe"), "ok ()");
    const SENT: u64 = 5000;
    for _ in 0..SENT {
        kit.core_event(CoreEvent::Bell(PaneId(1)));
    }
    // A last event after the flood, so the loss marker is delivered.
    std::thread::sleep(Duration::from_millis(100));
    kit.core_event(CoreEvent::Bell(PaneId(1)));
    kit.wait_for("every event delivered or counted", |k| {
        let (n, lost, _) = totals(k);
        n + lost == SENT + 1
    });
    let (n, lost, batches) = totals(&kit);
    assert!(lost > 0, "a 5000-event burst overflows the 1024 queue");
    assert!(n >= 1024, "{n}");
    // At most 256 per batch.
    assert!(batches as u64 >= n / 256, "{batches} batches for {n}");
    // Kinds not subscribed are not delivered.
    let before = totals(&kit);
    kit.core_event(CoreEvent::TitleChanged(PaneId(1), "t".into()));
    kit.core_event(CoreEvent::Bell(PaneId(2)));
    kit.wait_for("the bell", |k| totals(k).0 == before.0 + 1);
}

#[test]
fn pane_lifecycle_and_settings_events() {
    let mut kit = probe();
    kit.run_action("subscribe", Some("panes,pane-state,settings,appearance"));
    kit.core_event(CoreEvent::PaneOpened {
        window: WindowId(1),
        tab: TabId(1),
        pane: PaneId(2),
    })
    .core_event(CoreEvent::TitleChanged(PaneId(2), "vim".into()))
    .core_event(CoreEvent::ConfigReloaded)
    .core_event(CoreEvent::Appearance(true))
    .core_event(CoreEvent::PaneClosed(PaneId(2)));
    kit.wait_for("five events", |k| totals(k).0 == 5);
}

#[test]
fn output_lines_only_for_subscribed_panes() {
    let mut kit = probe();
    assert!(
        !kit.fake.panes.output(1, &["before"]),
        "nobody listens: no sink"
    );
    kit.run_action("subscribe", Some("output"));
    assert!(kit.fake.panes.output(1, &["hello", "world"]));
    kit.wait_for("the output event", |k| {
        k.log().iter().any(|l| l == "[info] OUTPUT 1 hello|world")
    });
    let long = "x".repeat(10_000);
    kit.fake.panes.output(2, &[&long]);
    kit.wait_for("the cut line", |k| {
        k.log()
            .iter()
            .any(|l| l == "[info] OUTPUT 2 long len=4096 ellipsis=true")
    });
    // Delivery is a high-risk use: logged.
    kit.wait_for("the capability log", |k| {
        k.capability_uses()
            .iter()
            .any(|(c, _)| c == "scrollback.read")
    });
    // Unsubscribing removes the sinks.
    kit.run_action("subscribe", Some("none"));
    assert!(!kit.fake.panes.output(1, &["after"]));
}

fn record(exit: i32) -> CommandRecord {
    let now = Instant::now();
    CommandRecord {
        window: WindowId(1),
        tab: TabId(1),
        pane: PaneId(1),
        input_started: None,
        output_started: Some(now),
        finished: now,
        duration: Some(Duration::from_millis(5)),
        finished_at: SystemTime::now(),
        exit_code: Some(exit),
        cwd: Some("/tmp".into()),
        command: Some("make test".into()),
        facts: Default::default(),
        outcome: Default::default(),
    }
}

#[test]
fn commands_with_the_gap_marker() {
    let mut kit = probe();
    // Records before anyone attached are counted as a gap.
    kit.fake.commands.push(record(1));
    kit.fake.commands.push(record(2));
    kit.run_action("subscribe", Some("commands"));
    kit.fake.commands.push(record(3));
    kit.wait_for("the command and the gap", |k| {
        let log = k.log();
        log.iter()
            .any(|l| l == "[info] COMMAND pane=1 exit=Some(3)")
            && log
                .iter()
                .any(|l| l.contains("EVENTS") && l.ends_with("lost=2"))
    });
    // Unsubscribing detaches (a gap is recorded from then on).
    kit.run_action("subscribe", Some("none"));
    assert!(!kit.fake.commands.is_attached());
}
