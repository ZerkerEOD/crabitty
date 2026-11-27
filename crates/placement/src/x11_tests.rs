//! The X11 adapter against a stand-in for GDK and the window manager: no
//! display is opened.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;

const XID: u32 = 0x0420_0007;

/// What the stand-in window manager does with a move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wm {
    /// It moves the window.
    Obeys,
    /// It moves the window after this many more reads.
    Late(u32),
    /// It leaves the window where it is.
    Ignores,
}

#[derive(Debug)]
struct World {
    desktops: Desktops,
    /// The windows of this process and their desktops.
    windows: Vec<(u32, u32)>,
    wm: Wm,
    /// Moves waiting for `Late`.
    late: Option<(u32, u32, u32)>,
    /// Every call, in words.
    calls: Vec<String>,
    /// Calls that time out from now on.
    silent: bool,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<World>>);

impl Fake {
    fn new(windows: &[(u32, u32)]) -> Self {
        Self(Arc::new(Mutex::new(World {
            desktops: Desktops {
                supported: true,
                count: 4,
            },
            windows: windows.to_vec(),
            wm: Wm::Obeys,
            late: None,
            calls: Vec::new(),
            silent: false,
        })))
    }

    fn with(self, f: impl FnOnce(&mut World)) -> Self {
        f(&mut self.0.lock().unwrap());
        self
    }

    fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().calls.clone()
    }

    fn moves(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|c| c.starts_with("move"))
            .collect()
    }

    fn set(&self, xid: u32, desktop: u32) {
        let mut w = self.0.lock().unwrap();
        if let Some(win) = w.windows.iter_mut().find(|(x, _)| *x == xid) {
            win.1 = desktop;
        }
    }

    fn adapter(&self) -> X11 {
        let mut adapter =
            X11::connect(Box::new(self.clone())).expect("the stand-in offers desktops");
        adapter.settle = Duration::from_millis(50);
        adapter
    }
}

impl X11Calls for Fake {
    fn desktops(&mut self) -> Result<Desktops, PlaceError> {
        let mut w = self.0.lock().unwrap();
        w.calls.push("desktops".to_owned());
        if w.silent {
            return Err(PlaceError::Timeout);
        }
        Ok(w.desktops)
    }

    fn desktop_of(&mut self, xid: u32) -> Result<u32, PlaceError> {
        let mut w = self.0.lock().unwrap();
        w.calls.push(format!("read {xid:#x}"));
        if w.silent {
            return Err(PlaceError::Timeout);
        }
        if let Some((x, to, left)) = w.late {
            if left == 0 {
                w.late = None;
                if let Some(win) = w.windows.iter_mut().find(|(id, _)| *id == x) {
                    win.1 = to;
                }
            } else {
                w.late = Some((x, to, left - 1));
            }
        }
        w.windows
            .iter()
            .find(|(x, _)| *x == xid)
            .map(|(_, d)| *d)
            .ok_or(PlaceError::NotOurs)
    }

    fn move_to_desktop(&mut self, xid: u32, desktop: u32) -> Result<(), PlaceError> {
        let mut w = self.0.lock().unwrap();
        w.calls.push(format!("move {xid:#x} {desktop}"));
        if w.silent {
            return Err(PlaceError::Timeout);
        }
        if !w.windows.iter().any(|(x, _)| *x == xid) {
            return Err(PlaceError::NotOurs);
        }
        match w.wm {
            Wm::Obeys => {
                if let Some(win) = w.windows.iter_mut().find(|(x, _)| *x == xid) {
                    win.1 = desktop;
                }
            }
            Wm::Late(n) => w.late = Some((xid, desktop, n)),
            Wm::Ignores => {}
        }
        Ok(())
    }
}

fn ws(name: &str) -> Workspace {
    Workspace {
        name: name.to_owned(),
        number: name.parse().ok(),
    }
}

fn want(name: &str) -> Placement {
    Placement {
        workspace: Some(ws(name)),
        ..Placement::default()
    }
}

fn shown(xid: u32) -> Expect {
    Expect {
        xid: Some(xid),
        ..Expect::now()
    }
}

