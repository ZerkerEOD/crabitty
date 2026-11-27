//! The i3 adapter against a window manager that is not there: the
//! scripted socket of the sway tests, in the test's own runtime folder,
//! answering with i3's tree, whose windows carry an X11 id and no process
//! id. No test reads the process environment, opens a display or touches a
//! socket outside its own folder.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::i3::I3;
use crate::i3ipc::MAGIC;
use crate::socket::Guard;
use crate::sway_tests::{
    Answer, Fake, PATIENT, Script, Win, command, reply, runtime_dir, success, tree, tree_request,
    want_workspace, world, world_with, ws,
};
use crate::{
    Caps, Change, DesktopKind, Env, Expect, Facts, Limit, Part, PlaceError, Placement, Placer, What,
};

const XID: u32 = 0x0160_0003;
const OTHER: u32 = 0x0220_0009;
const I3_SOCKET: &str = "i3/ipc-socket.777";

const VERSION: &str = r#"{"human_readable":"4.24 (2024-11-06)","loaded_config_file_name":"/home/u/.config/i3/config","minor":24,"patch":0,"major":4}"#;

fn i3_env(fake: &Fake) -> Env {
    Env {
        runtime_dir: Some(fake.root.clone()),
        hyprland: None,
        sway: None,
        i3: Some(fake.socket.clone()),
        current_desktop: Some("i3".to_owned()),
        x11: true,
        wayland: false,
    }
}

/// A fake i3 whose socket is in `i3/` under the runtime folder, as i3
/// makes it by default.
fn start(script: Script) -> Fake {
    Fake::start_at(script, I3_SOCKET)
}

fn connect(fake: &Fake) -> I3 {
    I3::connect_within(&i3_env(fake), Guard::current(), PATIENT)
        .expect("the adapter connects to the test's own socket")
}

/// The sway tests' world, answering the version as i3 does.
fn i3_version(mut world: Script) -> Script {
    Box::new(move |kind, payload| {
        if kind == 7 {
            reply(VERSION)
        } else {
            world(kind, payload)
        }
    })
}

fn i3_world(wins: Vec<Win>) -> Script {
    i3_version(world(wins))
}

fn shown(xid: u32) -> Expect {
    Expect {
        xid: Some(xid),
        ..Expect::now()
    }
}

fn on_screen(xid: u32) -> Expect {
    Expect {
        xid: Some(xid),
        ..Expect::mapped()
    }
}

/// A window event as i3 documents it: the container, with fields the
/// adapter does not read and another program's title.
fn event(change: &str, id: u64, xid: u32) -> String {
    format!(
        r#"{{"change":"{change}","container":{{"id":{id},"type":"con","window":{xid},"name":"a title, with; words","window_properties":{{"class":"Other","title":"x"}},"nodes":[],"floating_nodes":[]}}}}"#
    )
}

