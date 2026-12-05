//! Tests of the window registry. Every file they touch is in a folder of
//! their own under the system's temporary folder, handed to the store as
//! its state folder: nothing here reads the user's folders.

use std::path::PathBuf;

use crabitty_session_proto::ids as wire;
use crabitty_session_proto::intent::{Axis, SizePolicy};
use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};

use super::*;

/// A wall-clock time for the records of these tests.
const NOW: u64 = 1_800_000_000_000;

fn id(n: u8) -> InstanceId {
    InstanceId([n; 16])
}

/// A balanced tree of the given panes.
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

/// A tree as deep as it has panes.
fn chain(panes: &[u64]) -> Node {
    match panes {
        [p] => Node::Leaf(wire::PaneId(*p)),
        [p, rest @ ..] => Node::Split {
            axis: Axis::Vertical,
            ratio_bits: 0.25f32.to_bits(),
            first: Box::new(Node::Leaf(wire::PaneId(*p))),
            second: Box::new(chain(rest)),
        },
        [] => unreachable!("a tree has a pane"),
    }
}

fn facts(pane: u64) -> PaneFacts {
    PaneFacts {
        pane: wire::PaneId(pane),
        instance: wire::Instance(1),
        profile: None,
        program: String::new(),
        integrated: false,
        exited: None,
        command_since_ms: None,
        program_running: None,
        monitor_activity: false,
        monitor_silence_s: 0,
    }
}

fn tab(id: u64, root: Node, focused: u64) -> TabDoc {
    TabDoc {
        id: wire::TabId(id),
        name: None,
        root,
        focused: wire::PaneId(focused),
        zoomed: None,
        history: Vec::new(),
        bell: false,
        activity: false,
        progress: Progress::None,
    }
}

/// A layout of one tab per slice of panes.
fn layout(name: &str, cols: u16, rows: u16, tabs: &[&[u64]]) -> LayoutDoc {
    LayoutDoc {
        rev: 0,
        daemon_now_ms: 0,
        session: wire::SessionId(0),
        name: name.into(),
        cols,
        rows,
        policy: SizePolicy::default(),
        tabs: tabs
            .iter()
            .zip(1u64..)
            .map(|(panes, n)| tab(n, tree(panes), panes[0]))
            .collect(),
        active_tab: wire::TabId(1),
        tray: Vec::new(),
        panes: tabs
            .iter()
            .flat_map(|t| t.iter())
            .map(|p| facts(*p))
            .collect(),
    }
}

fn plain_of(layout: LayoutDoc) -> WindowRecord {
    let panes = layout
        .panes
        .iter()
        .map(|f| PaneRecord {
            pane: f.pane.0,
            profile: f.profile.clone(),
            folder: None,
            custom_program: false,
        })
        .collect();
    let (cols, rows) = (layout.cols, layout.rows);
    WindowRecord::new(
        WindowKind::Plain {
            name: layout.name.clone(),
            layout,
            panes,
        },
        cols,
        rows,
    )
}

fn plain(name: &str, tabs: &[&[u64]]) -> WindowRecord {
    plain_of(layout(name, 80, 24, tabs))
}

fn session(name: &str) -> WindowRecord {
    WindowRecord::new(
        WindowKind::Session {
            name: name.into(),
            read_only: false,
            independent: false,
        },
        80,
        24,
    )
}

fn document(instance: InstanceId, windows: Vec<WindowRecord>) -> Document {
    Document {
        instance,
        written_ms: NOW,
        adopted: Vec::new(),
        attempts: 0,
        windows,
        quit: false,
    }
}

/// The parts of a plain window a test changes.
fn plain_parts(w: &mut WindowRecord) -> (&mut String, &mut LayoutDoc, &mut Vec<PaneRecord>) {
    match &mut w.kind {
        WindowKind::Plain {
            name,
            layout,
            panes,
        } => (name, layout, panes),
        _ => panic!("a plain window"),
    }
}

fn refused(doc: &Document) -> &'static str {
    match encode(doc) {
        Err(Refusal::Malformed(why)) => why,
        other => panic!("not refused: {other:?}"),
    }
}

/// The bytes a build without the checks of [`encode`] would write.
fn unchecked(doc: &Document) -> Vec<u8> {
    frame(&postcard::to_allocvec(doc).unwrap()).unwrap()
}

// ------------------------------------------------------------------- codec

#[test]
fn every_field_survives_a_round_trip() {
    let mut first = plain_of(layout("work", 132, 43, &[&[1, 2, 3], &[4]]));
    {
        let (_, layout, panes) = plain_parts(&mut first);
        layout.tabs[0].name = Some("logs".into());
        layout.tabs[0].focused = wire::PaneId(2);
        layout.tabs[0].zoomed = Some(wire::PaneId(3));
        layout.active_tab = wire::TabId(2);
        layout.panes[1].profile = Some("dev".into());
        layout.panes[2].instance = wire::Instance(7);
        panes[0].folder = Some("/home/someone/src".into());
        panes[1].profile = Some("dev".into());
        panes[1].folder = Some("/".into());
        panes[2].custom_program = true;
    }
    first.order = 9;
    first.focused = true;
    first.state = WindowState::Maximized;
    first.monitor = Some(MonitorRecord {
        connector: "DP-1".into(),
        description: "A 27 inch monitor".into(),
    });
    first.workspace = Some(WorkspaceRecord {
        name: "3:web".into(),
        number: Some(3),
    });
    first.floating = Some(true);
    first.position = Some((-1920, 40));
    first.pixel_size = Some((1280, 720));
    first.desktop = Some(Desktop::Sway);

    let mut second = WindowRecord::new(
        WindowKind::Session {
            name: "api".into(),
            read_only: true,
            independent: true,
        },
        1,
        4096,
    );
    second.order = 3;
    second.state = WindowState::Fullscreen;
    second.workspace = Some(WorkspaceRecord {
        name: "main".into(),
        number: None,
    });
    second.desktop = Some(Desktop::Hyprland);
    let third = WindowRecord::new(
        WindowKind::Remote {
            host: "build".into(),
            name: "ci".into(),
        },
        4096,
        1,
    );
    let fourth = WindowRecord::new(
        WindowKind::Tmux {
            name: "main".into(),
        },
        80,
        24,
    );

    let doc = Document {
        instance: InstanceId([0xa5; 16]),
        written_ms: NOW,
        adopted: vec![id(1), id(2)],
        attempts: 2,
        windows: vec![first, second, third, fourth],
        quit: true,
    };
    let bytes = encode(&doc).unwrap();
    assert_eq!(&bytes[..8], b"WINDOWRG");
    assert_eq!(bytes[8..12], 3u32.to_le_bytes());
    let back = decode(&bytes).unwrap();
    assert_eq!(back, doc);
    assert_eq!(encode(&back).unwrap(), bytes);

    for desktop in [
        Desktop::Hyprland,
        Desktop::Sway,
        Desktop::I3,
        Desktop::X11,
        Desktop::Kde,
        Desktop::Gnome,
    ] {
        let mut w = session("s");
        w.floating = Some(false);
        w.desktop = Some(desktop);
        let doc = document(id(4), vec![w]);
        assert_eq!(decode(&encode(&doc).unwrap()).unwrap(), doc);
    }
}

#[test]
fn an_instance_id_is_its_file_name() {
    let a = InstanceId::random().unwrap();
    let b = InstanceId::random().unwrap();
    assert_ne!(a, b);
    let hex = a.to_hex();
    assert_eq!(hex.len(), 32);
    assert_eq!(InstanceId::from_hex(&hex), Some(a));
    assert_eq!(
        InstanceId::from_hex("ABCDEF0123456789ABCDEF0123456789"),
        None
    );
    assert_eq!(InstanceId::from_hex(&hex[1..]), None);
    assert_eq!(InstanceId::from_hex(&format!("{hex}0")), None);
    assert_eq!(
        InstanceId::from_hex("../../../../../../../../../../zz"),
        None
    );
}

/// 64 windows holding 1024 panes between them.
fn full_house() -> Document {
    let windows = (0..64u64)
        .map(|w| {
            let panes: Vec<u64> = (0..16).map(|p| w * 16 + p + 1).collect();
            let mut win = plain(&format!("w{w}"), &[&panes]);
            win.order = w;
            win
        })
        .collect();
    document(id(1), windows)
}

#[test]
fn a_document_at_each_bound_is_accepted() {
    let doc = full_house();
    assert_eq!(decode(&encode(&doc).unwrap()).unwrap(), doc);

    let mut w = plain(&"n".repeat(64), &[&[1]]);
    {
        let (_, _, panes) = plain_parts(&mut w);
        panes[0].folder = Some(format!("/{}", "d".repeat(4095)));
    }
    w.cols = 4096;
    w.rows = 4096;
    {
        let (_, layout, _) = plain_parts(&mut w);
        layout.cols = 4096;
        layout.rows = 4096;
    }
    w.monitor = Some(MonitorRecord {
        connector: "c".repeat(128),
        description: "d".repeat(128),
    });
    w.workspace = Some(WorkspaceRecord {
        name: "w".repeat(128),
        number: Some(1),
    });
    w.pixel_size = Some((65_535, 65_535));
    w.desktop = Some(Desktop::I3);
    let mut doc = document(id(1), vec![w, session(&"s".repeat(64))]);
    doc.adopted = (2..66).map(id).collect();
    assert_eq!(doc.adopted.len(), 64);
    assert_eq!(decode(&encode(&doc).unwrap()).unwrap(), doc);

    // A tree as deep as the layout rules allow.
    let deep: Vec<u64> = (1..=64).collect();
    let mut l = layout("deep", 80, 24, &[&deep]);
    l.tabs[0].root = chain(&deep);
    let doc = document(id(1), vec![plain_of(l)]);
    assert_eq!(decode(&encode(&doc).unwrap()).unwrap(), doc);
}