fn place(adapter: &mut X11, xid: u32, want: &Placement) -> Result<Done, PlaceError> {
    let ticket = adapter.before_show(&shown(xid), want)?;
    adapter.after_show(ticket, want)
}

#[test]
fn a_desktop_is_a_workspace_counted_from_one() {
    assert_eq!(workspace_of_desktop(0, 4), Some(ws("1")));
    assert_eq!(workspace_of_desktop(3, 4), Some(ws("4")));
    assert_eq!(workspace_of_desktop(4, 4), None, "out of range");
    assert_eq!(workspace_of_desktop(ALL_DESKTOPS, 4), None, "all desktops");
    // The last desktop a window manager could name has no `i32` number.
    assert_eq!(
        workspace_of_desktop(ALL_DESKTOPS - 1, u32::MAX),
        Some(Workspace {
            name: "4294967295".to_owned(),
            number: None,
        })
    );

    assert_eq!(desktop_of_workspace(&ws("1"), 4), Some(0));
    assert_eq!(desktop_of_workspace(&ws("4"), 4), Some(3));
    for name in [
        "0",
        "5",
        "01",
        "+2",
        "-1",
        " 2",
        "2 ",
        "2.0",
        "two",
        "",
        "1e1",
        "99999999999",
        "4294967296",
        "²",
    ] {
        assert_eq!(desktop_of_workspace(&ws(name), 4), None, "{name:?}");
    }
    // The name decides, not a number that came with it.
    let odd = Workspace {
        name: "mail".to_owned(),
        number: Some(2),
    };
    assert_eq!(desktop_of_workspace(&odd, 4), None);
    assert_eq!(
        desktop_of_workspace(&ws("4294967295"), u32::MAX),
        Some(u32::MAX - 1)
    );
}

#[test]
fn a_window_is_moved_to_its_desktop_once_it_shows() {
    let fake = Fake::new(&[(XID, 0)]);
    let mut adapter = fake.adapter();
    assert_eq!(adapter.caps(), Caps::x11());
    assert!(!adapter.caps().sets_before_show());
    assert_eq!(adapter.desktop().kind, DesktopKind::X11);
    assert_eq!(adapter.desktop().limit, None);

    let ticket = adapter.before_show(&shown(XID), &want("3")).unwrap();
    assert_eq!(
        fake.calls(),
        ["desktops"],
        "nothing before the window shows"
    );
    let done = adapter.after_show(ticket, &want("3")).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert!(done.complete());
    assert_eq!(done.facts.workspace, Some(ws("3")));
    assert_eq!(done.facts.floating, None);
    assert_eq!(fake.moves(), ["move 0x4200007 2"]);
}

#[test]
fn a_window_on_its_desktop_already_is_not_moved() {
    let fake = Fake::new(&[(XID, 2)]);
    let mut adapter = fake.adapter();
    let done = place(&mut adapter, XID, &want("3")).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert!(fake.moves().is_empty());
    assert_eq!(fake.calls(), ["desktops", "desktops", "read 0x4200007"]);
}

#[test]
fn a_window_manager_that_leaves_the_window_elsewhere_counts_as_not_put_back() {
    let fake = Fake::new(&[(XID, 0)]).with(|w| w.wm = Wm::Ignores);
    let mut adapter = fake.adapter();
    let done = place(&mut adapter, XID, &want("2")).unwrap();
    assert_eq!(done.workspace, Part::Failed);
    assert!(!done.complete());
    assert_eq!(done.facts.workspace, Some(ws("1")));
    assert_eq!(fake.moves().len(), 1, "asked once, never again");
    // A refusal is not a failure of the adapter.
    assert_eq!(adapter.caps(), Caps::x11());
}

#[test]
fn a_window_manager_that_moves_the_window_a_moment_later_is_waited_for() {
    let fake = Fake::new(&[(XID, 0)]).with(|w| w.wm = Wm::Late(2));
    let mut adapter = fake.adapter();
    let done = place(&mut adapter, XID, &want("2")).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(done.facts.workspace, Some(ws("2")));
}

