//! What WP-DAEMON built and nothing tested end to end (spec 26.3, EXIT
//! row): the real daemon on its private socket with real clients
//! (`session-client`).
//!
//! - OSC 52 clipboard routing (spec 5.8): a write goes to the session's
//!   active client only (the one that sent input last); a read goes to the
//!   active read-write client, whose answer reaches the program encoded by
//!   the engine; with only a read-only client attached a read is offered to
//!   nobody.
//! - Activity markers (spec 5.7, daily-driver 3.5): output in a tab hidden
//!   for longer than the grace marks it; showing the tab clears the mark.
//! - DECCOLM (spec 5.8): a program switching to 132 columns is sized back
//!   to the session's size (a recorded resize), and the client's mirror
//!   still equals the daemon's pane.
//! - The jobs `PaneMeta` from a REAL integrated shell (bash with the
//!   shell integration, through a profile): a background job appears as
//!   running, then as gone once killed (spec 6.4 `PaneMeta`,
//!   background-tasks 7). This is also exit test 1's "shell with a jobs
//!   report" (23.5), which test 1 itself leaves out.
//! - `ConfigFactory::profiles` through `ListProfiles` (spec 10.2): the
//!   configuration's profiles with the default and persistent flags.

mod support;

use std::path::Path;
use std::time::Duration;

use crabitty_core::session::{ClientAnswer, SessionLink};
use crabitty_session_proto::ids::{PaneId, TabId};
use crabitty_session_proto::intent::{Intent, IntentOutcome, Launch};
use crabitty_session_proto::layout::JobStateDoc;
use crabitty_session_proto::msg::{ClientKind, ClipboardKind, ControlMsg, Role};
use crabitty_sessiond::testing::{TestDaemon, TestOptions, eventually, private_root};
use support::{Client, assert_pane_equal};

fn scripted() -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .expect("daemon")
}

fn applied(o: &IntentOutcome) -> bool {
    matches!(o, IntentOutcome::Applied { .. })
}

/// Sends `bytes` as `c`'s input to wire pane `w`.
fn input(c: &Client, w: PaneId, bytes: &[u8]) {
    c.link
        .input_sink(c.core_of(w))
        .expect("an input sink")
        .send(bytes.to_vec());
}

#[test]
fn osc52_writes_go_to_the_active_client_and_reads_to_a_read_write_one() {
    let td = scripted();
    let mut a = Client::attach(&td, ClientKind::Gui, "clip", true, 100, 30, |_| {});
    let p = *td.scripts().started().last().expect("a pane");
    let mut b = Client::attach(&td, ClientKind::Tui, "clip", false, 100, 30, |_| {});

    // B typed last: B is the active client.
    input(&b, p, b"b");
    eventually("B's input reached the program", || {
        td.scripts().written(p).ends_with(b"b")
    });
    // "aGk=" is base64 of "hi".
    td.scripts().output(p, b"\x1b]52;c;aGk=\x07");
    b.wait("B's clipboard write", |c| !c.clip_writes.is_empty());
    let (pane, kind, data) = b.clip_writes[0].clone();
    assert_eq!(
        (pane, kind, data.as_slice()),
        (b.core_of(p), ClipboardKind::Clipboard, &b"hi"[..])
    );
    std::thread::sleep(Duration::from_millis(200));
    a.pump();
    assert!(
        a.clip_writes.is_empty(),
        "the write reached the inactive client too"
    );

    // Now A types: the next write (primary selection) goes to A only.
    input(&a, p, b"a");
    eventually("A's input reached the program", || {
        td.scripts().written(p).ends_with(b"a")
    });
    td.scripts().output(p, b"\x1b]52;p;aG8=\x07");
    a.wait("A's clipboard write", |c| !c.clip_writes.is_empty());
    assert_eq!(a.clip_writes[0].1, ClipboardKind::Primary);
    assert_eq!(a.clip_writes[0].2, b"ho");
    std::thread::sleep(Duration::from_millis(200));
    b.pump();
    assert_eq!(b.clip_writes.len(), 1, "the second write reached B");

    // A read goes to A (active, read-write); its answer reaches the
    // program as the engine's OSC 52 reply.
    td.scripts().output(p, b"\x1b]52;c;?\x07");
    a.wait("A's clipboard read", |c| !c.clip_reads.is_empty());
    let (id, pane, kind) = a.clip_reads[0];
    assert_eq!((pane, kind), (a.core_of(p), ClipboardKind::Clipboard));
    a.link.answer(ClientAnswer::Clipboard {
        id,
        data: Some(b"secret".to_vec()),
    });
    // "c2VjcmV0" is base64 of "secret".
    eventually("the program got the clipboard reply", || {
        td.scripts().written(p).windows(8).any(|w| w == b"c2VjcmV0")
    });
    b.pump();
    assert!(b.clip_reads.is_empty(), "the read reached a second client");
    drop(a);
    drop(b);

    // Only a read-only client: it may receive writes, never a read.
    let mut ro = Client::attach(&td, ClientKind::Gui, "clip", false, 100, 30, |p| {
        p.role = Role::ReadOnly;
    });
    let before = td.scripts().written(p).len();
    td.scripts().output(p, b"\x1b]52;c;?\x07");
    std::thread::sleep(Duration::from_millis(500));
    ro.pump();
    assert!(
        ro.clip_reads.is_empty(),
        "a read-only client was asked for the clipboard"
    );
    // The read was answered at once (refused) without any client.
    let after = td.scripts().written(p);
    assert!(
        !after[before..].windows(8).any(|w| w == b"c2VjcmV0"),
        "an old answer was replayed"
    );
}