#[test]
fn one_past_each_bound_is_refused() {
    // Each case is refused by the writer, and by the reader when a build
    // without the writer's checks wrote it.
    let both = |doc: &Document, why: &'static str| {
        assert_eq!(refused(doc), why);
        assert_eq!(decode(&unchecked(doc)), Err(Refusal::Malformed(why)));
    };

    let mut doc = full_house();
    doc.windows.push(session("extra"));
    assert_eq!(refused(&doc), "too many windows");
    assert_eq!(
        decode(&unchecked(&doc)),
        Err(Refusal::Malformed("the body"))
    );

    let mut doc = full_house();
    doc.windows.pop();
    let panes: Vec<u64> = (2000..2017).collect();
    doc.windows.push(plain("last", &[&panes]));
    both(&doc, "too many panes");

    let mut doc = document(id(1), vec![session("s")]);
    doc.adopted = (2..67).map(id).collect();
    assert_eq!(refused(&doc), "too many restored records");
    assert_eq!(
        decode(&unchecked(&doc)),
        Err(Refusal::Malformed("the body"))
    );

    let mut w = plain("w", &[&[1]]);
    plain_parts(&mut w).2[0].folder = Some(format!("/{}", "d".repeat(4096)));
    both(&document(id(1), vec![w]), "a folder");

    let long = "n".repeat(65);
    both(
        &document(id(1), vec![plain(&long, &[&[1]])]),
        "a window name",
    );
    both(&document(id(1), vec![session(&long)]), "a session name");
    let remote = |host: &str, name: &str| {
        WindowRecord::new(
            WindowKind::Remote {
                host: host.into(),
                name: name.into(),
            },
            80,
            24,
        )
    };
    both(&document(id(1), vec![remote(&long, "s")]), "a session name");
    both(&document(id(1), vec![remote("h", &long)]), "a session name");
    let tmux = WindowRecord::new(WindowKind::Tmux { name: long }, 80, 24);
    both(&document(id(1), vec![tmux]), "a session name");

    for (cols, rows) in [(0, 24), (80, 0), (4097, 24), (80, 4097)] {
        let mut w = session("s");
        w.cols = cols;
        w.rows = rows;
        both(&document(id(1), vec![w]), "a window size");
    }

    let mut w = session("s");
    w.monitor = Some(MonitorRecord {
        connector: "c".repeat(129),
        description: String::new(),
    });
    both(&document(id(1), vec![w]), "a monitor name");
    let mut w = session("s");
    w.monitor = Some(MonitorRecord {
        connector: "DP-1".into(),
        description: "d".repeat(129),
    });
    both(&document(id(1), vec![w]), "a monitor name");
    let mut w = session("s");
    w.workspace = Some(WorkspaceRecord {
        name: "w".repeat(129),
        number: None,
    });
    w.desktop = Some(Desktop::Sway);
    both(&document(id(1), vec![w]), "a workspace name");
    let mut w = session("s");
    w.pixel_size = Some((65_536, 10));
    w.desktop = Some(Desktop::Sway);
    both(&document(id(1), vec![w]), "a pixel size");

    // One level deeper than the layout rules allow.
    let deep: Vec<u64> = (1..=65).collect();
    let mut l = layout("deep", 80, 24, &[&deep]);
    l.tabs[0].root = chain(&deep);
    assert_eq!(refused(&document(id(1), vec![plain_of(l)])), "a layout");
}

#[test]
fn names_follow_their_rules() {
    for ok in ["a", "A-b_c.9", &"x".repeat(64)] {
        assert!(name_ok(ok), "{ok}");
    }
    for bad in ["", "a b", "a/b", "tmux:a", "é", "a\n", &"x".repeat(65)] {
        assert!(!name_ok(bad), "{bad:?}");
    }
    for ok in ["DP-1", "3:web", "HDMI-A-1", "a+b_c.d", &"x".repeat(128)] {
        assert!(place_name_ok(ok), "{ok}");
    }
    for bad in [
        "",
        "a b",
        "a;b",
        "a,b",
        "a\"b",
        "$(x)",
        "a/b",
        &"x".repeat(129),
    ] {
        assert!(!place_name_ok(bad), "{bad:?}");
    }
    assert!(folder_ok("/"));
    assert!(folder_ok("/home/someone/My Files/é"));
    for bad in [
        "",
        "relative",
        "~/x",
        "/a\nb",
        "/a\u{1b}[31m",
        "/a\u{202e}b",
    ] {
        assert!(!folder_ok(bad), "{bad:?}");
    }
}

#[test]
fn nothing_about_a_program_can_be_in_a_document() {
    let base = || plain("w", &[&[1, 2]]);
    let check = |why: &str, change: &dyn Fn(&mut WindowRecord)| {
        let mut w = base();
        change(&mut w);
        let doc = document(id(1), vec![w]);
        assert_eq!(refused(&doc), why);
        assert!(decode(&unchecked(&doc)).is_err(), "{why}");
    };
    check("a pane's program facts", &|w| {
        plain_parts(w).1.panes[0].program = "vim secret.txt".into();
    });
    check("a pane's program facts", &|w| {
        plain_parts(w).1.panes[0].integrated = true;
    });
    check("a pane's program facts", &|w| {
        plain_parts(w).1.panes[1].command_since_ms = Some(5);
    });
    check("a pane's program facts", &|w| {
        plain_parts(w).1.panes[1].program_running = Some(true);
    });
    check("a pane's program facts", &|w| {
        plain_parts(w).1.panes[1].monitor_silence_s = 30;
    });
    check("a tab's passing state", &|w| {
        plain_parts(w).1.tabs[0].history = vec![wire::PaneId(1)];
    });
    check("a tab's passing state", &|w| {
        plain_parts(w).1.tabs[0].bell = true;
    });
    check("a tab's passing state", &|w| {
        plain_parts(w).1.tabs[0].progress = Progress::Normal(40);
    });
    check("a layout header", &|w| plain_parts(w).1.rev = 3);
    check("a layout header", &|w| plain_parts(w).1.daemon_now_ms = 3);
    check("a layout header", &|w| {
        plain_parts(w).1.name = "other".into()
    });
    check("a layout header", &|w| plain_parts(w).1.cols = 81);
    check("the pane records", &|w| {
        plain_parts(w).2.pop();
    });
    check("the pane records", &|w| plain_parts(w).2[0].pane = 9);
    check("the pane records", &|w| {
        plain_parts(w).2[0].profile = Some("p".into());
    });
    check("a profile name", &|w| {
        let (_, layout, panes) = plain_parts(w);
        layout.panes[0].profile = Some(String::new());
        panes[0].profile = Some(String::new());
    });
    check("a folder", &|w| {
        plain_parts(w).2[0].folder = Some("relative/path".into());
    });
    check("a placement without its desktop", &|w| {
        w.floating = Some(true)
    });
    check("a workspace name", &|w| {
        w.workspace = Some(WorkspaceRecord {
            name: "1; exec something".into(),
            number: None,
        });
        w.desktop = Some(Desktop::Sway);
    });
    check("a workspace name", &|w| {
        w.workspace = Some(WorkspaceRecord {
            name: "one".into(),
            number: Some(0),
        });
        w.desktop = Some(Desktop::Sway);
    });

    let mut doc = document(id(1), vec![session("a"), session("b")]);
    doc.windows[0].focused = true;
    doc.windows[1].focused = true;
    assert_eq!(refused(&doc), "two focused windows");
    let mut doc = document(id(1), vec![session("a")]);
    doc.adopted = vec![id(1)];
    assert_eq!(refused(&doc), "the restored records");
    doc.adopted = vec![id(2), id(2)];
    assert_eq!(refused(&doc), "the restored records");
}

#[test]
fn the_reader_refuses_what_is_not_a_record() {
    let doc = document(id(1), vec![plain("w", &[&[1, 2]]), session("s")]);
    let good = encode(&doc).unwrap();
    assert_eq!(decode(&good).unwrap(), doc);
    let malformed = |bytes: &[u8]| match decode(bytes) {
        Err(Refusal::Malformed(why)) => why,
        other => panic!("not refused: {other:?}"),
    };

    assert_eq!(malformed(&[]), "too short");
    assert_eq!(malformed(&good[..HEADER_LEN - 1]), "too short");

    let mut b = good.clone();
    b[0] ^= 1;
    assert_eq!(malformed(&b), "the magic");

    let mut b = good.clone();
    b[8..12].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(malformed(&b), "the version");

    let mut b = good.clone();
    b[8..12].copy_from_slice(&4u32.to_le_bytes());
    assert_eq!(decode(&b), Err(Refusal::Newer(4)));

    // The mark is one byte, 0 or 1; another value is not a record.
    let mut body = good[HEADER_LEN..].to_vec();
    *body.last_mut().unwrap() = 2;
    assert_eq!(malformed(&frame(&body).unwrap()), "the body");

    // A wrong check sum: a byte of the body, then a byte of the sum.
    let mut b = good.clone();
    let last = b.len() - 1;
    b[last] ^= 0x40;
    assert_eq!(malformed(&b), "the check sum");
    let mut b = good.clone();
    b[20] ^= 1;
    assert_eq!(malformed(&b), "the check sum");

    // Bytes left over after the body the header announces.
    let mut b = good.clone();
    b.push(0);
    assert_eq!(malformed(&b), "bytes left over");
    // The same inside a body whose length and sum are right.
    let mut body = good[HEADER_LEN..].to_vec();
    body.push(0);
    assert_eq!(malformed(&frame(&body).unwrap()), "bytes left over");

    let b = &good[..good.len() - 1];
    assert_eq!(malformed(b), "cut short");
    let body = &good[HEADER_LEN..good.len() - 1];
    assert_eq!(malformed(&frame(body).unwrap()), "the body");

    let big = vec![0u8; MAX_FILE_BYTES + 1];
    assert_eq!(malformed(&big), "too large");

    // The same number written the long way is not what this build
    // writes: `attempts` (zero) as two bytes.
    let attempts_at = HEADER_LEN + 16 + postcard::to_allocvec(&NOW).unwrap().len() + 1;
    assert_eq!(good[attempts_at], 0);
    let mut body = good[HEADER_LEN..].to_vec();
    body.splice(
        attempts_at - HEADER_LEN..=attempts_at - HEADER_LEN,
        [0x80, 0x00],
    );
    assert!(decode(&frame(&body).unwrap()).is_err());
}

#[test]
fn a_record_of_the_first_version_reads_as_one_whose_process_did_not_quit() {
    let mut doc = document(id(1), vec![plain("w", &[&[1, 2]]), session("s")]);
    doc.attempts = 1;
    doc.adopted = vec![id(2)];
    let now = encode(&doc).unwrap();
    // The first version's body is this one without the mark, the last
    // byte; its header says version 1.
    let body = &now[HEADER_LEN..now.len() - 1];
    let old = frame_as(VERSION_NO_MARK, body).unwrap();
    let read = decode(&old).unwrap();
    assert_eq!(read, doc);
    assert!(!read.quit);
    // Written again it is a record of this version.
    assert_eq!(encode(&read).unwrap(), now);
    // A first-version body that carries the mark has a byte left over.
    let marked = encode(&Document {
        quit: true,
        ..doc.clone()
    })
    .unwrap();
    let wrong = frame_as(VERSION_NO_MARK, &marked[HEADER_LEN..]).unwrap();
    assert_eq!(decode(&wrong), Err(Refusal::Malformed("bytes left over")));
    // A body of this version under the first version's header: the same.
    let wrong = frame_as(VERSION_NO_MARK, &now[HEADER_LEN..]).unwrap();
    assert_eq!(decode(&wrong), Err(Refusal::Malformed("bytes left over")));
    // And the first version's body under this version's header is cut
    // short.
    assert_eq!(
        decode(&frame(body).unwrap()),
        Err(Refusal::Malformed("the body"))
    );
}

