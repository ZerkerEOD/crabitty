//! Tests of the restore decisions. The ones that touch files use a
//! folder of their own under the system's temporary folder as the state
//! folder: nothing here reads the user's folders, and nothing opens a
//! window.

use std::path::{Path, PathBuf};

use crabitty_session_proto::ids as wire;
use crabitty_session_proto::intent::{Axis, SizePolicy};
use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};

use super::*;
use crate::launch::SessionWindow;
use crate::trace::TraceSink;
use crate::window_registry::{InstanceId, MonitorRecord};

const NOW: u64 = 1_800_000_000_000;

fn id(n: u8) -> InstanceId {
    InstanceId([n; 16])
}

fn tree(panes: &[u64]) -> Node {
    match panes {
        [p] => Node::Leaf(wire::PaneId(*p)),
        _ => {
            let (a, b) = panes.split_at(panes.len() / 2);
            Node::Split {
                axis: Axis::Horizontal,
                ratio_bits: 0.5f32.to_bits(),
                first: Box::new(tree(a)),
                second: Box::new(tree(b)),
            }
        }
    }
}

fn layout(name: &str, tabs: &[&[u64]]) -> LayoutDoc {
    LayoutDoc {
        rev: 0,
        daemon_now_ms: 0,
        session: wire::SessionId(0),
        name: name.into(),
        cols: 80,
        rows: 24,
        policy: SizePolicy::default(),
        tabs: tabs
            .iter()
            .zip(1u64..)
            .map(|(panes, n)| TabDoc {
                id: wire::TabId(n),
                name: None,
                root: tree(panes),
                focused: wire::PaneId(panes[0]),
                zoomed: None,
                history: Vec::new(),
                bell: false,
                activity: false,
                progress: Progress::None,
            })
            .collect(),
        active_tab: wire::TabId(1),
        tray: Vec::new(),
        panes: tabs
            .iter()
            .flat_map(|t| t.iter())
            .map(|p| PaneFacts {
                pane: wire::PaneId(*p),
                instance: wire::Instance(1),
                profile: None,
                program: String::new(),
                integrated: false,
                exited: None,
                command_since_ms: None,
                program_running: None,
                monitor_activity: false,
                monitor_silence_s: 0,
            })
            .collect(),
    }
}

/// A plain window of one tab per slice of panes.
pub(crate) fn plain(name: &str, tabs: &[&[u64]]) -> WindowRecord {
    let layout = layout(name, tabs);
    let panes = layout
        .panes
        .iter()
        .map(|f| PaneRecord {
            pane: f.pane.0,
            profile: None,
            folder: None,
            custom_program: false,
        })
        .collect();
    WindowRecord::new(
        WindowKind::Plain {
            name: name.into(),
            layout,
            panes,
        },
        80,
        24,
    )
}

fn session(name: &str) -> WindowRecord {
    WindowRecord::new(
        WindowKind::Session {
            name: name.into(),
            read_only: true,
            independent: false,
        },
        100,
        30,
    )
}

fn remote(host: &str) -> WindowRecord {
    WindowRecord::new(
        WindowKind::Remote {
            host: host.into(),
            name: "work".into(),
        },
        80,
        24,
    )
}

fn tmux() -> WindowRecord {
    WindowRecord::new(WindowKind::Tmux { name: "0".into() }, 80, 24)
}

/// A record with the windows in stacking order.
pub(crate) fn doc(n: u8, written_ms: u64, windows: Vec<WindowRecord>) -> Document {
    Document {
        instance: id(n),
        written_ms,
        adopted: Vec::new(),
        attempts: 0,
        windows: windows
            .into_iter()
            .zip(1u64..)
            .map(|(mut w, order)| {
                w.order = order;
                w
            })
            .collect(),
    }
}

fn names(p: &Plan) -> Vec<String> {
    p.windows
        .iter()
        .map(|w| match &w.kind {
            WindowKind::Plain { name, .. } | WindowKind::Session { name, .. } => name.clone(),
            _ => "?".into(),
        })
        .collect()
}