#[test]
fn a_workspace_that_is_not_a_desktop_here_asks_nothing() {
    let fake = Fake::new(&[(XID, 0)]);
    let mut adapter = fake.adapter();
    for name in ["0", "5", "mail", "3:mail", "-1", "03", "two words"] {
        let done = place(&mut adapter, XID, &want(name)).unwrap();
        assert_eq!(done.workspace, Part::Failed, "{name:?}");
        assert_eq!(done.facts.workspace, Some(ws("1")));
    }
    assert!(fake.moves().is_empty());
    assert_eq!(adapter.caps(), Caps::x11());
}

#[test]
fn a_window_on_all_desktops_is_left_there() {
    let fake = Fake::new(&[(XID, ALL_DESKTOPS)]);
    let mut adapter = fake.adapter();
    let done = place(&mut adapter, XID, &want("2")).unwrap();
    assert_eq!(done.workspace, Part::Failed);
    assert_eq!(done.facts.workspace, None, "all desktops is no workspace");
    assert!(fake.moves().is_empty());
    // Read with nothing wanted: still no workspace is recorded.
    let done = place(&mut adapter, XID, &Placement::default()).unwrap();
    assert_eq!(done.workspace, Part::NotAsked);
    assert_eq!(done.facts.workspace, None);
}

#[test]
fn a_desktop_out_of_range_is_not_recorded() {
    let fake = Fake::new(&[(XID, 7)]);
    let mut adapter = fake.adapter();
    let done = place(&mut adapter, XID, &Placement::default()).unwrap();
    assert_eq!(done.facts.workspace, None);
    assert!(done.complete());
}