#[test]
fn a_hyprland_window_of_an_older_version_is_not_maximised_by_its_record() {
    let mut hypr = plain("h", &[&[1]]);
    hypr.desktop = Some(Desktop::Hyprland);
    hypr.state = WindowState::Maximized;
    let mut full = plain("f", &[&[2]]);
    full.desktop = Some(Desktop::Hyprland);
    full.state = WindowState::Fullscreen;
    let mut sway = plain("s", &[&[3]]);
    sway.desktop = Some(Desktop::Sway);
    sway.state = WindowState::Maximized;
    let mut none = plain("n", &[&[4]]);
    none.state = WindowState::Maximized;
    let doc = document(id(1), vec![hypr, full, sway, none]);
    let now = encode(&doc).unwrap();
    // This version keeps every state: on Hyprland it is the desktop's.
    assert_eq!(decode(&now).unwrap(), doc);
    // The version before it had the toolkit's word, which on Hyprland is
    // maximised for every window: read as normal there, and only there.
    let older = frame_as(VERSION_TOOLKIT_STATE, &now[HEADER_LEN..]).unwrap();
    let read = decode(&older).unwrap();
    let states: Vec<WindowState> = read.windows.iter().map(|w| w.state).collect();
    assert_eq!(
        states,
        [
            WindowState::Normal,
            WindowState::Fullscreen,
            WindowState::Maximized,
            WindowState::Maximized
        ]
    );
    // The first version too.
    let first = frame_as(VERSION_NO_MARK, &now[HEADER_LEN..now.len() - 1]).unwrap();
    assert_eq!(
        decode(&first).unwrap().windows[0].state,
        WindowState::Normal
    );
    assert_eq!(VERSION, 3);
}

#[test]
fn the_mark_of_a_quit_survives_a_round_trip() {
    for quit in [false, true] {
        let doc = Document {
            quit,
            ..document(id(1), vec![plain("w", &[&[1]])])
        };
        let bytes = encode(&doc).unwrap();
        assert_eq!(bytes.last(), Some(&u8::from(quit)));
        assert_eq!(decode(&bytes).unwrap(), doc);
    }
}

// ------------------------------------------------------------------- files

#[cfg(target_os = "linux")]
fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "window-registry-test-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(target_os = "linux")]
mod files {
    use std::fs;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use super::super::store::{Store, TMP_MAX_AGE, write_tmp};
    use super::*;

    fn reg(store: &Store, id: InstanceId) -> PathBuf {
        store.dir().join(format!("{}.reg", id.to_hex()))
    }

    fn lock(store: &Store, id: InstanceId) -> PathBuf {
        store.dir().join(format!("{}.lock", id.to_hex()))
    }

    fn put(path: &Path, bytes: &[u8], mode: u32) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn age(path: &Path, by: Duration) {
        let f = fs::File::options().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - by).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    fn good(id: InstanceId) -> Vec<u8> {
        encode(&document(id, vec![plain("w", &[&[1]])])).unwrap()
    }

