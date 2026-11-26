//! The Rust SDK's windows example (`sdk/rust/examples/windows`) in the real
//! host: a component built for API 1.2 counts the windows, hears window
//! events, asks what the desktop can do and opens a window; without the
//! grants each of these is refused and nothing reaches the shell. The
//! component is committed (`fixtures/windows.wasm`; rebuilt by
//! `fixtures/build-sdk.sh`).

use std::time::{Duration, Instant};

use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::plugins::windows::{
    Parts, PlaceSupport, WindowAnswer, WindowCall, WindowEvent, WindowShown, WindowSnapshot,
};
use crabitty_core::plugins::{Invocation, PluginBridge};
use crabitty_plugin_testkit::{Testkit, fixtures_dir};

const ID: &str = "dev.example.windows";

fn manifest() -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../sdk/rust/examples/windows/plugin.toml"),
    )
    .unwrap()
}

fn window(id: u64) -> WindowSnapshot {
    WindowSnapshot {
        id: WindowId(id),
        session: false,
        name: format!("w{id}"),
        tabs: 1,
        panes: vec![PaneId(id * 10)],
        columns: 80,
        rows: 24,
        state: WindowShown::Normal,
        monitor: None,
        workspace: None,
        focused: id == 1,
    }
}

fn status(kit: &Testkit) -> Option<String> {
    kit.contributions()
        .status
        .iter()
        .find(|s| s.plugin == ID && s.item == "count")
        .map(|s| s.text.clone())
}

fn logged(kit: &Testkit, text: &str) -> bool {
    kit.log().iter().any(|l| l.contains(text))
}

/// The next call about windows that reached the shell's side.
fn next_call(kit: &mut Testkit) -> (u64, WindowCall) {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some((plugin, token, call)) = kit.host().take_window_calls().into_iter().next() {
            assert_eq!(plugin, ID);
            return (token, call);
        }
        assert!(
            Instant::now() < end,
            "no call about windows; log: {:#?}",
            kit.log()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn the_windows_example_counts_hears_events_and_opens_a_window() {
    let mut kit = Testkit::load(fixtures_dir().join("windows.wasm"))
        .manifest(manifest())
        .grant_all()
        .start()
        .unwrap();
    kit.wait_for("activation", |k| {
        logged(k, "activated by onStartupFinished")
    });
    kit.wait_for("the first count", |k| {
        status(k).as_deref() == Some("0 windows")
    });

    // The host asks once for a plugin that may see windows whether
    // windows of the last run can be brought back, and tells the plugin.
    let (token, call) = next_call(&mut kit);
    assert_eq!(call, WindowCall::RestorePending);
    kit.host()
        .window_reply(ID, token, Ok(WindowAnswer::Count(2)));
    kit.wait_for("the restore event", |k| {
        logged(k, "2 windows of the last run can be brought back")
    });

    // A window event reaches the component, which lists the windows.
    *kit.fake.panes.windows.lock().unwrap() = vec![window(1), window(2)];
    kit.host().window_event(WindowEvent::Opened(WindowId(2)));
    kit.wait_for("the count after the event", |k| {
        status(k).as_deref() == Some("2 windows")
    });

    // The action asks what a new window can get, then opens one with
    // exactly that; both calls wait for the shell's answer.
    kit.start_action("open", None, Invocation::default());
    let (token, call) = next_call(&mut kit);
    assert_eq!(call, WindowCall::Support);
    let own = Parts(Parts::STATE | Parts::SIZE);
    kit.host().window_reply(
        ID,
        token,
        Ok(WindowAnswer::Support(PlaceSupport {
            desktop: "Test".into(),
            read: own,
            before_show: own,
            after_show: Parts(Parts::STATE),
            note: String::new(),
        })),
    );
    let (token, call) = next_call(&mut kit);
    let WindowCall::Open {
        profile,
        argv,
        session,
        cwd,
        want,
    } = call
    else {
        panic!("not an open call: {call:?}")
    };
    assert!(profile.is_none() && argv.is_empty() && session.is_none() && cwd.is_none());
    assert_eq!(want.size, Some((120, 30)));
    assert_eq!(want.asked(), Parts(Parts::SIZE));
    kit.host().window_reply(
        ID,
        token,
        Ok(WindowAnswer::Opened {
            window: WindowId(3),
            pane: PaneId(30),
            placed: Parts(Parts::SIZE),
        }),
    );
    kit.wait_idle();
    assert!(
        logged(&kit, "window 3 opened with pane 30: got size"),
        "{:#?}",
        kit.log()
    );
    assert!(kit.host().take_window_calls().is_empty());
}

#[test]
fn without_the_grants_the_windows_example_is_refused_everything() {
    let mut kit = Testkit::load(fixtures_dir().join("windows.wasm"))
        .manifest(manifest())
        .grant("ui.status")
        .start()
        .unwrap();
    kit.wait_for("activation", |k| {
        logged(k, "activated by onStartupFinished")
    });
    kit.wait_for("the refused list", |k| logged(k, "no window count: denied"));

    // No event arrives, and the action is refused before the shell hears
    // of it.
    *kit.fake.panes.windows.lock().unwrap() = vec![window(1)];
    kit.host().window_event(WindowEvent::Opened(WindowId(1)));
    kit.run_action("open", None);
    assert!(logged(&kit, "open: denied"), "{:#?}", kit.log());
    assert_eq!(status(&kit), None, "no count without windows.read");
    assert!(
        kit.host().take_window_calls().is_empty(),
        "nothing reached the shell"
    );
    let refused = kit
        .log()
        .iter()
        .filter(|l| l.contains("no window count: denied"))
        .count();
    assert_eq!(refused, 1, "the event did not reach the plugin");
}