#[test]
fn what_x11_cannot_do_fails_and_the_rest_is_left_to_the_shell() {
    let fake = Fake::new(&[(XID, 1)]);
    let mut adapter = fake.adapter();
    let want = Placement {
        workspace: Some(ws("2")),
        monitor: Some("DP-1".to_owned()),
        floating: Some(true),
        position: Some((10, 20)),
        size: Some((640, 480)),
        state: None,
    };
    let done = place(&mut adapter, XID, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(done.monitor, Part::NotAsked);
    assert_eq!(done.size, Part::NotAsked);
    assert_eq!(done.floating, Part::Failed);
    assert_eq!(done.position, Part::Failed);
    assert!(fake.moves().is_empty());
}

#[test]
fn a_window_manager_without_desktops_gives_no_adapter() {
    for desktops in [
        Desktops {
            supported: false,
            count: 4,
        },
        Desktops {
            supported: true,
            count: 0,
        },
    ] {
        let fake = Fake::new(&[(XID, 0)]).with(|w| w.desktops = desktops);
        assert_eq!(
            X11::connect(Box::new(fake.clone())).err(),
            Some(Limit::Unsupported)
        );
        assert!(fake.moves().is_empty());
    }
    let silent = Fake::new(&[]).with(|w| w.silent = true);
    assert_eq!(X11::connect(Box::new(silent)).err(), Some(Limit::NoAnswer));
}

#[test]
fn a_window_manager_that_drops_desktops_later_turns_the_adapter_off() {
    let fake = Fake::new(&[(XID, 0)]);
    let mut adapter = fake.adapter();
    fake.0.lock().unwrap().desktops.supported = false;
    assert_eq!(
        place(&mut adapter, XID, &want("2")).err(),
        Some(PlaceError::Off)
    );
    assert_eq!(adapter.caps(), Caps::NONE);
    assert!(fake.moves().is_empty());
}

#[test]
fn a_window_without_an_x11_id_is_not_found() {
    let fake = Fake::new(&[(XID, 0)]);
    let mut adapter = fake.adapter();
    let ticket = adapter.before_show(&Expect::now(), &want("2")).unwrap();
    assert_eq!(
        adapter.after_show(ticket, &want("2")).err(),
        Some(PlaceError::NotFound)
    );
    // An id GDK does not know as one of this process's surfaces.
    assert_eq!(
        place(&mut adapter, 0x0999_0001, &want("2")).err(),
        Some(PlaceError::NotOurs)
    );
    assert!(fake.moves().is_empty());
    assert_eq!(adapter.caps(), Caps::x11());
}

#[test]
fn three_failures_in_a_row_turn_the_adapter_off() {
    let fake = Fake::new(&[(XID, 0)]);
    let mut adapter = fake.adapter();
    fake.0.lock().unwrap().silent = true;
    for _ in 0..3 {
        assert_eq!(adapter.caps(), Caps::x11());
        assert_eq!(
            place(&mut adapter, XID, &want("2")).err(),
            Some(PlaceError::Timeout)
        );
    }
    assert_eq!(adapter.caps(), Caps::NONE);
    let before = fake.calls().len();
    assert_eq!(
        place(&mut adapter, XID, &want("2")).err(),
        Some(PlaceError::Off)
    );
    assert!(adapter.poll().is_empty());
    assert_eq!(
        fake.calls().len(),
        before,
        "off means that nothing more is asked"
    );
}

#[test]
fn poll_reports_a_move_by_the_user_and_a_window_that_is_gone() {
    let fake = Fake::new(&[(XID, 0), (XID + 1, 1)]);
    let mut adapter = fake.adapter();
    let first = place(&mut adapter, XID, &Placement::default()).unwrap();
    let second = place(&mut adapter, XID + 1, &Placement::default()).unwrap();
    assert!(adapter.poll().is_empty(), "nothing moved");

    fake.set(XID, 3);
    assert_eq!(
        adapter.poll(),
        [Change {
            window: first.window,
            what: What::Moved(Facts {
                workspace: Some(ws("4")),
                ..Facts::default()
            }),
        }]
    );
    assert!(adapter.poll().is_empty(), "told once");

    fake.0
        .lock()
        .unwrap()
        .windows
        .retain(|(x, _)| *x != XID + 1);
    assert_eq!(
        adapter.poll(),
        [Change {
            window: second.window,
            what: What::Closed,
        }]
    );
    adapter.forget(first.window);
    let before = fake.calls().len();
    assert!(adapter.poll().is_empty());
    assert_eq!(fake.calls().len(), before, "no window, nothing read");
}

#[cfg(target_os = "linux")]
#[test]
fn the_worker_runs_the_x11_adapter() {
    let fake = Fake::new(&[(XID, 0)]);
    let calls = fake.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = crate::Worker::start(
        move || {
            let mut adapter = X11::connect(Box::new(calls)).unwrap();
            adapter.settle = Duration::from_millis(20);
            Box::new(adapter)
        },
        move || {
            let _ = tx.send(());
        },
    )
    .unwrap();
    let mut reports = Vec::new();
    let mut next = || {
        while reports.is_empty() {
            rx.recv_timeout(Duration::from_secs(20))
                .expect("the worker reports");
            reports.extend(worker.reports());
        }
        reports.remove(0)
    };
    let crate::Report::State { desktop, caps } = next() else {
        panic!("the state comes first");
    };
    assert_eq!(desktop.kind, DesktopKind::X11);
    assert_eq!(caps, Caps::x11());
    drop(next);
    worker.place(3, shown(XID), want("2"));
    let mut placed = None;
    while placed.is_none() {
        rx.recv_timeout(Duration::from_secs(20))
            .expect("the worker reports");
        for report in worker.reports() {
            if let crate::Report::Placed { key, done } = report {
                assert_eq!(key, 3);
                placed = Some(done);
            }
        }
    }
    let done = placed.unwrap();
    assert_eq!(done.workspace, Part::Applied);

    // The user moves the window; a refresh makes the worker read it.
    fake.set(XID, 3);
    worker.refresh();
    loop {
        rx.recv_timeout(Duration::from_secs(20))
            .expect("the worker reports");
        let got = worker.reports();
        if got.iter().any(|r| {
            *r == crate::Report::Changed(Change {
                window: done.window,
                what: What::Moved(Facts {
                    workspace: Some(ws("4")),
                    ..Facts::default()
                }),
            })
        }) {
            break;
        }
    }
}