    #[test]
    fn the_folder_and_the_files_are_private() {
        let dir = scratch("private");
        let store = Store::open(&dir).unwrap();
        assert_eq!(mode(store.dir()), 0o700);
        let claim = store.claim(id(1)).unwrap();
        assert_eq!(claim.id(), id(1));
        assert_eq!(mode(&lock(&store, id(1))), 0o600);
        assert!(!reg(&store, id(1)).exists(), "nothing is written yet");
        claim.write(&good(id(1))).unwrap();
        assert_eq!(mode(&reg(&store, id(1))), 0o600);
        // Nothing but the two files is left behind by a write.
        assert_eq!(fs::read_dir(store.dir()).unwrap().count(), 2);
        // The same id cannot be taken twice.
        assert!(store.claim(id(1)).is_err());
        claim.remove().unwrap();
        assert_eq!(fs::read_dir(store.dir()).unwrap().count(), 0);

        // A folder open to others, or one that is a link, is not used.
        let open = scratch("private-open");
        fs::create_dir(open.join("windows")).unwrap();
        fs::set_permissions(open.join("windows"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Store::open(&open).is_err());
        let linked = scratch("private-link");
        std::os::unix::fs::symlink(store.dir(), linked.join("windows")).unwrap();
        assert!(Store::open(&linked).is_err());
    }

    /// Puts something in the place of a record whose process is gone,
    /// scans, and returns why it was refused. It must be gone afterwards.
    fn refused_and_deleted(tag: &str, make: impl FnOnce(&Path, &Path)) -> Refusal {
        let dir = scratch(tag);
        let store = Store::open(&dir).unwrap();
        make(&dir, &reg(&store, id(7)));
        let scan = store.scan(NOW).unwrap();
        assert!(scan.orphans.is_empty(), "{tag}");
        assert_eq!(scan.refused.len(), 1, "{tag}");
        assert!(fs::symlink_metadata(reg(&store, id(7))).is_err(), "{tag}");
        assert!(!lock(&store, id(7)).exists(), "{tag}");
        // Once: the next scan has nothing to say.
        let again = store.scan(NOW).unwrap();
        assert!(again.refused.is_empty(), "{tag}");
        scan.refused[0]
    }

    #[test]
    fn a_file_that_fails_a_check_is_refused_and_deleted() {
        let bad = Refusal::Malformed;
        assert_eq!(
            refused_and_deleted("magic", |_, reg| {
                let mut b = good(id(7));
                b[3] ^= 0x20;
                put(reg, &b, 0o600);
            }),
            bad("the magic")
        );
        assert_eq!(
            refused_and_deleted("sum", |_, reg| {
                let mut b = good(id(7));
                let last = b.len() - 1;
                b[last] ^= 1;
                put(reg, &b, 0o600);
            }),
            bad("the check sum")
        );
        assert_eq!(
            refused_and_deleted("left-over", |_, reg| {
                let mut b = good(id(7));
                b.extend_from_slice(b"more");
                put(reg, &b, 0o600);
            }),
            bad("bytes left over")
        );
        assert_eq!(
            refused_and_deleted("mode", |_, reg| put(reg, &good(id(7)), 0o644)),
            bad("open to other users")
        );
        assert_eq!(
            refused_and_deleted("group", |_, reg| put(reg, &good(id(7)), 0o620)),
            bad("open to other users")
        );
        assert_eq!(
            refused_and_deleted("link", |dir, reg| {
                let target = dir.join("elsewhere");
                put(&target, &good(id(7)), 0o600);
                std::os::unix::fs::symlink(&target, reg).unwrap();
            }),
            bad("a link")
        );
        assert_eq!(
            refused_and_deleted("fifo", |_, reg| {
                rustix::fs::mkfifoat(
                    rustix::fs::CWD,
                    reg,
                    rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
                )
                .unwrap();
            }),
            bad("not a regular file")
        );
        assert_eq!(
            refused_and_deleted("large", |_, reg| {
                put(reg, &vec![0u8; MAX_FILE_BYTES + 1], 0o600);
            }),
            bad("too large")
        );
        assert_eq!(
            refused_and_deleted("name", |_, reg| put(reg, &good(id(8)), 0o600)),
            bad("its name")
        );
        assert_eq!(
            refused_and_deleted("empty", |_, reg| put(reg, b"", 0o600)),
            bad("too short")
        );
    }

    #[test]
    fn the_target_of_a_link_is_not_touched() {
        let dir = scratch("link-target");
        let store = Store::open(&dir).unwrap();
        let target = dir.join("elsewhere");
        put(&target, &good(id(7)), 0o600);
        std::os::unix::fs::symlink(&target, reg(&store, id(7))).unwrap();
        let scan = store.scan(NOW).unwrap();
        assert_eq!(scan.refused, [Refusal::Malformed("a link")]);
        assert_eq!(fs::read(&target).unwrap(), good(id(7)));
    }

    #[test]
    fn a_file_of_another_user_is_refused_and_deleted() {
        // Another user cannot be had in a test: the store is told that
        // records must belong to a user this process is not.
        let dir = scratch("owner");
        let me = fs::symlink_metadata(&dir).unwrap().uid();
        let store = Store::open(&dir).unwrap().with_record_uid(me + 1);
        put(&reg(&store, id(7)), &good(id(7)), 0o600);
        let scan = store.scan(NOW).unwrap();
        assert!(scan.orphans.is_empty());
        assert_eq!(scan.refused, [Refusal::Malformed("another user's file")]);
        assert!(!reg(&store, id(7)).exists());
        assert!(!lock(&store, id(7)).exists());
    }

    #[test]
    fn a_newer_version_is_refused_and_kept_for_thirty_days() {
        let dir = scratch("newer");
        let store = Store::open(&dir).unwrap();
        let mut b = good(id(7));
        b[8..12].copy_from_slice(&4u32.to_le_bytes());
        put(&reg(&store, id(7)), &b, 0o600);
        for _ in 0..2 {
            let scan = store.scan(NOW).unwrap();
            assert!(scan.orphans.is_empty());
            assert_eq!(scan.refused, [Refusal::Newer(4)]);
            assert_eq!(fs::read(reg(&store, id(7))).unwrap(), b, "left alone");
        }
        age(&reg(&store, id(7)), Duration::from_secs(31 * 24 * 60 * 60));
        let scan = store.scan(NOW).unwrap();
        assert_eq!(scan.refused, [Refusal::Newer(4)]);
        assert!(!reg(&store, id(7)).exists());
        assert!(!lock(&store, id(7)).exists());
    }

    #[test]
    fn a_record_older_than_thirty_days_is_deleted_unrestored() {
        let dir = scratch("old");
        let store = Store::open(&dir).unwrap();
        put(&reg(&store, id(7)), &good(id(7)), 0o600);
        put(&reg(&store, id(8)), &good(id(8)), 0o600);
        // One millisecond short of the limit, then one past it.
        let scan = store.scan(NOW + MAX_AGE_MS).unwrap();
        assert_eq!(scan.orphans.len(), 2);
        assert_eq!(scan.expired, 0);
        drop(scan);
        let scan = store.scan(NOW + MAX_AGE_MS + 1).unwrap();
        assert!(scan.orphans.is_empty());
        assert!(scan.refused.is_empty());
        assert_eq!(scan.expired, 2);
        assert_eq!(fs::read_dir(store.dir()).unwrap().count(), 0);
        // A record from the future (a clock set back) is not old.
        put(&reg(&store, id(7)), &good(id(7)), 0o600);
        assert_eq!(store.scan(NOW - 5000).unwrap().orphans.len(), 1);
    }

    #[test]
    fn a_write_killed_before_its_rename_leaves_the_old_record() {
        let dir = scratch("killed");
        let store = Store::open(&dir).unwrap();
        let claim = store.claim(id(1)).unwrap();
        let old = good(id(1));
        claim.write(&old).unwrap();
        // The next write gets as far as its temporary file and dies.
        let new = encode(&document(id(1), vec![session("later")])).unwrap();
        let name = format!("{}.reg", id(1).to_hex());
        let tmp = write_tmp(store.dir(), &name, &new).unwrap();
        let tmp_name = tmp.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(tmp_name.starts_with(&format!(".{name}.")) && tmp_name.ends_with(".tmp"));
        assert_eq!(mode(&tmp), 0o600);
        drop(claim);

        assert_eq!(fs::read(reg(&store, id(1))).unwrap(), old);
        let scan = store.scan(NOW).unwrap();
        assert_eq!(scan.orphans.len(), 1);
        assert_eq!(scan.orphans[0].document(), &decode(&old).unwrap());
        assert!(
            tmp.exists(),
            "a young temporary file may be a write in flight"
        );
        drop(scan);

        age(&tmp, TMP_MAX_AGE + Duration::from_secs(60));
        let scan = store.scan(NOW).unwrap();
        assert_eq!(scan.orphans.len(), 1);
        assert!(!tmp.exists());
    }

    #[test]
    fn two_processes_keep_to_their_own_files() {
        let dir = scratch("two");
        // Each process has its own view of the folder.
        let (first, second, third) = (
            Store::open(&dir).unwrap(),
            Store::open(&dir).unwrap(),
            Store::open(&dir).unwrap(),
        );
        let a = first.claim(id(1)).unwrap();
        let b = second.claim(id(2)).unwrap();
        let a_bytes = encode(&document(id(1), vec![session("a")])).unwrap();
        a.write(&a_bytes).unwrap();
        b.write(&encode(&document(id(2), vec![session("b")])).unwrap())
            .unwrap();
        b.write(&encode(&document(id(2), vec![session("b"), session("c")])).unwrap())
            .unwrap();
        assert_eq!(fs::read(reg(&first, id(1))).unwrap(), a_bytes);

        // Both run: no orphan, and a scan changes nothing.
        let scan = third.scan(NOW).unwrap();
        assert!(scan.orphans.is_empty());
        assert_eq!(scan.running, 2);
        assert!(scan.complete);
        assert_eq!(fs::read_dir(dir.join("windows")).unwrap().count(), 4);
        assert_eq!(fs::read(reg(&first, id(1))).unwrap(), a_bytes);

        // The second process dies: its record alone is an orphan.
        drop(b);
        let scan = third.scan(NOW).unwrap();
        assert_eq!(scan.running, 1);
        assert_eq!(scan.orphans.len(), 1);
        assert_eq!(scan.orphans[0].id(), id(2));
        assert_eq!(scan.orphans[0].document().windows.len(), 2);

        // While one process holds the orphan no other is offered it.
        let other = first.scan(NOW).unwrap();
        assert!(other.orphans.is_empty());
        assert_eq!(other.running, 2);
        drop(other);
        drop(scan);

        // The first process restores it: its own record names the orphan
        // first. It dies before it deletes the orphan's files.
        let mut doc = document(id(1), vec![session("a"), session("b"), session("c")]);
        doc.adopted = vec![id(2)];
        a.write(&encode(&doc).unwrap()).unwrap();
        assert!(reg(&second, id(2)).exists());
        drop(a);

        // The next start is offered the first record only; the record it
        // names is dropped, so no window comes back twice.
        let scan = third.scan(NOW).unwrap();
        assert_eq!(scan.dropped, 1);
        assert_eq!(scan.orphans.len(), 1);
        assert_eq!(scan.orphans[0].id(), id(1));
        assert!(!reg(&second, id(2)).exists());
        assert!(!lock(&second, id(2)).exists());
    }

    #[test]
    fn a_running_process_that_restored_a_record_hides_it() {
        let dir = scratch("adopted-running");
        let store = Store::open(&dir).unwrap();
        put(&reg(&store, id(2)), &good(id(2)), 0o600);
        let a = store.claim(id(1)).unwrap();
        let mut doc = document(id(1), vec![]);
        doc.adopted = vec![id(2)];
        a.write(&encode(&doc).unwrap()).unwrap();
        let scan = Store::open(&dir).unwrap().scan(NOW).unwrap();
        assert!(scan.orphans.is_empty());
        assert_eq!((scan.running, scan.dropped), (1, 1));
        assert!(!reg(&store, id(2)).exists());
        // The running process's record is as it was.
        assert_eq!(fs::read(reg(&store, id(1))).unwrap(), encode(&doc).unwrap());
    }

    #[test]
    fn a_record_of_a_running_process_is_never_deleted() {
        let dir = scratch("running-bad");
        let store = Store::open(&dir).unwrap();
        let a = store.claim(id(1)).unwrap();
        put(&reg(&store, id(1)), b"not a record", 0o600);
        let scan = Store::open(&dir)
            .unwrap()
            .scan(NOW + 2 * MAX_AGE_MS)
            .unwrap();
        assert!(scan.orphans.is_empty());
        assert!(scan.refused.is_empty());
        assert_eq!(scan.running, 1);
        assert_eq!(fs::read(reg(&store, id(1))).unwrap(), b"not a record");
        drop(a);
    }

    #[test]
    fn a_started_restore_is_counted_in_the_record() {
        let dir = scratch("attempts");
        let store = Store::open(&dir).unwrap();
        put(&reg(&store, id(3)), &good(id(3)), 0o600);
        // A lock can look held for a moment while another test's child
        // starts (the child has a copy of the descriptor until it runs its
        // program): look again until the record is free.
        let free = || {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let scan = store.scan(NOW).unwrap();
                if !scan.orphans.is_empty() || std::time::Instant::now() > end {
                    return scan;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        for expect in 1..=3 {
            let mut scan = free();
            let orphan = &mut scan.orphans[0];
            assert_eq!(orphan.document().attempts, expect - 1);
            assert_eq!(orphan.bump_attempts().unwrap(), expect);
            assert_eq!(orphan.document().attempts, expect);
        }
        let mut scan = free();
        let orphan = scan.orphans.remove(0);
        // Nothing else of the record changed.
        let mut doc = decode(&good(id(3))).unwrap();
        doc.attempts = 3;
        assert_eq!(orphan.document(), &doc);
        orphan.delete().unwrap();
        assert_eq!(fs::read_dir(store.dir()).unwrap().count(), 0);
    }

    #[test]
    fn the_scan_tidies_and_stops_at_its_limit() {
        let dir = scratch("tidy");
        let store = Store::open(&dir).unwrap();
        // A lock file with no record: left while young, removed when old.
        put(&lock(&store, id(1)), b"", 0o600);
        put(&lock(&store, id(2)), b"", 0o600);
        age(&lock(&store, id(2)), TMP_MAX_AGE * 2);
        // Files that are not the registry's are left alone.
        put(&store.dir().join("notes.txt"), b"x", 0o600);
        put(&store.dir().join(".other.tmp"), b"x", 0o600);
        // A record with no window and nothing it guards is removed.
        put(
            &reg(&store, id(3)),
            &encode(&document(id(3), vec![])).unwrap(),
            0o600,
        );
        let scan = store.scan(NOW).unwrap();
        assert!(scan.orphans.is_empty() && scan.refused.is_empty() && scan.complete);
        assert!(lock(&store, id(1)).exists());
        assert!(!lock(&store, id(2)).exists());
        assert!(store.dir().join("notes.txt").exists());
        assert!(store.dir().join(".other.tmp").exists());
        assert!(!reg(&store, id(3)).exists());

        // More entries than one scan reads.
        let dir = scratch("many");
        let store = Store::open(&dir).unwrap();
        for n in 0..70 {
            put(&reg(&store, id(n)), &good(id(n)), 0o600);
        }
        let scan = store.scan(NOW).unwrap();
        assert!(!scan.complete);
        assert_eq!(scan.orphans.len(), 64);
        drop(scan);
        // Every round deletes what it can lock. A lock can look held for a
        // moment: a child another test starts carries a copy of the open
        // lock files from its fork until it runs its program. So the
        // rounds are bounded by time, not by a count.
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while fs::read_dir(store.dir()).unwrap().count() > 0 {
            store.delete_orphans().unwrap();
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn turning_the_setting_off_deletes_the_records_of_dead_processes_only() {
        let dir = scratch("delete");
        let store = Store::open(&dir).unwrap();
        let a = store.claim(id(1)).unwrap();
        a.write(&good(id(1))).unwrap();
        put(&reg(&store, id(2)), &good(id(2)), 0o600);
        put(&reg(&store, id(3)), b"unreadable", 0o644);
        assert_eq!(store.delete_orphans().unwrap(), 2);
        assert!(reg(&store, id(1)).exists() && lock(&store, id(1)).exists());
        assert!(!reg(&store, id(2)).exists() && !reg(&store, id(3)).exists());
        assert_eq!(fs::read_dir(store.dir()).unwrap().count(), 2);
    }
}

// ------------------------------------------------------------------- seeds

/// The inputs the fuzz target starts from: records this version writes,
/// and the same bytes damaged in the ways a reader meets.
fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    let empty = document(id(1), Vec::new());

    let mut window = plain("work", &[&[1, 2], &[3]]);
    {
        let (_, _, panes) = plain_parts(&mut window);
        panes[0].folder = Some("/home/user/src".into());
        panes[1].folder = Some("/srv/www".into());
        panes[2].custom_program = true;
    }
    let one = document(id(2), vec![window.clone()]);

    let mut on_session = WindowRecord::new(
        WindowKind::Session {
            name: "logs".into(),
            read_only: true,
            independent: true,
        },
        132,
        43,
    );
    on_session.order = 3;
    on_session.focused = true;
    on_session.state = WindowState::Maximized;
    on_session.monitor = Some(MonitorRecord {
        connector: "DP-1".into(),
        description: "Example 27 inch".into(),
    });
    on_session.workspace = Some(WorkspaceRecord {
        name: "2".into(),
        number: Some(2),
    });
    on_session.floating = Some(true);
    on_session.position = Some((10, -20));
    on_session.pixel_size = Some((1280, 720));
    on_session.desktop = Some(Desktop::Sway);
    let mut remote = WindowRecord::new(
        WindowKind::Remote {
            host: "box".into(),
            name: "main".into(),
        },
        80,
        24,
    );
    remote.order = 1;
    remote.state = WindowState::Fullscreen;
    let mut tmux = WindowRecord::new(
        WindowKind::Tmux {
            name: "main".into(),
        },
        200,
        50,
    );
    tmux.order = 2;
    let mut kinds = document(id(3), vec![window, on_session, remote, tmux]);
    kinds.adopted = vec![id(4), id(5)];
    kinds.attempts = 2;

    let good = encode(&one).unwrap();
    let quit = Document {
        quit: true,
        ..one.clone()
    };
    // The same record as the first version wrote it: no mark.
    let old = frame_as(VERSION_NO_MARK, &good[HEADER_LEN..good.len() - 1]).unwrap();
    let mut newer = good.clone();
    newer[8] = 4;
    let mut damaged = good.clone();
    *damaged.last_mut().unwrap() ^= 0x40;
    vec![
        ("empty", encode(&empty).unwrap()),
        ("plain", good.clone()),
        ("kinds", encode(&kinds).unwrap()),
        ("quit", encode(&quit).unwrap()),
        ("old", old),
        ("newer", newer),
        ("damaged", damaged),
        ("cut", good[..good.len() / 2].to_vec()),
        ("header", good[..HEADER_LEN].to_vec()),
    ]
}

/// The committed seeds are these bytes. A change of the written form
/// shows here first: it needs a new format version, and then new seeds.
#[test]
fn the_seeds_of_the_fuzz_target_are_what_this_version_writes() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/registry_decode");
    for (name, bytes) in seeds() {
        let committed = std::fs::read(dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(committed, bytes, "{name}");
        let read = decode(&bytes);
        match name {
            "empty" | "plain" | "kinds" | "quit" | "old" => {
                assert!(read.is_ok(), "{name}: {read:?}");
            }
            "newer" => assert_eq!(read, Err(Refusal::Newer(4))),
            _ => assert!(matches!(read, Err(Refusal::Malformed(_))), "{name}"),
        }
    }
}

// ---------------------------------------------------------------- recorder

#[cfg(target_os = "linux")]
mod recording {
    use std::fs;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crabitty_session_proto::layout::{TaskStateDoc, TrayDoc};

    use super::super::recorder::{DEBOUNCE, INPUT_TIMER};
    use super::*;
    use crate::launch::LaunchOptions;
    use crate::layout::WindowId;

    /// A folder a test changes behind the recorder's back, as a `cd` does.
    #[derive(Clone)]
    struct Folder(Arc<Mutex<String>>);

    impl Folder {
        fn new(at: &str) -> Self {
            Self(Arc::new(Mutex::new(at.into())))
        }

        fn cd(&self, to: &str) {
            *self.0.lock().unwrap() = to.into();
        }

        fn probe(&self) -> FolderProbe {
            let at = Arc::clone(&self.0);
            FolderProbe::new(move || Some(PathBuf::from(at.lock().unwrap().clone())))
        }
    }

    fn pane(pane: u64, probe: FolderProbe) -> PaneSnapshot {
        PaneSnapshot {
            pane,
            custom_program: false,
            probe,
            reported: None,
        }
    }

    fn window(name: &str, panes: &[u64], folder: &Folder) -> WindowSnapshot {
        WindowSnapshot::new(
            SnapshotKind::Plain {
                name: name.into(),
                layout: layout("anything", 1, 1, &[panes]),
                panes: panes.iter().map(|p| pane(*p, folder.probe())).collect(),
            },
            100,
            30,
        )
    }

    fn started(tag: &str) -> (PathBuf, Recorder) {
        let dir = scratch(tag);
        let rec = Recorder::manual();
        rec.enable(&dir).unwrap();
        (dir, rec)
    }

    fn reg_path(dir: &Path, rec: &Recorder) -> PathBuf {
        let id = rec.instance_id().unwrap();
        dir.join("windows").join(format!("{}.reg", id.to_hex()))
    }

    fn record(dir: &Path, rec: &Recorder) -> Document {
        decode(&fs::read(reg_path(dir, rec)).unwrap()).unwrap()
    }

    /// Runs whatever is armed, however far off. `true`: a file was written.
    fn pass(rec: &Recorder, wall_ms: u64) -> bool {
        rec.run_due_at(Instant::now() + INPUT_TIMER * 2, wall_ms)
            .unwrap()
    }

    fn folders(doc: &Document, window: usize) -> Vec<Option<String>> {
        match &doc.windows[window].kind {
            WindowKind::Plain { panes, .. } | WindowKind::DefaultSession { panes, .. } => {
                panes.iter().map(|p| p.folder.clone()).collect()
            }
            other => panic!("not a plain window: {other:?}"),
        }
    }

    #[test]
    fn off_touches_nothing() {
        let dir = scratch("off");
        let rec = Recorder::manual();
        assert!(!rec.is_on());
        let folder = Folder::new("/tmp");
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        rec.note_focus(WindowId(1));
        rec.note_input();
        rec.handed_over(WindowId(1), "s");
        rec.window_closed_by_user(WindowId(1));
        rec.adoption_done(id(1));
        assert!(rec.adopt(id(1)).is_err());
        rec.quitting();
        rec.set_recording(Recording::Off, &dir).unwrap();
        assert_eq!(rec.next_deadline(), None);
        assert!(!pass(&rec, NOW));
        rec.shutdown();
        assert_eq!(rec.instance_id(), None);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "no folder was made");

        // The same with the recorder the windows use: no thread either.
        let rec = Recorder::new();
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        rec.note_input();
        assert!(!rec.has_thread());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn an_idle_recorder_never_writes() {
        let (dir, rec) = started("idle");
        assert!(rec.is_on());
        assert_eq!(rec.next_deadline(), None, "nothing is armed");
        assert!(!pass(&rec, NOW));
        assert_eq!(rec.writes(), 0);
        assert!(!reg_path(&dir, &rec).exists());
        // A focus change alone arms nothing.
        rec.note_focus(WindowId(1));
        assert_eq!(rec.next_deadline(), None);

        // After a write nothing is armed again.
        let folder = Folder::new("/srv");
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW));
        assert_eq!(rec.next_deadline(), None);
        assert!(!pass(&rec, NOW + 1));
        assert_eq!(rec.writes(), 1);
    }

    #[test]
    fn a_mark_is_written_one_second_later() {
        let (dir, rec) = started("debounce");
        let folder = Folder::new("/srv/one");
        let before = Instant::now();
        rec.window_changed(WindowId(1), window("w", &[1, 2], &folder), Mark::Dirty);
        let due = rec.next_deadline().unwrap();
        assert!(due >= before + DEBOUNCE && due <= Instant::now() + DEBOUNCE);
        // More marks do not push the write further off.
        rec.window_changed(WindowId(1), window("w", &[1, 2], &folder), Mark::Dirty);
        rec.window_changed(WindowId(2), window("x", &[7], &folder), Mark::Dirty);
        assert_eq!(rec.next_deadline(), Some(due));

        assert!(!rec.run_due_at(before + DEBOUNCE / 2, NOW).unwrap());
        assert!(!reg_path(&dir, &rec).exists());
        // The folder is read at the write, not at the mark.
        folder.cd("/srv/two");
        assert!(rec.run_due_at(due, NOW).unwrap());

        let doc = record(&dir, &rec);
        assert_eq!(doc.instance, rec.instance_id().unwrap());
        assert_eq!(doc.written_ms, NOW);
        assert_eq!(doc.attempts, 0);
        assert_eq!(doc.windows.len(), 2);
        assert_eq!(
            folders(&doc, 0),
            [Some("/srv/two".into()), Some("/srv/two".into())]
        );
        let w = &doc.windows[0];
        assert_eq!((w.cols, w.rows, w.state), (100, 30, WindowState::Normal));
        match &w.kind {
            WindowKind::Plain { name, layout, .. } => {
                assert_eq!(name, "w");
                assert_eq!(
                    (layout.name.as_str(), layout.cols, layout.rows),
                    ("w", 100, 30)
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn equal_content_is_not_written_twice() {
        let (dir, rec) = started("equal");
        let folder = Folder::new("/srv");
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW));
        let first = fs::read(reg_path(&dir, &rec)).unwrap();

        // Marked again with nothing changed: a pass, no write.
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(rec.next_deadline().is_some());
        assert!(!pass(&rec, NOW + 5000));
        assert_eq!(rec.writes(), 1);
        assert_eq!(fs::read(reg_path(&dir, &rec)).unwrap(), first);

        // A report that changes nothing a write is due for marks nothing.
        let mut same = window("w", &[1], &folder);
        if let SnapshotKind::Plain { panes, .. } = &mut same.kind {
            panes[0].reported = Some("/elsewhere".into());
        }
        rec.window_changed(WindowId(1), same, Mark::IfChanged);
        assert_eq!(rec.next_deadline(), None);
        // One that does, marks.
        rec.window_changed(WindowId(1), window("w", &[1, 2], &folder), Mark::IfChanged);
        assert!(pass(&rec, NOW + 6000));
        assert_eq!(rec.writes(), 2);
        let mut wider = window("w", &[1, 2], &folder);
        wider.cols = 101;
        rec.window_changed(WindowId(1), wider, Mark::IfChanged);
        assert!(pass(&rec, NOW + 7000));
        let mut maximized = window("w", &[1, 2], &folder);
        maximized.cols = 101;
        maximized.state = WindowState::Maximized;
        rec.window_changed(WindowId(1), maximized, Mark::IfChanged);
        assert!(pass(&rec, NOW + 8000));
        assert_eq!(rec.writes(), 4);
        assert_eq!(record(&dir, &rec).windows[0].state, WindowState::Maximized);

        // An unchanged record is written again once a day has passed, so
        // that its age is that of the process's last sign of life.
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW + 9000));
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW + 9000 + 25 * 60 * 60 * 1000));
        assert_eq!(rec.writes(), 6);
    }