#[test]
fn output_in_a_hidden_tab_marks_it_and_showing_it_clears_the_mark() {
    let td = scripted();
    let mut c = Client::attach(&td, ClientKind::Gui, "act", true, 100, 30, |_| {});
    let p1 = *td.scripts().started().last().expect("a pane");
    let tab1 = c.view().layout.active_tab().expect("a tab");
    let o = c.intent(Intent::NewTab(Launch::default()));
    assert!(applied(&o), "{o:?}");
    let tab2 = c.view().layout.active_tab().expect("the new tab");
    assert_ne!(tab1, tab2);
    let marked = |c: &Client| {
        c.view()
            .layout
            .tabs()
            .iter()
            .find(|t| t.id() == tab1)
            .is_some_and(crabitty_core::session_layout::LayoutTab::activity)
    };
    // Within the grace after it was hidden: no mark.
    td.scripts().output(p1, b"early\r\n");
    std::thread::sleep(Duration::from_millis(500));
    c.pump();
    assert!(!marked(&c), "marked within the grace");
    std::thread::sleep(Duration::from_millis(
        crabitty_core::session_layout::ACTIVITY_GRACE_MS,
    ));
    td.scripts().output(p1, b"late\r\n");
    c.wait("the activity mark of the hidden tab", marked);
    // The active tab's own output never marks it.
    let p2 = *td.scripts().started().last().expect("the second pane");
    td.scripts().output(p2, b"here\r\n");
    std::thread::sleep(Duration::from_millis(300));
    c.pump();
    assert!(
        !c.view()
            .layout
            .tabs()
            .iter()
            .find(|t| t.id() == tab2)
            .is_some_and(crabitty_core::session_layout::LayoutTab::activity),
        "the active tab was marked"
    );
    let o = c.intent(Intent::GotoTab { tab: TabId(tab1.0) });
    assert!(applied(&o), "{o:?}");
    c.wait("the mark cleared", |c| !marked(c));
}