fn info(name: &str, dormant: bool) -> SessionInfo {
    SessionInfo {
        id: wire::SessionId(1),
        name: name.into(),
        tabs: 1,
        panes: 1,
        cols: 80,
        rows: 24,
        policy: SizePolicy::default(),
        clients: 0,
        created_ms: 0,
        last_attached_ms: None,
        dormant,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

// ------------------------------------------------------- the table of 3.2

const KEYS: [RestoreWindows; 3] = [
    RestoreWindows::Off,
    RestoreWindows::Ask,
    RestoreWindows::Always,
];

fn plain_start() -> LaunchOptions {
    LaunchOptions::default()
}

/// The starts that describe a window of their own.
fn described_starts() -> Vec<LaunchOptions> {
    vec![
        LaunchOptions {
            command: vec!["top".into()],
            ..LaunchOptions::default()
        },
        LaunchOptions {
            working_directory: Some("/tmp".into()),
            ..LaunchOptions::default()
        },
        LaunchOptions {
            profile: Some("work".into()),
            ..LaunchOptions::default()
        },
        LaunchOptions {
            tab: true,
            ..LaunchOptions::default()
        },
        LaunchOptions {
            session: Some(SessionWindow::default()),
            ..LaunchOptions::default()
        },
        // The windows of a layout file.
        LaunchOptions {
            layout: Some(Box::new(crate::launch::LayoutStart {
                path: "/w/dev.toml".into(),
                file_hash: [7; 32],
                user: false,
                json: false,
            })),
            ..LaunchOptions::default()
        },
    ]
}

/// The starts of a test or a one-off window.
fn one_off_starts() -> Vec<LaunchOptions> {
    vec![
        LaunchOptions {
            config: Some("/c.toml".into()),
            ..LaunchOptions::default()
        },
        LaunchOptions {
            overrides: vec!["font.size=12".into()],
            ..LaunchOptions::default()
        },
        LaunchOptions {
            startup_trace: Some(TraceSink::Stderr),
            ..LaunchOptions::default()
        },
        LaunchOptions {
            exit_after: Some(crate::ExitAfter::FirstFrame),
            ..LaunchOptions::default()
        },
    ]
}

#[test]
fn row_1_a_plain_start() {
    let l = plain_start();
    assert!(!describes_window(&l));
    assert_eq!(at_start(&l, RestoreWindows::Off), AtStart::Forget);
    assert_eq!(at_start(&l, RestoreWindows::Ask), AtStart::Offer);
    assert_eq!(
        at_start(&l, RestoreWindows::Always),
        AtStart::Restore {
            in_place: true,
            explicit: false
        }
    );
    // A second process on purpose is still a plain start.
    let l = LaunchOptions {
        new_instance: true,
        ..LaunchOptions::default()
    };
    assert_eq!(
        at_start(&l, RestoreWindows::Always),
        AtStart::Restore {
            in_place: true,
            explicit: false
        }
    );
}

#[test]
fn row_2_a_start_that_describes_a_window() {
    for l in described_starts() {
        assert!(describes_window(&l), "{l:?}");
        assert_eq!(at_start(&l, RestoreWindows::Off), AtStart::Forget, "{l:?}");
        assert_eq!(at_start(&l, RestoreWindows::Ask), AtStart::Offer, "{l:?}");
        // No automatic restore: the offer of `ask`.
        assert_eq!(
            at_start(&l, RestoreWindows::Always),
            AtStart::Offer,
            "{l:?}"
        );
    }
}

#[test]
fn row_3_a_test_or_one_off_start_does_nothing() {
    for l in one_off_starts() {
        for key in KEYS {
            assert_eq!(at_start(&l, key), AtStart::Nothing, "{l:?} {key:?}");
            assert!(!records(&l, key), "{l:?} {key:?}");
            // Neither flag changes that.
            for flag in [Some(true), Some(false)] {
                let l = LaunchOptions {
                    restore: flag,
                    ..l.clone()
                };
                assert_eq!(at_start(&l, key), AtStart::Nothing, "{l:?} {key:?}");
            }
        }
    }
}

#[test]
fn row_4_the_restore_flag_restores_whatever_the_key_says() {
    let l = LaunchOptions {
        restore: Some(true),
        ..LaunchOptions::default()
    };
    for key in KEYS {
        assert_eq!(
            at_start(&l, key),
            AtStart::Restore {
                in_place: true,
                explicit: true
            },
            "{key:?}"
        );
    }
    // With a window of its own, that window opens and stays.
    for d in described_starts() {
        let l = LaunchOptions {
            restore: Some(true),
            ..d
        };
        for key in KEYS {
            assert_eq!(
                at_start(&l, key),
                AtStart::Restore {
                    in_place: false,
                    explicit: true
                },
                "{l:?} {key:?}"
            );
        }
    }
}

#[test]
fn row_5_the_no_restore_flag_leaves_the_records_alone() {
    for d in std::iter::once(plain_start()).chain(described_starts()) {
        let l = LaunchOptions {
            restore: Some(false),
            ..d
        };
        for key in KEYS {
            // Not `Forget` under `off` either: the records stay.
            assert_eq!(at_start(&l, key), AtStart::Nothing, "{l:?} {key:?}");
        }
    }
}

#[test]
fn a_process_records_unless_the_key_is_off_or_the_start_is_a_one_off() {
    let l = plain_start();
    assert!(!records(&l, RestoreWindows::Off));
    assert!(records(&l, RestoreWindows::Ask));
    assert!(records(&l, RestoreWindows::Always));
    // The flags are about this start's restore, not about recording.
    let l = LaunchOptions {
        restore: Some(false),
        ..LaunchOptions::default()
    };
    assert!(records(&l, RestoreWindows::Ask));
}

// ---------------------------------------------------------------- the plan

#[test]
fn the_plan_opens_oldest_first_and_the_focused_window_last() {
    let mut d = doc(
        1,
        NOW,
        vec![
            plain("a", &[&[1]]),
            plain("b", &[&[1, 2]]),
            session("api"),
            plain("c", &[&[1]]),
        ],
    );
    d.windows[1].focused = true;
    let p = plan(&[&d], 16);
    assert_eq!(names(&p), ["a", "api", "c", "b"]);
    assert_eq!(p.found, 4);
    assert!(p.notes.is_empty());
    assert!(p.automatic());
}

#[test]
fn the_plan_follows_the_stacking_order_not_the_order_in_the_file() {
    let mut d = doc(
        1,
        NOW,
        vec![
            plain("a", &[&[1]]),
            plain("b", &[&[1]]),
            plain("c", &[&[1]]),
        ],
    );
    d.windows[0].order = 9;
    let p = plan(&[&d], 16);
    assert_eq!(names(&p), ["b", "c", "a"]);
}

#[test]
fn several_records_are_merged_oldest_record_first() {
    let mut old = doc(
        1,
        NOW - 5000,
        vec![plain("o1", &[&[1]]), plain("o2", &[&[1]])],
    );
    // The focus of an older record does not decide the last window.
    old.windows[0].focused = true;
    let mut new = doc(2, NOW, vec![plain("n1", &[&[1]]), plain("n2", &[&[1]])]);
    new.windows[0].focused = true;
    // Whatever order the scan hands them over in.
    for docs in [[&old, &new], [&new, &old]] {
        let p = plan(&docs, 16);
        assert_eq!(names(&p), ["o1", "o2", "n2", "n1"]);
        assert_eq!(p.found, 4);
    }
}

#[test]
fn windows_over_the_limit_are_dropped_oldest_first() {
    let old = doc(
        1,
        NOW - 5000,
        vec![plain("o1", &[&[1]]), plain("o2", &[&[1]])],
    );
    let new = doc(
        2,
        NOW,
        vec![plain("n1", &[&[1]]), plain("n2", &[&[1]]), session("api")],
    );
    let p = plan(&[&old, &new], 3);
    assert_eq!(names(&p), ["n1", "n2", "api"]);
    assert_eq!(p.found, 5);
    assert_eq!(p.notes, [Note::OverLimit, Note::OverLimit]);
    // The limit is bounded again: zero opens one window, a large number
    // never more than a record can hold.
    assert_eq!(names(&plan(&[&old, &new], 0)), ["api"]);
    assert_eq!(plan(&[&old, &new], u32::MAX).windows.len(), 5);
}

#[test]
fn panes_over_the_limit_drop_the_oldest_windows() {
    let hundred: Vec<u64> = (1..=100).collect();
    let d = doc(
        1,
        NOW,
        vec![
            plain("a", &[&hundred]),
            plain("b", &[&hundred]),
            session("api"),
            plain("c", &[&hundred]),
        ],
    );
    let p = plan(&[&d], 16);
    // 300 panes: the oldest window goes, 200 are left.
    assert_eq!(names(&p), ["b", "api", "c"]);
    assert_eq!(p.notes, [Note::OverLimit]);
    let total: usize = p.windows.iter().map(pane_count).sum();
    assert!(total <= MAX_PANES);
}

#[test]
fn windows_on_other_hosts_and_tmux_windows_are_never_opened() {
    let d = doc(
        1,
        NOW,
        vec![
            remote("build"),
            plain("a", &[&[1]]),
            tmux(),
            remote("build"),
        ],
    );
    let p = plan(&[&d], 16);
    assert_eq!(names(&p), ["a"]);
    assert_eq!(p.found, 4);
    assert_eq!(
        p.notes,
        [
            Note::Remote {
                host: "build".into()
            },
            Note::Tmux,
            Note::Remote {
                host: "build".into()
            },
        ]
    );
    // They do not take a place under the limit.
    assert_eq!(names(&plan(&[&d], 1)), ["a"]);
    // A record of such windows only has nothing to open.
    let d = doc(2, NOW, vec![remote("build"), tmux()]);
    let p = plan(&[&d], 16);
    assert!(p.windows.is_empty());
    assert!(!p.automatic());
}

#[test]
fn a_window_whose_names_fail_the_checks_is_not_opened() {
    let mut bad = plain("a", &[&[1]]);
    if let WindowKind::Plain { name, .. } = &mut bad.kind {
        *name = "a b; rm".into();
    }
    let mut odd = session("api");
    if let WindowKind::Session { name, .. } = &mut odd.kind {
        *name = "\u{202e}api".into();
    }
    let mut short = plain("s", &[&[1, 2]]);
    if let WindowKind::Plain { panes, .. } = &mut short.kind {
        panes.pop();
    }
    let d = doc(1, NOW, vec![bad, odd, short, plain("ok", &[&[1]])]);
    let p = plan(&[&d], 16);
    assert_eq!(names(&p), ["ok"]);
    assert_eq!(p.notes, [Note::NotOpened, Note::NotOpened, Note::NotOpened]);
}

#[test]
fn a_plain_window_whose_record_does_not_hold_together_is_not_opened() {
    let panes_of = |w: &mut WindowRecord, f: &dyn Fn(&mut LayoutDoc, &mut Vec<PaneRecord>)| {
        if let WindowKind::Plain { layout, panes, .. } = &mut w.kind {
            f(layout, panes);
        }
    };
    // Two records for one pane.
    let mut twice = plain("t", &[&[1, 2]]);
    panes_of(&mut twice, &|_, panes| panes[1].pane = 1);
    // A record for a pane no tab shows.
    let mut stranger = plain("s", &[&[1, 2]]);
    panes_of(&mut stranger, &|_, panes| panes[0].pane = 99);
    // No tab at all.
    let mut empty = plain("e", &[&[1]]);
    panes_of(&mut empty, &|layout, _| layout.tabs.clear());
    // A tab whose focused pane is not in it.
    let mut lost = plain("l", &[&[1]]);
    panes_of(&mut lost, &|layout, _| {
        layout.tabs[0].focused = wire::PaneId(7);
    });
    for w in [&twice, &stranger, &empty, &lost] {
        let WindowKind::Plain { layout, panes, .. } = &w.kind else {
            unreachable!()
        };
        assert!(!holds_together(layout, panes), "{w:?}");
    }
    let good = plain("ok", &[&[1], &[2, 3]]);
    let WindowKind::Plain { layout, panes, .. } = &good.kind else {
        unreachable!()
    };
    assert!(holds_together(layout, panes));

    let d = doc(1, NOW, vec![twice, stranger, empty, lost, good]);
    let p = plan(&[&d], 16);
    assert_eq!(names(&p), ["ok"]);
    assert_eq!(p.notes, vec![Note::NotOpened; 4]);
    assert_eq!(p.found, 5);
}

#[test]
fn a_record_that_failed_twice_is_not_restored_without_a_question() {
    let mut d = doc(1, NOW, vec![plain("a", &[&[1]])]);
    d.attempts = 1;
    assert!(plan(&[&d], 16).automatic());
    d.attempts = FAILED_ATTEMPTS;
    let p = plan(&[&d], 16);
    assert!(p.failed_before);
    assert!(!p.automatic());
    // The windows are still planned: the offer restores them.
    assert_eq!(names(&p), ["a"]);
    // One failed record holds back the others of the same start.
    let good = doc(2, NOW, vec![plain("b", &[&[1]])]);
    assert!(!plan(&[&good, &d], 16).automatic());
}

#[test]
fn the_first_plain_window_can_be_built_in_place() {
    let d = doc(
        1,
        NOW,
        vec![session("api"), plain("a", &[&[1]]), plain("b", &[&[1]])],
    );
    let mut p = plan(&[&d], 16);
    let first = p.take_first_plain().expect("a plain window");
    assert!(matches!(&first.kind, WindowKind::Plain { name, .. } if name == "a"));
    assert_eq!(names(&p), ["api", "b"]);
    let d = doc(2, NOW, vec![session("api")]);
    let mut p = plan(&[&d], 16);
    assert!(p.take_first_plain().is_none());
    assert_eq!(names(&p), ["api"]);
}

// ------------------------------------------------------------ shape, panes

#[test]
fn the_shape_follows_the_placement_setting() {
    let mut w = plain("a", &[&[1]]);
    w.cols = 120;
    w.rows = 40;
    w.state = WindowState::Maximized;
    let full = shape(&w, RestorePlacement::Full);
    assert_eq!(full.cells, Some((120, 40)));
    assert_eq!(full.state, WindowState::Maximized);
    // The size and the state are the same under `full` and `state`.
    assert_eq!(shape(&w, RestorePlacement::State), full);
    let off = shape(&w, RestorePlacement::Off);
    assert_eq!(off.cells, None);
    assert_eq!(off.state, WindowState::Normal);
}

/// A maximised or full screen window opens at the configured size under
/// its state: leaving the state then gives a window of a usual size, not
/// one as large as the screen.
#[test]
fn only_a_normal_window_gets_its_recorded_size() {
    let mut w = plain("a", &[&[1]]);
    w.cols = 120;
    w.rows = 40;
    assert_eq!(shape(&w, RestorePlacement::State).grid(), Some((120, 40)));
    for state in [WindowState::Maximized, WindowState::Fullscreen] {
        w.state = state;
        let s = shape(&w, RestorePlacement::State);
        assert_eq!(s.grid(), None, "{state:?}");
        assert_eq!(s.state, state);
    }
    w.state = WindowState::Normal;
    assert_eq!(shape(&w, RestorePlacement::Off).grid(), None);
}

#[test]
fn a_recorded_size_is_bounded_again() {
    let mut w = plain("a", &[&[1]]);
    w.cols = 4096;
    w.rows = 4096;
    assert_eq!(
        shape(&w, RestorePlacement::State).cells,
        Some((MAX_COLS, MAX_ROWS))
    );
    w.cols = 0;
    w.rows = 0;
    assert_eq!(shape(&w, RestorePlacement::State).cells, Some((1, 1)));
}

fn pane(profile: Option<&str>, folder: Option<&str>, custom: bool) -> PaneRecord {
    PaneRecord {
        pane: 1,
        profile: profile.map(str::to_owned),
        folder: folder.map(str::to_owned),
        custom_program: custom,
    }
}

#[test]
fn a_pane_starts_in_its_folder_with_its_profile() {
    let home = PathBuf::from("/home/u");
    let s = pane_start(
        &pane(Some("work"), Some("/srv/app"), false),
        &|p| p == "work",
        &|f| f == Path::new("/srv/app"),
        Some(&home),
    );
    assert_eq!(s.profile.as_deref(), Some("work"));
    assert_eq!(s.folder, Some(PathBuf::from("/srv/app")));
    assert!(s.notes.is_empty());
    // Nothing recorded: the default profile in its own folder.
    let s = pane_start(
        &pane(None, None, false),
        &|_| false,
        &|_| false,
        Some(&home),
    );
    assert_eq!(s, PaneStart::default());
}

#[test]
fn a_missing_folder_gives_the_home_folder_and_one_line() {
    let home = PathBuf::from("/home/u");
    let s = pane_start(
        &pane(None, Some("/gone/dir"), false),
        &|_| true,
        &|_| false,
        Some(&home),
    );
    assert_eq!(s.folder, Some(home.clone()));
    assert_eq!(
        s.notes,
        [
            "The folder \"/gone/dir\" no longer exists or cannot be reached. This pane started in your home folder."
        ]
    );
    // A folder that is not absolute is never asked about.
    let s = pane_start(
        &pane(None, Some("relative/dir"), false),
        &|_| true,
        &|_| panic!("asked about a folder that is not absolute"),
        Some(&home),
    );
    assert_eq!(s.folder, Some(home));
    assert_eq!(s.notes.len(), 1);
}

#[test]
fn a_missing_profile_gives_the_default_one_and_one_line() {
    let s = pane_start(
        &pane(Some("old"), Some("/srv"), false),
        &|_| false,
        &|_| true,
        None,
    );
    assert_eq!(s.profile, None);
    assert_eq!(s.folder, Some(PathBuf::from("/srv")));
    assert_eq!(
        s.notes,
        ["The profile \"old\" no longer exists. This pane uses the default profile."]
    );
}

#[test]
fn a_pane_that_ran_a_command_says_so_first() {
    let s = pane_start(
        &pane(Some("old"), Some("/gone"), true),
        &|_| false,
        &|_| false,
        None,
    );
    assert_eq!(s.notes.len(), 3);
    assert_eq!(s.notes[0], NOTE_COMMAND);
    assert_eq!(s.folder, None);
}

#[test]
fn names_in_a_pane_line_are_escaped_and_clipped() {
    let s = pane_start(
        &pane(Some("a\x1b[31m\"b"), None, false),
        &|_| false,
        &|_| true,
        None,
    );
    assert!(!s.notes[0].contains('\x1b'), "{:?}", s.notes[0]);
    assert!(s.notes[0].contains("\\\""), "{:?}", s.notes[0]);
    let long = format!("/{}", "x".repeat(3000));
    let s = pane_start(&pane(None, Some(&long), false), &|_| true, &|_| false, None);
    assert!(s.notes[0].chars().count() < 300, "{}", s.notes[0].len());
    assert!(s.notes[0].contains('…'));
}

#[test]
fn the_prelude_is_one_dim_line_per_note_without_controls() {
    assert!(notes_prelude(&[]).is_empty());
    let bytes = notes_prelude(&["one".into(), "t\x1b]0;x\x07wo\r\n".into(), String::new()]);
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "\x1b[2mone\x1b[0m\r\n\x1b[2mt]0;xwo\x1b[0m\r\n"
    );
}

// ---------------------------------------------------------------- sessions

#[test]
fn a_session_window_follows_the_daemons_list() {
    let list = [info("api", false), info("old", true), {
        let mut t = info("tm", false);
        t.tmux = true;
        t
    }];
    let shells = Resurrect::Shells;
    assert_eq!(session_fate("api", &list, shells), SessionFate::Attach);
    assert_eq!(session_fate("gone", &list, shells), SessionFate::Gone);
    // Never by a prefix, and never a tmux session of the same name.
    assert_eq!(session_fate("ap", &list, shells), SessionFate::Gone);
    assert_eq!(session_fate("tm", &list, shells), SessionFate::Gone);
    // A saved session comes back on an attach only under `shells`.
    assert_eq!(session_fate("old", &list, shells), SessionFate::Attach);
    assert_eq!(
        session_fate("old", &list, Resurrect::Ask),
        SessionFate::Dormant
    );
    assert_eq!(
        session_fate("old", &list, Resurrect::Never),
        SessionFate::Dormant
    );
    assert_eq!(
        session_fate("api", &list, Resurrect::Never),
        SessionFate::Attach
    );
}

// ------------------------------------------------------------------- place

fn monitors(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

/// A floating window as Hyprland's adapter records it.
fn floating_on_three() -> WindowRecord {
    let mut w = plain("a", &[&[1]]);
    w.monitor = Some(MonitorRecord {
        connector: "DP-1".into(),
        description: "A monitor".into(),
    });
    w.workspace = Some(WorkspaceRecord {
        name: "3".into(),
        number: Some(3),
    });
    w.floating = Some(true);
    w.position = Some((40, -20));
    w.pixel_size = Some((800, 600));
    w.desktop = Some(Desktop::Hyprland);
    w
}

#[test]
fn only_the_full_setting_asks_for_a_place() {
    let w = floating_on_three();
    let there = monitors(&["DP-1"]);
    let here = Here {
        desktop: Some(Desktop::Hyprland),
        monitors: &there,
    };
    let (shape_full, place) = placed(&w, RestorePlacement::Full, here);
    assert_eq!(shape_full, shape(&w, RestorePlacement::Full));
    assert_eq!(
        place,
        Place {
            monitor: Some("DP-1".into()),
            workspace: w.workspace.clone(),
            floating: true,
            position: Some((40, -20)),
            pixel_size: Some((800, 600)),
        }
    );
    assert!(place.asks());
    for setting in [RestorePlacement::State, RestorePlacement::Off] {
        let (s, place) = placed(&w, setting, here);
        assert_eq!(s, shape(&w, setting));
        assert_eq!(place, Place::default());
        assert!(!place.asks());
    }
}

#[test]
fn a_record_of_another_desktop_keeps_its_monitor_only() {
    let w = floating_on_three();
    let there = monitors(&["HDMI-A-1", "DP-1"]);
    for desktop in [None, Some(Desktop::Sway), Some(Desktop::Gnome)] {
        let here = Here {
            desktop,
            monitors: &there,
        };
        let (_, place) = placed(&w, RestorePlacement::Full, here);
        assert_eq!(
            place,
            Place {
                monitor: Some("DP-1".into()),
                ..Place::default()
            },
            "{desktop:?}"
        );
        assert!(!place.asks());
    }
    // A record that names no desktop has nothing a desktop is asked for.
    let mut unnamed = floating_on_three();
    unnamed.desktop = None;
    let here = Here {
        desktop: None,
        monitors: &there,
    };
    assert!(!placed(&unnamed, RestorePlacement::Full, here).1.asks());
}

#[test]
fn a_monitor_that_is_gone_takes_the_position_and_full_screen_with_it() {
    let mut w = floating_on_three();
    let there = monitors(&["eDP-1"]);
    let here = Here {
        desktop: Some(Desktop::Hyprland),
        monitors: &there,
    };
    let (s, place) = placed(&w, RestorePlacement::Full, here);
    assert_eq!(s.state, WindowState::Normal);
    assert_eq!(place.monitor, None);
    assert_eq!(place.position, None);
    // The workspace and the size do not depend on the monitor.
    assert_eq!(place.workspace, w.workspace);
    assert!(place.floating);
    assert_eq!(place.pixel_size, Some((800, 600)));

    w.state = WindowState::Fullscreen;
    assert_eq!(
        placed(&w, RestorePlacement::Full, here).0.state,
        WindowState::Maximized
    );
    w.state = WindowState::Maximized;
    assert_eq!(
        placed(&w, RestorePlacement::Full, here).0.state,
        WindowState::Maximized
    );
    // With the monitor there, full screen stays full screen; so it does
    // for a record that names no monitor, and under `state`, which does
    // not look at monitors.
    w.state = WindowState::Fullscreen;
    let both = monitors(&["eDP-1", "DP-1"]);
    let with = Here {
        desktop: Some(Desktop::Hyprland),
        monitors: &both,
    };
    assert_eq!(
        placed(&w, RestorePlacement::Full, with).0.state,
        WindowState::Fullscreen
    );
    assert_eq!(
        placed(&w, RestorePlacement::State, here).0.state,
        WindowState::Fullscreen
    );
    w.monitor = None;
    assert_eq!(
        placed(&w, RestorePlacement::Full, here).0.state,
        WindowState::Fullscreen
    );
}

#[test]
fn only_a_normal_floating_window_gets_its_position_and_size() {
    let there = monitors(&["DP-1"]);
    let here = Here {
        desktop: Some(Desktop::Hyprland),
        monitors: &there,
    };
    let mut tiled = floating_on_three();
    tiled.floating = Some(false);
    let (_, place) = placed(&tiled, RestorePlacement::Full, here);
    assert!(!place.floating);
    assert_eq!((place.position, place.pixel_size), (None, None));
    assert_eq!(place.workspace, tiled.workspace);
    assert!(place.asks());

    for state in [WindowState::Maximized, WindowState::Fullscreen] {
        let mut w = floating_on_three();
        w.state = state;
        let (s, place) = placed(&w, RestorePlacement::Full, here);
        assert_eq!(s.state, state);
        assert!(!place.floating, "{state:?}");
        assert_eq!((place.position, place.pixel_size), (None, None));
        assert_eq!(place.workspace, w.workspace);
    }
}

#[test]
fn a_place_is_checked_again_before_it_is_asked_for() {
    let there = monitors(&["DP-1", "bad name"]);
    let here = Here {
        desktop: Some(Desktop::Hyprland),
        monitors: &there,
    };
    for name in ["", "two words", "a\"b", "x\ny", &"n".repeat(129)] {
        let mut w = floating_on_three();
        w.workspace = Some(WorkspaceRecord {
            name: name.to_owned(),
            number: None,
        });
        w.floating = Some(false);
        let (_, place) = placed(&w, RestorePlacement::Full, here);
        assert_eq!(place.workspace, None, "{name:?}");
    }
    let mut w = floating_on_three();
    w.workspace = Some(WorkspaceRecord {
        name: "3".into(),
        number: Some(0),
    });
    assert_eq!(placed(&w, RestorePlacement::Full, here).1.workspace, None);

    let mut w = floating_on_three();
    w.monitor = Some(MonitorRecord {
        connector: "bad name".into(),
        description: String::new(),
    });
    w.pixel_size = Some((0, 70_000));
    let (_, place) = placed(&w, RestorePlacement::Full, here);
    assert_eq!(place.monitor, None);
    assert_eq!(place.position, None);
    assert_eq!(place.pixel_size, None);
}

// ----------------------------------------------------------------- summary

#[test]
fn windows_that_were_not_put_back_are_counted_in_one_sentence() {
    let one = Summary {
        found: 3,
        restored: 3,
        unplaced: 1,
        ..Summary::default()
    };
    assert_eq!(
        one.text("term").as_deref(),
        Some("One window could not be put back where it was.")
    );
    let more = Summary {
        found: 5,
        restored: 4,
        notes: vec![Note::Tmux],
        unplaced: 3,
    };
    assert_eq!(
        more.text("term").as_deref(),
        Some(
            "Restored 4 of 5 windows. One window showed a tmux session and was not restored. \
             3 windows could not be put back where they were."
        )
    );
}

#[test]
fn a_run_counts_the_windows_that_were_not_put_back() {
    let d = doc(1, NOW, vec![plain("a", &[&[1]]), plain("b", &[&[2]])]);
    let mut run = Run::new(plan(&[&d], 16), Resurrect::Shells);
    assert_eq!(run.summary().unplaced, 0);
    let _ = run.step();
    run.opened();
    run.unplaced();
    let _ = run.step();
    run.opened();
    run.unplaced();
    assert_eq!(run.summary().unplaced, 2);
    assert_eq!(
        run.summary().text("term").as_deref(),
        Some("2 windows could not be put back where they were.")
    );
}

#[test]
fn no_message_when_every_window_came_back() {
    let s = Summary {
        found: 3,
        restored: 3,
        notes: Vec::new(),
        ..Summary::default()
    };
    assert_eq!(s.text("term"), None);
    assert_eq!(Summary::default().text("term"), None);
}

#[test]
fn the_message_of_the_specification() {
    let s = Summary {
        found: 5,
        restored: 3,
        notes: vec![
            Note::SessionGone("api".into()),
            Note::Remote {
                host: "build".into(),
            },
        ],
        ..Summary::default()
    };
    assert_eq!(
        s.text("term").as_deref(),
        Some(
            "Restored 3 of 5 windows. Session \"api\" no longer exists. One window was \
             attached to host \"build\" and was not restored."
        )
    );
}

#[test]
fn every_kind_of_note_has_its_sentence() {
    let s = Summary {
        found: 12,
        restored: 1,
        notes: vec![
            Note::SessionDormant("old".into()),
            Note::SessionRefused {
                name: "busy".into(),
                reason: "too many clients.\n".into(),
            },
            Note::SessionRefused {
                name: "mute".into(),
                reason: String::new(),
            },
            Note::Remote {
                host: "build".into(),
            },
            Note::Remote {
                host: "build".into(),
            },
            Note::Tmux,
            Note::Tmux,
            Note::OverLimit,
            Note::OverLimit,
            Note::OverLimit,
            Note::NotOpened,
        ],
        ..Summary::default()
    };
    assert_eq!(
        s.text("term").as_deref(),
        Some(
            "Restored 1 of 12 windows. \
             Session \"old\" is not running. To start it again, run \"term resurrect -t old\". \
             Session \"busy\" could not be attached: too many clients. \
             Session \"mute\" could not be attached. \
             2 windows were attached to host \"build\" and were not restored. \
             2 windows showed tmux sessions and were not restored. \
             3 windows were beyond the number set in restore.max_windows and were not restored. \
             One window could not be opened."
        )
    );
    let s = Summary {
        found: 3,
        restored: 0,
        notes: vec![Note::Tmux, Note::OverLimit, Note::NotOpened],
        ..Summary::default()
    };
    assert_eq!(
        s.text("term").as_deref(),
        Some(
            "No window was restored. One window showed a tmux session and was not restored. \
             One window was beyond the number set in restore.max_windows and was not restored. \
             One window could not be opened."
        )
    );
}

#[test]
fn names_in_the_message_are_escaped() {
    let s = Summary {
        found: 3,
        restored: 0,
        notes: vec![
            Note::SessionGone("a\"b\x1b[2J\u{202e}c".into()),
            Note::Remote {
                host: "{n}\n".into(),
            },
            Note::Remote {
                host: "{n}\n".into(),
            },
            // A name that could not be typed is not put into a command.
            Note::SessionDormant("x; reboot".into()),
            Note::SessionRefused {
                name: "s".into(),
                reason: "no\x1b[31m\u{202e}way".into(),
            },
        ],
        ..Summary::default()
    };
    let text = s.text("term").unwrap();
    assert!(!text.chars().any(char::is_control), "{text:?}");
    assert!(!text.contains('\u{202e}'), "{text:?}");
    assert!(text.contains("Session \"a\\\"b"), "{text:?}");
    // The count is not written into a host's name.
    assert!(
        text.contains("2 windows were attached to host \"{n}"),
        "{text:?}"
    );
    assert!(text.contains("Session \"x; reboot\" is not running."));
    assert!(!text.contains("resurrect"), "{text:?}");
}

#[test]
fn a_long_list_of_names_ends_in_a_count() {
    let s = Summary {
        found: 20,
        restored: 2,
        notes: (0..9)
            .map(|i| Note::SessionGone(format!("s{i}")))
            .chain((0..3).map(|i| Note::Remote {
                host: format!("h{i}"),
            }))
            .chain([Note::Remote { host: "h0".into() }])
            .collect(),
        ..Summary::default()
    };
    let text = s.text("term").unwrap();
    assert_eq!(text.matches("no longer exists").count(), 6);
    assert!(!text.contains("host"), "{text}");
    // Three sessions and four windows on hosts are counted.
    assert!(
        text.ends_with("7 more windows were not restored."),
        "{text}"
    );
}

#[test]
fn the_offer_counts_its_windows() {
    assert_eq!(offer_title(1), "Restore one window from last time?");
    assert_eq!(offer_title(3), "Restore 3 windows from last time?");
}

// ----------------------------------------------------------------- the run

fn step_name(s: &Step) -> String {
    match s {
        Step::Plain(w) => match &w.kind {
            WindowKind::Plain { name, .. } => format!("plain {name}"),
            _ => "plain ?".into(),
        },
        Step::Session {
            name,
            read_only,
            independent,
            ..
        } => format!("session {name} {read_only} {independent}"),
        Step::ListSessions => "list".into(),
        Step::Done => "done".into(),
    }
}

#[test]
fn a_run_hands_out_one_window_at_a_time() {
    let d = doc(
        1,
        NOW,
        vec![
            plain("a", &[&[1]]),
            session("api"),
            session("gone"),
            session("old"),
            plain("b", &[&[1]]),
            remote("build"),
        ],
    );
    let mut run = Run::new(plan(&[&d], 16), Resurrect::Ask);
    assert_eq!(run.left(), 5);
    assert_eq!(step_name(&run.step()), "plain a");
    run.opened();
    // The list is asked for once, when the first session window is due.
    assert_eq!(step_name(&run.step()), "list");
    assert_eq!(step_name(&run.step()), "list");
    run.sessions_listed(Ok(vec![info("api", false), info("old", true)]));
    assert_eq!(step_name(&run.step()), "session api true false");
    run.opened();
    // The session that is gone and the dormant one are passed over.
    assert_eq!(step_name(&run.step()), "plain b");
    run.failed(Note::NotOpened);
    assert_eq!(step_name(&run.step()), "done");
    assert_eq!(step_name(&run.step()), "done");
    let s = run.summary();
    assert_eq!((s.found, s.restored), (6, 2));
    assert_eq!(
        s.notes,
        [
            Note::Remote {
                host: "build".into()
            },
            Note::SessionGone("gone".into()),
            Note::SessionDormant("old".into()),
            Note::NotOpened,
        ]
    );
}

#[test]
fn a_run_without_a_daemon_skips_its_session_windows_with_the_reason() {
    let d = doc(1, NOW, vec![session("api"), plain("a", &[&[1]])]);
    let mut run = Run::new(plan(&[&d], 16), Resurrect::Shells);
    assert_eq!(step_name(&run.step()), "list");
    run.sessions_listed(Err("the daemon did not start".into()));
    assert_eq!(step_name(&run.step()), "plain a");
    run.opened();
    assert_eq!(step_name(&run.step()), "done");
    assert_eq!(
        run.summary().notes,
        [Note::SessionRefused {
            name: "api".into(),
            reason: "the daemon did not start".into()
        }]
    );
    assert_eq!(
        run.summary().text("term").as_deref(),
        Some(
            "Restored 1 of 2 windows. Session \"api\" could not be attached: the daemon did \
             not start."
        )
    );
}

#[test]
fn a_report_counts_once_and_only_for_a_step() {
    let d = doc(1, NOW, vec![plain("a", &[&[1]])]);
    let mut run = Run::new(plan(&[&d], 16), Resurrect::Shells);
    // Nothing was handed out yet.
    run.opened();
    run.failed(Note::NotOpened);
    assert_eq!(run.summary().restored, 0);
    assert!(run.summary().notes.is_empty());
    assert_eq!(step_name(&run.step()), "plain a");
    run.opened();
    run.opened();
    run.failed(Note::NotOpened);
    assert_eq!(run.summary().restored, 1);
    assert!(run.summary().notes.is_empty());
    assert_eq!(run.summary().text("term"), None);
    // The window built in place of the start's own is counted apart.
    let mut p = plan(&[&d], 16);
    let _first = p.take_first_plain();
    let mut run = Run::new(p, Resurrect::Shells);
    run.opened_in_place();
    assert_eq!(step_name(&run.step()), "done");
    assert_eq!(run.summary().text("term"), None);
}

// ------------------------------------------------------------------- files

#[cfg(target_os = "linux")]
mod files {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::window_registry::store::{FOLDER, Store};
    use crate::window_registry::{InstanceId, Recorder, encode, now_ms};

    /// A state folder of this test's own.
    struct State(PathBuf);

    impl State {
        fn new(tag: &str) -> Self {
            let mut r = [0u8; 8];
            getrandom::getrandom(&mut r).unwrap();
            let dir = std::env::temp_dir().join(format!(
                "restore-{tag}-{}-{:016x}",
                std::process::id(),
                u64::from_le_bytes(r)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn dir(&self) -> &Path {
            &self.0
        }

        /// Writes the record of a process that is gone.
        fn orphan(&self, d: &Document) {
            let store = Store::open(&self.0).unwrap();
            let claim = store.claim(d.instance).unwrap();
            claim.write(&encode(d).unwrap()).unwrap();
        }

        fn records(&self) -> usize {
            std::fs::read_dir(self.0.join(FOLDER)).map_or(0, |d| {
                d.filter_map(Result::ok)
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".reg"))
                    .count()
            })
        }
    }

    impl Drop for State {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Looks until the records can be taken. A lock can look held for a
    /// moment: other tests of this binary start programs, and a child
    /// holds a copy of every open lock file from its start until it runs
    /// its program.
    fn look_settled(state: &State, want: usize) -> Found {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let found = look(state.dir(), 16).unwrap().expect("the folder exists");
            if found.plan.windows.len() >= want || Instant::now() > end {
                return found;
            }
            drop(found);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn settled(mut done: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if done() {
                return true;
            }
            if Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn looking_creates_nothing() {
        let state = State::new("nothing");
        assert!(look(state.dir(), 16).unwrap().is_none());
        assert_eq!(forget(state.dir()).unwrap(), 0);
        assert!(!state.dir().join(FOLDER).exists());
    }

    #[test]
    fn the_record_of_a_process_that_is_gone_is_found_and_planned() {
        let state = State::new("found");
        let now = now_ms();
        state.orphan(&doc(
            1,
            now - 1000,
            vec![plain("a", &[&[1, 2]]), session("api")],
        ));
        state.orphan(&doc(2, now, vec![plain("b", &[&[1]])]));
        let found = look_settled(&state, 3);
        assert!(found.any());
        assert!(found.automatic());
        assert!(found.complete);
        assert_eq!(names(&found.plan), ["a", "api", "b"]);
        // While the records are held no second look can take them.
        let again = look(state.dir(), 16).unwrap().unwrap();
        assert!(!again.any());
        assert_eq!(again.running, 2);
        drop(again);
        drop(found);
        // Not restored: the records stay for the next start.
        assert_eq!(state.records(), 2);
        assert_eq!(look_settled(&state, 3).plan.windows.len(), 3);
    }

    #[test]
    fn a_record_with_nothing_to_open_is_deleted_by_the_look() {
        let state = State::new("empty");
        state.orphan(&doc(1, now_ms(), vec![remote("build"), tmux()]));
        assert!(settled(|| {
            let found = look(state.dir(), 16).unwrap().unwrap();
            assert!(!found.any());
            drop(found);
            state.records() == 0
        }));
    }

    #[test]
    fn beginning_counts_the_attempt_in_the_file() {
        let state = State::new("attempts");
        state.orphan(&doc(1, now_ms(), vec![plain("a", &[&[1]])]));
        for round in 1..=FAILED_ATTEMPTS {
            let mut found = look_settled(&state, 1);
            // The restore starts and the process ends before it is done.
            assert!(found.automatic(), "round {round}");
            found.begin().unwrap();
            drop(found);
        }
        // Two starts that did not finish: only offered from now on.
        let found = look_settled(&state, 1);
        assert!(found.any());
        assert!(found.plan.failed_before);
        assert!(!found.automatic());
    }

    #[test]
    fn finishing_without_recording_deletes_the_records() {
        let state = State::new("finish-off");
        state.orphan(&doc(1, now_ms(), vec![plain("a", &[&[1]])]));
        let mut found = look_settled(&state, 1);
        found.begin().unwrap();
        let recorder = Recorder::manual();
        assert!(!recorder.is_on());
        finish(found.into_orphans(), &recorder);
        assert_eq!(state.records(), 0);
    }

    #[test]
    fn finishing_with_recording_names_the_old_record_before_it_goes() {
        let state = State::new("finish-on");
        let old = InstanceId([7; 16]);
        let mut d = doc(7, now_ms(), vec![plain("a", &[&[1]])]);
        d.instance = old;
        state.orphan(&d);
        let mut found = look_settled(&state, 1);
        found.begin().unwrap();
        let recorder = Recorder::manual();
        recorder.enable(state.dir()).unwrap();
        finish(found.into_orphans(), &recorder);
        // The old record is gone; this process's own record was written.
        let stem = old.to_hex();
        let left: Vec<String> = std::fs::read_dir(state.dir().join(FOLDER))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(left.iter().all(|n| !n.starts_with(&stem)), "{left:?}");
        assert!(left.iter().any(|n| n.ends_with(".reg")), "{left:?}");
        // A later look sees a running process and nothing to bring back.
        let found = look(state.dir(), 16).unwrap().unwrap();
        assert!(!found.any());
        assert_eq!(found.running, 1);
        recorder.disable().unwrap();
    }

    #[test]
    fn forgetting_deletes_what_no_process_holds() {
        let state = State::new("forget");
        let now = now_ms();
        state.orphan(&doc(1, now, vec![plain("a", &[&[1]])]));
        state.orphan(&doc(2, now, vec![session("api")]));
        // A running process's record stays.
        let recorder = Recorder::manual();
        recorder.enable(state.dir()).unwrap();
        // A process has a record once it has something to write.
        recorder.adopt(InstanceId([9; 16])).unwrap();
        let own = recorder.instance_id().unwrap().to_hex();
        assert!(settled(|| {
            let left = forget(state.dir()).unwrap();
            // What is left belongs to a process: at least this one.
            left >= 1 && state.records() <= 1
        }));
        let names: Vec<String> = std::fs::read_dir(state.dir().join(FOLDER))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with(&own))
            .collect();
        assert!(names.is_empty(), "{names:?}");
        recorder.disable().unwrap();
        assert!(settled(|| forget(state.dir()).unwrap() == 0));
    }
}