    #[test]
    fn the_sixty_second_timer_is_armed_only_by_input() {
        let (dir, rec) = started("input");
        let folder = Folder::new("/srv");
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW));
        assert_eq!(rec.next_deadline(), None, "no input, no timer");

        // A `cd` raises no event: without input nothing ever looks.
        folder.cd("/srv/deeper");
        assert!(!pass(&rec, NOW + 1000));

        let before = Instant::now();
        rec.note_input();
        let due = rec.next_deadline().unwrap();
        assert!(due >= before + INPUT_TIMER && due <= Instant::now() + INPUT_TIMER);
        // More input does not move the timer.
        rec.note_input();
        rec.note_input();
        assert_eq!(rec.next_deadline(), Some(due));
        assert!(
            !rec.run_due_at(due - Duration::from_secs(1), NOW + 2000)
                .unwrap()
        );
        assert_eq!(rec.writes(), 1);
        assert!(rec.run_due_at(due, NOW + 3000).unwrap());
        assert_eq!(
            folders(&record(&dir, &rec), 0),
            [Some("/srv/deeper".into())]
        );

        // The timer ran: it is not armed again until the next input.
        assert_eq!(rec.next_deadline(), None);
        rec.note_input();
        assert!(rec.next_deadline().is_some());
        // Input with no change of folder: a pass, no write.
        assert!(!pass(&rec, NOW + 4000));
        assert_eq!(rec.writes(), 2);
        assert_eq!(rec.next_deadline(), None);
    }

    #[test]
    fn the_folder_is_the_programs_then_the_reported_one() {
        let (dir, rec) = started("folders");
        let pane_with = |n: u64, probe: FolderProbe, reported: Option<&str>| PaneSnapshot {
            reported: reported.map(Into::into),
            ..pane(n, probe)
        };
        let at = |p: &'static str| FolderProbe::new(move || Some(PathBuf::from(p)));
        let long = format!("/{}", "x".repeat(4096));
        let long_probe = {
            let long = long.clone();
            FolderProbe::new(move || Some(PathBuf::from(long.clone())))
        };
        let not_text = FolderProbe::new(|| {
            use std::os::unix::ffi::OsStringExt as _;
            Some(PathBuf::from(std::ffi::OsString::from_vec(vec![
                b'/', 0xff, 0xfe,
            ])))
        });
        let panes = vec![
            // The program's folder wins over what it reported.
            pane_with(1, at("/proc/place"), Some("/reported")),
            // No folder of the program: the reported one.
            pane_with(2, FolderProbe::none(), Some("/reported")),
            pane_with(3, FolderProbe::new(|| None), Some("/reported/too")),
            // Neither.
            pane_with(4, FolderProbe::none(), None),
            // A folder outside the rules is not recorded.
            pane_with(5, at("relative"), None),
            pane_with(6, long_probe, Some("also relative")),
            pane_with(7, at("/a\u{1b}]0;x\u{7}"), Some("/a\nb")),
            pane_with(8, not_text, None),
        ];
        let snap = WindowSnapshot::new(
            SnapshotKind::Plain {
                name: "w".into(),
                layout: layout("w", 80, 24, &[&[1, 2, 3, 4, 5, 6, 7, 8]]),
                panes,
            },
            80,
            24,
        );
        rec.window_changed(WindowId(1), snap, Mark::Dirty);
        assert!(pass(&rec, NOW));
        assert_eq!(
            folders(&record(&dir, &rec), 0),
            [
                Some("/proc/place".into()),
                Some("/reported".into()),
                Some("/reported/too".into()),
                None,
                None,
                None,
                None,
                None,
            ]
        );
    }

    /// A window that is a session only because new windows are kept
    /// running: the folders its link reads from the service pass the rule
    /// a plain window's do, and a move shows at the next write.
    #[test]
    fn a_session_windows_folders_from_the_service_pass_the_same_rule() {
        let (dir, rec) = started("session-folders");
        let at = |p: &'static str| FolderProbe::new(move || Some(PathBuf::from(p)));
        let long = format!("/{}", "x".repeat(4096));
        let long_probe = FolderProbe::new(move || Some(PathBuf::from(long.clone())));
        let moving = Folder::new("/srv/project");
        let snap = |moving: &Folder| {
            WindowSnapshot::new(
                SnapshotKind::DefaultSession {
                    session: "session-1".into(),
                    stamp: Some(crate::window_registry::SessionStamp {
                        id: 7,
                        created_ms: 1_700_000_000_000,
                    }),
                    name: "w".into(),
                    layout: layout("w", 80, 24, &[&[1, 2, 3, 4, 5]]),
                    panes: vec![
                        pane(1, moving.probe()),
                        pane(2, at("/a\u{1b}]0;x\u{7}")),
                        pane(3, long_probe.clone()),
                        pane(4, at("relative")),
                        PaneSnapshot {
                            reported: Some("/reported".into()),
                            ..pane(5, FolderProbe::none())
                        },
                    ],
                },
                80,
                24,
            )
        };
        rec.window_changed(WindowId(1), snap(&moving), Mark::Dirty);
        assert!(pass(&rec, NOW));
        let expected = |first: &str| {
            vec![
                Some(first.to_owned()),
                None,
                None,
                None,
                Some("/reported".into()),
            ]
        };
        assert_eq!(folders(&record(&dir, &rec), 0), expected("/srv/project"));
        // The session's stamp is written as the window gave it.
        assert!(matches!(
            record(&dir, &rec).windows[0].kind,
            crate::window_registry::WindowKind::DefaultSession {
                stamp: Some(crate::window_registry::SessionStamp {
                    id: 7,
                    created_ms: 1_700_000_000_000,
                }),
                ..
            }
        ));
        moving.cd("/srv/project/src");
        rec.window_changed(WindowId(1), snap(&moving), Mark::Dirty);
        assert!(pass(&rec, NOW + 1000));
        assert_eq!(
            folders(&record(&dir, &rec), 0),
            expected("/srv/project/src")
        );
    }

    const MARKERS: [&str; 6] = [
        "MARKER-TITLE",
        "MARKER-COMMAND",
        "MARKER-PROGRAM",
        "MARKER-ENVIRONMENT",
        "MARKER-PARKED",
        "MARKER-HISTORY",
    ];

    fn assert_no_marker(bytes: &[u8]) {
        for m in MARKERS {
            let found = bytes.windows(m.len()).any(|w| w == m.as_bytes());
            assert!(!found, "{m} is in the record");
        }
    }

    #[test]
    fn nothing_a_program_said_reaches_the_file() {
        let (dir, rec) = started("markers");
        let folder = Folder::new("/srv/project");
        // A layout as a careless caller would hand it over: the program,
        // its state and a parked pane with its title still in it.
        let mut doc = layout("MARKER-TITLE", 80, 24, &[&[1, 2], &[3]]);
        doc.rev = 77;
        doc.daemon_now_ms = 99;
        doc.session = wire::SessionId(5);
        for f in &mut doc.panes {
            f.program = "MARKER-PROGRAM --flag MARKER-COMMAND".into();
            f.integrated = true;
            f.command_since_ms = Some(12);
            f.program_running = Some(true);
            f.monitor_activity = true;
            f.monitor_silence_s = 9;
        }
        doc.tabs[0].history = vec![wire::PaneId(2), wire::PaneId(1)];
        doc.tabs[0].bell = true;
        doc.tabs[1].activity = true;
        doc.tabs[1].progress = Progress::Error(3);
        doc.panes.push(PaneFacts {
            program: "MARKER-PARKED".into(),
            ..facts(9)
        });
        doc.tray.push(TrayDoc {
            pane: wire::PaneId(9),
            from_tab: wire::TabId(1),
            parked_ms: 1,
            started_ms: 1,
            state: TaskStateDoc::Running,
            bell: true,
            activity: true,
            unseen: true,
            title: "MARKER-PARKED MARKER-TITLE".into(),
        });
        let mut panes: Vec<PaneSnapshot> = [1, 2, 3, 9]
            .iter()
            .map(|p| pane(*p, folder.probe()))
            .collect();
        panes[1].custom_program = true;
        let snap = WindowSnapshot::new(
            SnapshotKind::Plain {
                name: "plain-1".into(),
                layout: doc,
                panes,
            },
            80,
            24,
        );
        rec.window_changed(WindowId(1), snap, Mark::Dirty);
        // A window whose name is a title cannot be recorded at all.
        rec.window_changed(
            WindowId(2),
            window("MARKER-TITLE: ~/x", &[5], &folder),
            Mark::Dirty,
        );
        // Nor can a pane's environment travel as its profile or folder.
        let odd = Folder::new("/srv\u{1b}]0;MARKER-ENVIRONMENT\u{7}");
        rec.window_changed(WindowId(3), window("plain-3", &[6], &odd), Mark::Dirty);
        assert!(pass(&rec, NOW));

        let bytes = fs::read(reg_path(&dir, &rec)).unwrap();
        assert_no_marker(&bytes);
        let doc = decode(&bytes).unwrap();
        assert_eq!(doc.windows.len(), 2);
        match &doc.windows[0].kind {
            WindowKind::Plain { layout, panes, .. } => {
                assert_eq!(layout.tabs.len(), 2);
                assert!(layout.tray.is_empty());
                assert_eq!(panes.len(), 3, "the parked pane is not recorded");
                assert!(panes[1].custom_program && !panes[0].custom_program);
                assert_eq!(panes[0].folder.as_deref(), Some("/srv/project"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(folders(&doc, 1), [None]);
    }

    #[test]
    fn a_closed_window_leaves_and_quitting_keeps() {
        let (dir, rec) = started("close");
        let folder = Folder::new("/srv");
        for n in 1..=3 {
            rec.window_changed(
                WindowId(n),
                window(&format!("w{n}"), &[n], &folder),
                Mark::Dirty,
            );
        }
        rec.note_focus(WindowId(2));
        assert!(pass(&rec, NOW));
        let doc = record(&dir, &rec);
        assert_eq!(doc.windows.len(), 3);
        // Opening order; the focus sequence tells the stacking.
        let focused: Vec<bool> = doc.windows.iter().map(|w| w.focused).collect();
        assert_eq!(focused, [false, true, false]);
        assert!(doc.windows[1].order > doc.windows[2].order);
        assert!(doc.windows[2].order > doc.windows[0].order);

        // The user closes one window: it leaves at the next write.
        rec.window_closed_by_user(WindowId(1));
        assert!(rec.next_deadline().is_some());
        assert!(pass(&rec, NOW + 1));
        assert_eq!(record(&dir, &rec).windows.len(), 2);
        assert!(!record(&dir, &rec).quit);

        // Quitting writes at once and keeps what was open, whatever
        // closes afterwards.
        rec.window_changed(WindowId(4), window("w4", &[4], &folder), Mark::Dirty);
        folder.cd("/srv/last");
        rec.quitting();
        assert_eq!(rec.next_deadline(), None);
        let kept = record(&dir, &rec);
        assert_eq!(kept.windows.len(), 3);
        assert!(kept.quit);
        assert_eq!(folders(&kept, 2), [Some("/srv/last".into())]);
        for n in 2..=4 {
            rec.window_closed_by_user(WindowId(n));
        }
        rec.window_changed(WindowId(5), window("w5", &[5], &folder), Mark::Dirty);
        rec.note_input();
        assert_eq!(rec.next_deadline(), None);

        // A window the quit prompt detached stays, as a window on its
        // session; that is written at once.
        rec.handed_over(WindowId(3), "w3");
        rec.window_closed_by_user(WindowId(3));
        rec.shutdown();
        let path = dir
            .join("windows")
            .join(format!("{}.reg", kept.instance.to_hex()));
        let last = decode(&fs::read(path).unwrap()).unwrap();
        assert_eq!(last.windows.len(), 3);
        assert!(last.quit, "a hand-over during the quit keeps the mark");
        assert_eq!(
            last.windows[1].kind,
            WindowKind::Session {
                name: "w3".into(),
                read_only: false,
                independent: false,
            }
        );
        assert!(matches!(last.windows[0].kind, WindowKind::Plain { .. }));
    }

    #[test]
    fn a_quit_that_does_not_finish_takes_its_mark_back_at_once_and_goes_on_recording() {
        let (dir, rec) = started("quit-stopped");
        let folder = Folder::new("/srv");
        for n in 1..=3 {
            rec.window_changed(
                WindowId(n),
                window(&format!("w{n}"), &[n], &folder),
                Mark::Dirty,
            );
        }
        rec.note_focus(WindowId(1));
        assert!(pass(&rec, NOW));

        // Without a quit before it, nothing happens.
        rec.quit_stopped();
        assert_eq!(rec.next_deadline(), None);

        // The application quits; one window closes, the others cannot.
        rec.quitting();
        rec.window_closed_by_user(WindowId(1));
        rec.window_closed_by_user(WindowId(1));
        assert_eq!(rec.next_deadline(), None);
        assert_eq!(record(&dir, &rec).windows.len(), 3);
        assert!(record(&dir, &rec).quit);

        // The quit is over: the record is written at once, without the
        // mark and without the window that closed.
        rec.quit_stopped();
        assert_eq!(rec.next_deadline(), None);
        let doc = record(&dir, &rec);
        assert!(!doc.quit);
        assert_eq!(doc.windows.len(), 2);
        assert!(doc.windows.iter().all(|w| !w.focused));

        // Recording goes on as before, and a later quit keeps again.
        rec.window_closed_by_user(WindowId(2));
        assert!(pass(&rec, NOW + 2));
        assert_eq!(record(&dir, &rec).windows.len(), 1);
        rec.quitting();
        rec.window_closed_by_user(WindowId(3));
        rec.shutdown();
        let path = dir
            .join("windows")
            .join(format!("{}.reg", doc.instance.to_hex()));
        let last = decode(&fs::read(path).unwrap()).unwrap();
        assert_eq!(last.windows.len(), 1);
        assert!(last.quit);
    }

    #[test]
    fn the_mark_of_a_quit_is_on_the_disk_when_quitting_returns() {
        // A recorder with its own thread: nothing is left to it.
        let dir = scratch("quit-now");
        let rec = Recorder::new();
        rec.enable(&dir).unwrap();
        let folder = Folder::new("/srv");
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        rec.window_changed(WindowId(2), window("v", &[2], &folder), Mark::Dirty);
        let path = reg_path(&dir, &rec);
        // Well inside the debounce: the first write is not due yet.
        rec.quitting();
        let doc = decode(&fs::read(&path).unwrap()).unwrap();
        assert!(doc.quit);
        assert_eq!(doc.windows.len(), 2);
        // The process ends as a quit does: the windows close, then the
        // shutdown; the file is the one written at the quit.
        let bytes = fs::read(&path).unwrap();
        rec.window_closed_by_user(WindowId(1));
        rec.window_closed_by_user(WindowId(2));
        rec.shutdown();
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn an_end_that_runs_no_code_leaves_a_record_without_the_mark() {
        let (dir, rec) = started("abrupt");
        let folder = Folder::new("/srv");
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW));
        let path = reg_path(&dir, &rec);
        // A kill, a signal or a lost display: no shutdown, no quit. The
        // recorder goes with the process.
        drop(rec);
        let doc = decode(&fs::read(&path).unwrap()).unwrap();
        assert!(!doc.quit);
        assert_eq!(doc.windows.len(), 1);

        // The same right after a quit that was called off.
        let (dir, rec) = started("abrupt-after-quit");
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        rec.quitting();
        rec.quit_stopped();
        let path = reg_path(&dir, &rec);
        drop(rec);
        assert!(!decode(&fs::read(&path).unwrap()).unwrap().quit);
    }

    #[test]
    fn a_window_detached_on_its_own_leaves_and_one_kept_open_changes_kind() {
        let (dir, rec) = started("detach");
        let folder = Folder::new("/srv");
        rec.window_changed(WindowId(1), window("one", &[1], &folder), Mark::Dirty);
        rec.window_changed(WindowId(2), window("two", &[2], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW));
        // The first is handed over and stays open.
        rec.handed_over(WindowId(1), "one");
        assert!(rec.next_deadline().is_some(), "the kind changed: a mark");
        assert!(pass(&rec, NOW + 1));
        assert!(matches!(
            record(&dir, &rec).windows[0].kind,
            WindowKind::Session { .. }
        ));
        // The second is handed over and closes: it leaves the record.
        rec.handed_over(WindowId(2), "two");
        rec.window_closed_by_user(WindowId(2));
        assert!(pass(&rec, NOW + 2));
        let doc = record(&dir, &rec);
        assert_eq!(doc.windows.len(), 1);
        assert!(matches!(&doc.windows[0].kind, WindowKind::Session { name, .. } if name == "one"));
    }

    #[test]
    fn closing_the_last_window_keeps_nothing() {
        let (dir, rec) = started("last");
        let folder = Folder::new("/srv");
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW));
        assert_eq!(fs::read_dir(dir.join("windows")).unwrap().count(), 2);
        rec.window_closed_by_user(WindowId(1));
        rec.shutdown();
        assert_eq!(fs::read_dir(dir.join("windows")).unwrap().count(), 0);
        assert!(!rec.is_on());
    }

    #[test]
    fn a_process_that_ends_without_closing_its_windows_leaves_an_orphan() {
        let (dir, rec) = started("orphan");
        let folder = Folder::new("/srv");
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        let id = rec.instance_id().unwrap();
        let store = store::Store::open(&dir).unwrap();
        // Running: not an orphan, even before its first write.
        assert!(store.scan(now_ms()).unwrap().orphans.is_empty());
        folder.cd("/srv/end");
        // The process ends in order with the window still open: what was
        // due is written and the lock let go.
        rec.shutdown();
        let scan = store.scan(now_ms()).unwrap();
        assert_eq!(scan.orphans.len(), 1);
        assert_eq!(scan.orphans[0].id(), id);
        // Not quit: it reads as a crash.
        assert!(!scan.orphans[0].document().quit);
        assert_eq!(
            folders(scan.orphans[0].document(), 0),
            [Some("/srv/end".into())]
        );
    }

    #[test]
    fn restoring_names_the_old_record_before_it_is_deleted() {
        let dir = scratch("adopt");
        // An earlier process left a record.
        let old = Recorder::manual();
        old.enable(&dir).unwrap();
        let folder = Folder::new("/srv");
        old.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        let old_id = old.instance_id().unwrap();
        old.shutdown();

        let rec = Recorder::manual();
        rec.enable(&dir).unwrap();
        let store = store::Store::open(&dir).unwrap();
        let mut scan = store.scan(now_ms()).unwrap();
        assert_eq!(scan.orphans.len(), 1);
        let mut orphan = scan.orphans.remove(0);
        assert_eq!(orphan.bump_attempts().unwrap(), 1);
        // Written at once, before any window of its own exists.
        rec.adopt(old_id).unwrap();
        assert_eq!(rec.writes(), 1);
        let mine = record(&dir, &rec);
        assert_eq!(mine.adopted, [old_id]);
        assert!(mine.windows.is_empty());
        rec.adopt(old_id).unwrap();
        assert_eq!(record(&dir, &rec).adopted, [old_id], "named once");

        orphan.delete().unwrap();
        rec.adoption_done(old_id);
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW + 1));
        let mine = record(&dir, &rec);
        assert!(mine.adopted.is_empty());
        assert_eq!(mine.windows.len(), 1);
        let scan = store.scan(now_ms()).unwrap();
        assert!(scan.orphans.is_empty());
        assert_eq!(scan.running, 1);
    }

    #[test]
    fn more_windows_than_a_record_holds_drops_the_longest_unfocused() {
        let (dir, rec) = started("many-windows");
        let folder = Folder::new("/srv");
        for n in 1..=70 {
            rec.window_changed(
                WindowId(n),
                window(&format!("w{n}"), &[n], &folder),
                Mark::Dirty,
            );
        }
        rec.note_focus(WindowId(1));
        assert!(pass(&rec, NOW));
        let doc = record(&dir, &rec);
        assert_eq!(doc.windows.len(), 64);
        let name = |w: &WindowRecord| match &w.kind {
            WindowKind::Plain { name, .. } => name.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(name(&doc.windows[0]), "w1");
        assert_eq!(name(&doc.windows[1]), "w8");
        assert_eq!(name(&doc.windows[63]), "w70");
    }

    #[test]
    fn turning_recording_off_deletes_this_process_s_files_only() {
        let dir = scratch("turn-off");
        let other = Recorder::manual();
        other.enable(&dir).unwrap();
        let folder = Folder::new("/srv");
        other.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&other, NOW));

        let rec = Recorder::manual();
        rec.set_recording(Recording::On, &dir).unwrap();
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW));
        assert_eq!(fs::read_dir(dir.join("windows")).unwrap().count(), 4);
        rec.set_recording(Recording::Off, &dir).unwrap();
        assert!(!rec.is_on());
        assert_eq!(fs::read_dir(dir.join("windows")).unwrap().count(), 2);
        assert_eq!(record(&dir, &other).windows.len(), 1);
        // Nothing is remembered from before.
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert_eq!(rec.next_deadline(), None);
        // On again: a new id, and the windows report again.
        rec.set_recording(Recording::On, &dir).unwrap();
        assert!(!pass(&rec, NOW));
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(pass(&rec, NOW));
        assert_eq!(fs::read_dir(dir.join("windows")).unwrap().count(), 4);
    }

    #[test]
    fn test_and_one_off_processes_do_not_record() {
        let plain = LaunchOptions::default();
        assert!(Recorder::may_record(&plain));
        let with = |change: &dyn Fn(&mut LaunchOptions)| {
            let mut o = LaunchOptions::default();
            change(&mut o);
            Recorder::may_record(&o)
        };
        assert!(!with(&|o| o.config = Some("/x/config.toml".into())));
        assert!(!with(&|o| o.overrides = vec!["font.size=12".into()]));
        // A second process of the usual kind records under its own id.
        assert!(with(&|o| o.new_instance = true));
        assert!(with(&|o| o.tab = true));
        assert!(with(&|o| o.profile = Some("dev".into())));
    }

    #[test]
    fn the_recorder_s_own_thread_writes_and_stops() {
        let dir = scratch("thread");
        let rec = Recorder::new();
        rec.enable(&dir).unwrap();
        assert!(!rec.has_thread(), "no thread before the first mark");
        let folder = Folder::new("/srv");
        rec.window_changed(WindowId(1), window("w", &[1], &folder), Mark::Dirty);
        assert!(rec.has_thread());
        let path = reg_path(&dir, &rec);
        let give_up = Instant::now() + Duration::from_secs(30);
        while !path.exists() {
            assert!(Instant::now() < give_up, "the record was not written");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(record(&dir, &rec).windows.len(), 1);
        assert_eq!(rec.write_failures(), 0);
        rec.shutdown();
        let give_up = Instant::now() + Duration::from_secs(30);
        while rec.has_thread() {
            assert!(Instant::now() < give_up, "the thread did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

// ---------------------------------------------------------- Windows place

/// A plain window placed as the Windows window records it.
fn windows_placed(name: &str, at: (i32, i32)) -> WindowRecord {
    let mut w = plain(name, &[&[1], &[2]]);
    w.monitor = Some(MonitorRecord {
        connector: "DISPLAY1".into(),
        description: "DISPLAY1".into(),
    });
    w.floating = Some(true);
    w.position = Some(at);
    w.pixel_size = Some((724, 457));
    w.desktop = Some(Desktop::Windows);
    w
}

// Broken: the Windows form of a window's place lost in a round trip, or a
// new desktop put before an old one (which would make every record
// written before read as another desktop), would fail here; so would a
// place recorded on Windows being asked of another desktop, or a
// Windows place not given back on Windows.
#[test]
fn a_windows_window_s_place_survives_a_round_trip_and_is_asked_of_windows_only() {
    use crate::window_restore::{Here, placed};
    use crabitty_config::model::RestorePlacement;

    assert_eq!(postcard::to_allocvec(&Desktop::Macos).unwrap(), [6]);
    assert_eq!(postcard::to_allocvec(&Desktop::Windows).unwrap(), [7]);
    let mut doc = document(
        id(4),
        vec![
            windows_placed("one", (40, 60)),
            windows_placed("two", (-1200, 30)),
        ],
    );
    doc.windows[1].state = WindowState::Maximized;
    let bytes = encode(&doc).unwrap();
    assert_eq!(decode(&bytes).unwrap(), doc);

    let monitors = ["DISPLAY1".to_owned()];
    let here = Here {
        desktop: Some(Desktop::Windows),
        monitors: &monitors,
    };
    let (shape, place) = placed(&doc.windows[0], RestorePlacement::Full, here);
    assert_eq!(shape.state, WindowState::Normal);
    assert_eq!(place.position, Some((40, 60)));
    assert_eq!(place.monitor.as_deref(), Some("DISPLAY1"));
    // A maximised window is maximised again, not put at a position.
    let (shape, place) = placed(&doc.windows[1], RestorePlacement::Full, here);
    assert_eq!(shape.state, WindowState::Maximized);
    assert_eq!(place.position, None);
    // Another desktop is not asked for what Windows recorded.
    let mac = Here {
        desktop: Some(Desktop::Macos),
        monitors: &monitors,
    };
    assert_eq!(
        placed(&doc.windows[0], RestorePlacement::Full, mac)
            .1
            .position,
        None
    );
    // A monitor that is gone takes the position with it.
    let other = ["DISPLAY2".to_owned()];
    let gone = Here {
        desktop: Some(Desktop::Windows),
        monitors: &other,
    };
    assert_eq!(
        placed(&doc.windows[0], RestorePlacement::Full, gone)
            .1
            .position,
        None
    );
    // `state` keeps the size and the state, never the place.
    assert_eq!(
        placed(&doc.windows[0], RestorePlacement::State, here)
            .1
            .position,
        None
    );
}

// ------------------------------------------------------- Windows files

#[cfg(windows)]
fn scratch_win(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "window-registry-win-test-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    // The state folder of the store, inside a folder of the test as the
    // application's folder would be.
    let state = d.join("app").join("state");
    std::fs::create_dir_all(&state).unwrap();
    state
}

#[cfg(windows)]
mod windows_files {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use super::super::store::Store;
    use super::*;

    /// A junction at `link` leading to the folder `target` (`mklink /J`
    /// needs no privilege). `false` when the system refused.
    fn junction(link: &Path, target: &Path) -> bool {
        Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn reg(store: &Store, id: InstanceId) -> PathBuf {
        store.dir().join(format!("{}.reg", id.to_hex()))
    }

    // Broken: a claim that cannot write or be found again, a second claim
    // of an id a process holds, a record of a running process offered, or
    // files left behind by a write or a removal, would fail.
    #[test]
    fn a_record_is_written_held_found_and_removed() {
        let state = scratch_win("round");
        let store = Store::open(&state).unwrap();
        let claim = store.claim(id(1)).unwrap();
        let doc = document(id(1), vec![windows_placed("w", (10, 20))]);
        claim.write(&encode(&doc).unwrap()).unwrap();
        assert_eq!(fs::read_dir(store.dir()).unwrap().count(), 2);
        assert!(store.claim(id(1)).is_err(), "the id is held");
        let scan = store.scan(NOW).unwrap();
        assert_eq!(scan.running, 1);
        assert!(scan.orphans.is_empty());
        // The process is gone: its record is an orphan with its place.
        drop(claim);
        let mut scan = store.scan(NOW).unwrap();
        assert_eq!(scan.orphans.len(), 1);
        let orphan = scan.orphans.remove(0);
        assert_eq!(orphan.document(), &doc);
        println!(
            "OBSERVED: a record read back on Windows: {:?}",
            orphan.document().windows[0].position
        );
        // Held by the scan: a second scan sees it as in use.
        assert_eq!(store.scan(NOW).unwrap().running, 1);
        orphan.delete().unwrap();
        assert_eq!(fs::read_dir(store.dir()).unwrap().count(), 0);
    }

    // Broken: a registry folder, a state folder or an application folder
    // that is a junction being used (a write would land where the link
    // leads), would fail.
    #[test]
    fn a_reparse_point_in_the_path_is_refused() {
        let base = scratch_win("links");
        let real = base.join("..").join("real");
        fs::create_dir_all(&real).unwrap();
        // The registry's folder itself.
        if junction(&base.join(super::super::store::FOLDER), &real) {
            assert!(Store::open(&base).is_err());
            println!("OBSERVED: a junction as the registry's folder is refused");
        } else {
            println!("SKIPPED: this account cannot make a junction");
            return;
        }
        // The state folder.
        let other = scratch_win("links-state");
        let linked_state = other.join("..").join("state-link");
        assert!(junction(&linked_state, &other));
        assert!(Store::open(&linked_state).is_err());
        // The application's folder above the state folder.
        let app = scratch_win("links-app");
        let app_dir = app.parent().unwrap().to_path_buf();
        let linked_app = app_dir.parent().unwrap().join("app-link");
        assert!(junction(&linked_app, &app_dir));
        assert!(Store::open(&linked_app.join("state")).is_err());
        println!("OBSERVED: a junction as the state or the application folder is refused");
    }

    // Broken: a record that is a symbolic link being read (its target is
    // whatever the link's maker chose) or its target being deleted, would
    // fail.
    #[test]
    fn a_record_that_is_a_link_is_refused_and_its_target_kept() {
        let state = scratch_win("file-link");
        let store = Store::open(&state).unwrap();
        let target = state.join("elsewhere.reg");
        let doc = document(id(7), vec![plain("w", &[&[1]])]);
        fs::write(&target, encode(&doc).unwrap()).unwrap();
        match std::os::windows::fs::symlink_file(&target, reg(&store, id(7))) {
            Ok(()) => {
                let scan = store.scan(NOW).unwrap();
                assert!(scan.orphans.is_empty());
                assert_eq!(scan.refused, vec![Refusal::Malformed("a link")]);
                assert!(target.exists(), "the link's target is not touched");
                println!("OBSERVED: a record that is a symbolic link is refused");
            }
            Err(e) => println!("SKIPPED: no symbolic link can be made here: {e}"),
        }
    }

    // Broken: a recorder that cannot be turned on on Windows, a quit that
    // does not keep both windows with their tabs and places, or a restore
    // that does not hand them back and take them over, would fail.
    #[test]
    fn two_windows_recorded_at_a_quit_come_back_with_tabs_and_places() {
        use crate::layout::WindowId;
        use crate::window_restore::{self, Here, Policy, Reading, placed};
        use crabitty_config::model::{RestorePlacement, RestoreWhen};

        let state = scratch_win("recorded");
        let rec = Recorder::new();
        rec.enable(&state).unwrap();
        for (n, at) in [(1u64, (40, 60)), (2, (160, 120))] {
            let w = windows_placed(&format!("w{n}"), at);
            let WindowKind::Plain { name, layout, .. } = w.kind else {
                unreachable!("a plain window")
            };
            let panes = layout
                .panes
                .iter()
                .map(|f| PaneSnapshot {
                    pane: f.pane.0,
                    custom_program: false,
                    probe: FolderProbe::none(),
                    reported: None,
                })
                .collect();
            let mut snap = WindowSnapshot::new(
                SnapshotKind::Plain {
                    name,
                    layout,
                    panes,
                },
                w.cols,
                w.rows,
            );
            snap.monitor = w.monitor;
            snap.floating = w.floating;
            snap.position = w.position;
            snap.pixel_size = w.pixel_size;
            snap.desktop = w.desktop;
            rec.window_changed(WindowId(n), snap, Mark::Dirty);
        }
        // The quit writes at once, with its mark.
        rec.quitting();
        rec.shutdown();
        drop(rec);

        let policy = Policy {
            after_crash: RestoreWhen::Ask,
            after_quit: RestoreWhen::Restore,
        };
        let found = window_restore::look(&state, 64, policy, Reading::Start)
            .unwrap()
            .expect("the folder exists");
        assert!(found.automatic());
        assert_eq!(found.plan.windows.len(), 2);
        let monitors = ["DISPLAY1".to_owned()];
        let here = Here {
            desktop: Some(Desktop::Windows),
            monitors: &monitors,
        };
        let mut places = Vec::new();
        for w in &found.plan.windows {
            let WindowKind::Plain { layout, .. } = &w.kind else {
                panic!("a plain window")
            };
            assert_eq!(layout.tabs.len(), 2);
            places.push(placed(w, RestorePlacement::Full, here).1.position);
        }
        places.sort();
        assert_eq!(places, vec![Some((40, 60)), Some((160, 120))]);
        println!("OBSERVED: two windows recorded at a quit come back at {places:?}");

        // The next process takes them over: its record names the old one
        // as restored, then the old one goes.
        let next = Recorder::new();
        next.enable(&state).unwrap();
        let (_, orphans) = found.into_parts();
        window_restore::finish(orphans, &next);
        let left = Store::open(&state).unwrap().scan(NOW).unwrap();
        assert!(left.orphans.is_empty());
        assert_eq!(left.running, 1, "only the new process's record is there");
        next.shutdown();
    }
}