#[test]
fn a_window_is_found_by_its_x11_id_and_moved() {
    let fake = start(i3_world(vec![Win::x(12, XID), Win::x(13, OTHER)]));
    let mut adapter = connect(&fake);
    assert_eq!(adapter.desktop().kind, DesktopKind::I3);
    assert_eq!(
        adapter.desktop().version.map(|v| (v.major, v.minor)),
        Some((4, 24))
    );
    assert!(!adapter.desktop().wayland);
    assert_eq!(adapter.caps(), Caps::i3());
    assert!(!adapter.caps().sets_before_show());

    let want = Placement {
        workspace: Some(ws("3")),
        monitor: Some("HDMI-A-1".to_owned()),
        floating: Some(true),
        position: Some((100, 200)),
        size: Some((640, 480)),
        state: None,
    };
    let ticket = adapter.before_show(&shown(XID), &want).unwrap();
    assert_eq!(fake.requests().len(), 2, "nothing before the window shows");
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(done.monitor, Part::NotAsked);
    assert_eq!(done.floating, Part::Applied);
    assert_eq!(done.size, Part::Applied);
    assert_eq!(done.position, Part::Failed, "no position on i3");
    assert_eq!(
        done.facts,
        Facts {
            workspace: Some(ws("3")),
            floating: Some(true),
            position: None,
            size: Some((640, 480)),
            state: None,
        }
    );
    assert_eq!(
        fake.asked(),
        [
            tree_request(),
            command("[con_id=12] move container to workspace \"3\""),
            command("[con_id=12] floating enable"),
            tree_request(),
            command("[con_id=12] resize set width 640 px height 480 px"),
            tree_request(),
        ]
    );
    // The exact bytes of the tree request and of one command.
    let mut get_tree = MAGIC.to_vec();
    get_tree.extend_from_slice(&0u32.to_ne_bytes());
    get_tree.extend_from_slice(&4u32.to_ne_bytes());
    assert_eq!(fake.requests()[2].bytes, get_tree);
    let text = b"[con_id=12] move container to workspace \"3\"";
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&u32::try_from(text.len()).unwrap().to_ne_bytes());
    bytes.extend_from_slice(&0u32.to_ne_bytes());
    bytes.extend_from_slice(text);
    assert_eq!(fake.requests()[3].bytes, bytes);
    assert!(fake.asked().iter().all(|(_, p)| !p.contains("con_id=13")));
    assert!(fake.asked().iter().all(|(_, p)| !p.contains("position")));
}

#[test]
fn a_window_i3_manages_a_moment_later_is_waited_for() {
    let trees = Arc::new(AtomicUsize::new(0));
    let seen = trees.clone();
    let mut world = i3_world(vec![Win::x(12, XID)]);
    let fake = start(Box::new(move |kind, payload| {
        if kind == 4 && seen.fetch_add(1, Ordering::SeqCst) == 0 {
            return reply(&tree(&[]));
        }
        world(kind, payload)
    }));
    let mut adapter = connect(&fake);
    let want = want_workspace("3");
    let ticket = adapter.before_show(&shown(XID), &want).unwrap();
    // i3 announces the window; the adapter reads it after its first look
    // at the tree found nothing.
    fake.emit(&event("new", 12, XID));
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Applied);
    assert_eq!(
        fake.asked(),
        [
            tree_request(),
            tree_request(),
            command("[con_id=12] move container to workspace \"3\""),
            tree_request(),
        ]
    );
}