#[test]
fn a_program_switching_to_132_columns_is_sized_back() {
    let td = scripted();
    let mut c = Client::attach(&td, ClientKind::Gui, "colm", true, 90, 30, |_| {});
    let p = *td.scripts().started().last().expect("a pane");
    td.scripts().output(p, b"before\r\n");
    assert_pane_equal(&td, &mut c, p, "before DECCOLM");
    let size = support::daemon_state(&td, p).size;
    assert_ne!(size.cols, 132);
    let resizes = td.scripts().sizes(p).len();
    // Mode 40 allows DECCOLM; mode 3 selects 132 columns.
    td.scripts().output(p, b"\x1b[?40h\x1b[?3hafter\r\n");
    eventually("the pane sized back (a recorded resize)", || {
        td.scripts().sizes(p).len() > resizes
    });
    assert_eq!(
        td.scripts().sizes(p).last().copied(),
        Some((size.cols, size.rows)),
        "the PTY was not set back to the session's size"
    );
    assert_eq!(support::daemon_state(&td, p).size, size);
    assert_pane_equal(&td, &mut c, p, "after DECCOLM");
}

fn bash() -> Option<&'static str> {
    ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
}

/// Whether `bash` is 4.4 or later, the oldest the shell integration
/// installs itself in (it needs `PS0`). macOS ships bash 3.2.
fn integrates(bash: &str) -> bool {
    std::process::Command::new(bash)
        .args([
            "-c",
            "(( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4) ))",
        ])
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn a_real_integrated_shell_reports_its_jobs_to_clients() {
    const NAME: &str = "exit_daemon_features (jobs from a real integrated shell)";
    let Some(bash) = bash() else {
        return support::skip(NAME, "no bash");
    };
    if !integrates(bash) {
        return support::skip(
            NAME,
            "bash is older than 4.4, which the shell integration needs",
        );
    }
    let root = private_root().expect("root");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let td = TestDaemon::start_with(TestOptions {
        root: Some(root.clone()),
        config_toml: format!(
            r#"default_profile = "bash"
[profile.bash]
program = "{bash}"
shell_integration = true
env = {{ HOME = "{}", HISTFILE = "/dev/null" }}
"#,
            home.display()
        ),
        ..TestOptions::default()
    })
    .expect("daemon");
    let mut c = Client::attach(&td, ClientKind::Gui, "jobs", true, 100, 30, |_| {});
    let p = c.view().facts[0].1.pane;
    let core = c.core_of(p);
    c.wait("the shell integration", |c| {
        c.view()
            .facts
            .iter()
            .any(|(_, f)| f.pane == p && f.integrated)
    });
    input(&c, p, b"sleep 300 &\r");
    c.wait("a running job in the pane's meta", |c| {
        c.metas.get(&core).is_some_and(|m| {
            m.jobs.iter().any(|j| {
                j.number == 1 && j.state == JobStateDoc::Running && j.command.contains("sleep 300")
            })
        })
    });
    // `wait` reaps it before the next prompt reports the table: without
    // it a loaded machine's prompt can list the job still running (bash
    // has not seen it die yet), and no later prompt comes.
    input(&c, p, b"kill %1; wait\r");
    c.wait("the job gone from the meta", |c| {
        c.metas.get(&core).is_some_and(|m| {
            m.jobs
                .iter()
                .all(|j| j.number != 1 || j.state == JobStateDoc::Done)
        })
    });
    drop(c);
    drop(td);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn list_profiles_names_the_configured_profiles() {
    let td = TestDaemon::start_with(TestOptions {
        config_toml: r#"default_profile = "work"
[profile.work]
program = "/bin/sh"
[profile.keep]
program = "/bin/sh"
persistent = true
"#
        .into(),
        ..TestOptions::default()
    })
    .expect("daemon");
    let (mut conn, _d) = support::connect(&td, ClientKind::Ctl);
    let ControlMsg::Profiles { profiles } =
        conn.control(ControlMsg::ListProfiles).expect("profiles")
    else {
        panic!("not a profile list");
    };
    let find = |n: &str| profiles.iter().find(|p| p.name == n).cloned();
    let work = find("work").expect("work listed");
    let keep = find("keep").expect("keep listed");
    assert!(work.default && !work.persistent, "{work:?}");
    assert!(!keep.default && keep.persistent, "{keep:?}");
    assert_eq!(
        profiles.iter().filter(|p| p.default).count(),
        1,
        "{profiles:?}"
    );
}