#[test]
fn another_windows_id_is_never_taken_for_ours() {
    let fake = start(i3_world(vec![Win::x(13, OTHER)]));
    let mut adapter = connect(&fake);
    adapter.bind_wait = Duration::from_millis(200);
    let want = want_workspace("3");
    // On screen already: the tree alone decides.
    let ticket = adapter.before_show(&on_screen(XID), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    assert_eq!(fake.asked(), [tree_request()]);
    // Just shown: an event for another window does not count, and the
    // tree is read once more when the wait is over.
    let ticket = adapter.before_show(&shown(XID), &want).unwrap();
    fake.emit(&event("new", 13, OTHER));
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    assert_eq!(
        fake.asked(),
        [tree_request(), tree_request(), tree_request()]
    );
    assert!(fake.asked().iter().all(|(kind, _)| *kind == 4));
}

#[test]
fn no_node_with_our_id_and_no_id_at_all_find_nothing() {
    let fake = start(i3_world(Vec::new()));
    let mut adapter = connect(&fake);
    adapter.bind_wait = Duration::from_millis(100);
    let want = want_workspace("3");
    // A window without an X11 id (not an X11 surface): nothing is asked.
    let ticket = adapter.before_show(&Expect::now(), &want).unwrap();
    assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    assert!(fake.asked().is_empty());
    // Three windows in a row that are not in the tree turn it off.
    for _ in 0..3 {
        let ticket = adapter.before_show(&on_screen(XID), &want).unwrap();
        assert_eq!(adapter.after_show(ticket, &want), Err(PlaceError::NotFound));
    }
    assert_eq!(adapter.caps(), Caps::NONE);
}

#[test]
fn a_name_outside_the_allow_list_sends_nothing() {
    let fake = start(i3_world(vec![Win::x(12, XID)]));
    let mut adapter = connect(&fake);
    for want in [
        want_workspace("3\"; exec xterm; \""),
        want_workspace("two words"),
        want_workspace("back_and_forth"),
        want_workspace("__i3_scratch"),
        Placement {
            monitor: Some("primary".to_owned()),
            ..Placement::default()
        },
    ] {
        assert_eq!(
            adapter.before_show(&shown(XID), &want).err(),
            Some(PlaceError::BadName),
            "{want:?}"
        );
    }
    assert!(fake.asked().is_empty());
}

#[test]
fn success_false_fails_its_part() {
    let fake = start(i3_version(world_with(
        vec![Win::x(12, XID)],
        |_, payload| {
            payload
                .contains("workspace")
                .then(|| reply(r#"[{"success":false,"error":"No such workspace"}]"#))
        },
    )));
    let mut adapter = connect(&fake);
    let want = want_workspace("3");
    let ticket = adapter.before_show(&on_screen(XID), &want).unwrap();
    let done = adapter.after_show(ticket, &want).unwrap();
    assert_eq!(done.workspace, Part::Failed);
    assert_eq!(done.facts.workspace, Some(ws("1")));
    assert_eq!(adapter.caps(), Caps::i3());
}

#[test]
fn three_refused_commands_in_a_row_turn_the_adapter_off() {
    let fake = start(i3_version(world_with(vec![Win::x(12, XID)], |_, _| {
        Some(reply(r#"[{"success":false}]"#))
    })));
    let mut adapter = connect(&fake);
    let want = want_workspace("3");
    for _ in 0..3 {
        assert_eq!(adapter.caps(), Caps::i3());
        let ticket = adapter.before_show(&on_screen(XID), &want).unwrap();
        assert_eq!(
            adapter.after_show(ticket, &want).unwrap().workspace,
            Part::Failed
        );
    }
    assert_eq!(adapter.caps(), Caps::NONE);
    assert_eq!(
        adapter.before_show(&on_screen(XID), &want).err(),
        Some(PlaceError::Off)
    );
}

#[test]
fn three_failures_in_a_row_turn_the_adapter_off() {
    let fake = start(Box::new(|kind, _| match kind {
        7 => reply(VERSION),
        2 => reply(r#"{"success":true}"#),
        _ => reply("this is not a tree"),
    }));
    let mut adapter = connect(&fake);
    let nothing = Placement::default();
    for _ in 0..3 {
        let ticket = adapter.before_show(&on_screen(XID), &nothing).unwrap();
        assert_eq!(
            adapter.after_show(ticket, &nothing),
            Err(PlaceError::Malformed)
        );
    }
    assert_eq!(adapter.caps(), Caps::NONE);
    assert!(adapter.events().is_none());
    assert_eq!(fake.asked().len(), 3, "off means that nothing more is sent");
}

#[test]
fn events_tell_where_a_window_went_and_that_it_closed() {
    let state = Arc::new(Mutex::new("1".to_owned()));
    let s = state.clone();
    let fake = start(Box::new(move |kind, _| match kind {
        7 => reply(VERSION),
        2 => reply(r#"{"success":true}"#),
        4 => reply(&tree(&[
            Win::x(12, XID).on(&s.lock().unwrap()),
            Win::x(13, OTHER),
        ])),
        _ => success(),
    }));
    let mut adapter = connect(&fake);
    let nothing = Placement::default();
    let ticket = adapter.before_show(&on_screen(XID), &nothing).unwrap();
    let done = adapter.after_show(ticket, &nothing).unwrap();
    assert_eq!(done.facts.workspace, Some(ws("1")));
    let asked = fake.asked().len();

    // Another window's events change nothing and read nothing.
    fake.emit(&event("move", 13, OTHER));
    fake.emit(&event("close", 13, OTHER));
    std::thread::sleep(Duration::from_millis(50));
    assert!(adapter.poll().is_empty());
    assert_eq!(fake.asked().len(), asked);

    *state.lock().unwrap() = "mail".to_owned();
    fake.emit(&event("move", 12, XID));
    let got = changes(&mut adapter);
    assert_eq!(
        got,
        [Change {
            window: done.window,
            what: What::Moved(Facts {
                workspace: Some(ws("mail")),
                floating: Some(false),
                position: None,
                size: None,
                state: None,
            }),
        }]
    );
    fake.emit(&event("close", 12, XID));
    assert_eq!(
        changes(&mut adapter),
        [Change {
            window: done.window,
            what: What::Closed,
        }]
    );
}

fn changes(adapter: &mut I3) -> Vec<Change> {
    let until = std::time::Instant::now() + PATIENT;
    loop {
        let got = adapter.poll();
        if !got.is_empty() {
            return got;
        }
        assert!(std::time::Instant::now() < until, "no change was reported");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn the_socket_may_be_in_the_runtime_folder_or_its_i3_folder_only() {
    let refused = |env: &Env, guard: Guard| {
        I3::connect_within(env, guard, PATIENT).err() == Some((Limit::NoAnswer, None))
    };
    // In `i3/` under the runtime folder: taken.
    let fake = start(i3_world(Vec::new()));
    drop(connect(&fake));
    // The same socket, owned by another user: refused before connecting.
    let before = fake.requests().len();
    let stranger = Guard {
        uid: Guard::current().uid.wrapping_add(1),
    };
    assert!(refused(&i3_env(&fake), stranger));
    assert_eq!(fake.requests().len(), before);
    // Others can enter the runtime folder.
    std::fs::set_permissions(&fake.root, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(refused(&i3_env(&fake), Guard::current()));
    std::fs::set_permissions(&fake.root, std::fs::Permissions::from_mode(0o700)).unwrap();
    // `i3` is a link to a folder of the same user.
    let other = runtime_dir();
    let i3_dir = fake.root.join("i3");
    let moved = fake.root.join("i3-real");
    std::fs::rename(&i3_dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &i3_dir).unwrap();
    assert!(refused(&i3_env(&fake), Guard::current()));
    std::fs::remove_file(&i3_dir).unwrap();
    std::fs::rename(&moved, &i3_dir).unwrap();
    drop(connect(&fake));
    // Paths that are not one of the two places.
    let with = |i3: PathBuf| Env {
        i3: Some(i3),
        ..i3_env(&fake)
    };
    assert!(refused(
        &with(other.join("ipc-socket.777")),
        Guard::current()
    ));
    assert!(refused(
        &with(other.join("i3").join("ipc-socket.777")),
        Guard::current()
    ));
    assert!(refused(
        &with(fake.root.join("i3").join("x").join("ipc-socket.777")),
        Guard::current()
    ));
    assert!(refused(
        &with(
            fake.root
                .join("i3")
                .join("..")
                .join("i3")
                .join("ipc-socket.777")
        ),
        Guard::current()
    ));
    assert!(refused(
        &with(fake.root.join("sway").join("ipc-socket.777")),
        Guard::current()
    ));
    assert!(refused(
        &with(PathBuf::from("i3/ipc-socket.777")),
        Guard::current()
    ));
    assert!(refused(
        &with(PathBuf::from("/tmp/i3-user.abc123/ipc-socket.777")),
        Guard::current()
    ));
    assert!(refused(
        &Env {
            i3: None,
            ..i3_env(&fake)
        },
        Guard::current()
    ));
    let _ = std::fs::remove_dir_all(&other);

    // Directly in the runtime folder: taken too.
    let direct = Fake::start_at(world_direct(), "ipc.sock");
    drop(connect(&direct));
}

fn world_direct() -> Script {
    Box::new(|kind, _| match kind {
        7 => reply(VERSION),
        2 => reply(r#"{"success":true}"#),
        _ => Answer::Silence,
    })
}
