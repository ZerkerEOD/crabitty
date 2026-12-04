//! The which-pane question end to end: a shell without the session
//! variable asks the real daemon, through the real session executable,
//! which pane it runs in. The daemon reads the asker's process id from its
//! local socket and finds the pane in the asker's ancestry (Linux's
//! `/proc`, macOS's process table).
//!
//! Two shells: one the daemon started whose session variables were
//! removed (Linux and macOS), and one this test starts on a
//! pseudoterminal of its own (as a plain window does) and hands to the
//! daemon through the adopt endpoint (Linux only: windows hand their
//! shells over there only). Every process gets the private root's
//! environment (home, the five XDG directories, the daemon's socket) and
//! nothing else.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[macro_use]
mod support;

use std::path::Path;

use support::{Root, quote};

/// Exit statuses (spec 8.4).
const OK: i32 = 0;
const FAILURE: i32 = 1;
const USAGE: i32 = 2;

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

/// The script of one step: the shell waits for the go-ahead, runs a
/// command of the session executable and leaves its exit status in a file
/// (moved into place, so a reader never sees it half written).
fn step(root: &Root, gate: &str, command: &str, said: &str, code: &str) -> String {
    let at = |name: &str| quote(&root.dir.join(name).display().to_string());
    format!(
        "while [ ! -e {gate} ]; do sleep 0.1; done; \
         {bin} {command} 2>{said}; echo $? >{code}.part; mv {code}.part {code}; ",
        gate = at(gate),
        said = at(said),
        code = at(code),
        bin = quote(&root.bin.display().to_string()),
    )
}

/// The two steps both tests take, after the shell is in the session
/// `name`: attaching its own session from inside is refused as recursion,
/// the same attach from outside goes through, `detach` without `-s` is a
/// usage error outside and means the pane's own session inside.
fn check_inside(root: &Root, name: &str) {
    let at = |n: &str| root.dir.join(n);
    std::fs::write(at("go1"), "").expect("the first go-ahead");
    root.wait_until("the attach inside the pane ended", || at("code1").exists());
    let said = read(&at("said1"));
    assert_eq!(read(&at("code1")).trim(), FAILURE.to_string(), "{said}");
    assert!(said.contains("--nested"), "{said}");

    // Outside every pane the same attach goes through.
    let outer = root.client(&["attach", "-t", name], 80, 25);
    outer.attached(name);
    // `detach` without -s outside a pane stays a usage error ...
    assert_eq!(root.ctl(&["detach"]).code, USAGE, "outside a session pane");
    // ... and inside the pane it means this pane's session: the client
    // attached above is sent away.
    std::fs::write(at("go2"), "").expect("the second go-ahead");
    root.wait_until("the detach inside the pane ended", || at("code2").exists());
    assert_eq!(
        read(&at("code2")).trim(),
        OK.to_string(),
        "{}",
        read(&at("said2"))
    );
    assert_eq!(outer.restored(), OK, "a detached client exits 0");
}

/// A pane the daemon started, whose shell removed the session and pane
/// variables before it asks: the daemon still places it.
#[test]
fn a_shell_without_the_session_variable_is_known_to_be_in_its_session() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    let script = format!(
        "unset {} {}; {}{}exec sleep 600",
        crabitty_core::env::session_variable(),
        crabitty_core::env::pane_variable(),
        step(&root, "go1", "client attach -t plain", "said1", "code1"),
        step(&root, "go2", "ctl detach", "said2", "code2"),
    );
    let made = root.ctl(&["new", "-d", "-s", "plain", "--", "/bin/sh", "-c", &script]);
    assert_eq!(made.code, 0, "{made}");
    check_inside(&root, "plain");
}

#[cfg(target_os = "linux")]
mod handed_over {
    use std::os::fd::AsFd as _;

    use crabitty_session_proto::ids::{Instance, PaneId, SessionId, TabId};
    use crabitty_session_proto::intent::SizePolicy;
    use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};
    use crabitty_sessiond::upgrade::adopt::Client;
    use crabitty_sessiond::upgrade::wire::adopt::{PaneStart, Reserve};
    use crabitty_sessiond::upgrade::wire::{LaunchMsg, PaneMsg};
    use crabitty_vt_core::Terminal;
    use crabitty_vt_core::snapshot::SaveOptions;

    use super::support::{self, Root, WAIT};

    const SIZE: (u16, u16) = (80, 24);
    const NAME: &str = "desk";

    /// The engine a window of this root's configuration gives a pane.
    fn engine(root: &Root) -> Terminal {
        let sources = crabitty_config::Sources {
            user: Some(
                root.dir
                    .join("config")
                    .join(crabitty_brand::DIR_NAME)
                    .join("config.toml"),
            ),
            ..crabitty_config::Sources::default()
        };
        let startup = crabitty_core::Startup::load_from(sources, None);
        assert!(startup.load_ok, "{:?}", startup.diagnostics);
        let (_, config, _) = startup.launch_config(&crabitty_core::LaunchOptions::default());
        let mut c = crabitty_core::apply::engine_config(
            &config,
            crabitty_vt_core::Size::new(SIZE.0, SIZE.1),
        );
        c.role = crabitty_vt_core::config::EngineRole::Owner;
        Terminal::new(c)
    }

    /// A window of one tab with one pane, written with the reserved ids.
    fn layout(session: u64, tab: u64, pane: u64) -> LayoutDoc {
        LayoutDoc {
            rev: 1,
            daemon_now_ms: 0,
            session: SessionId(session),
            name: NAME.into(),
            cols: SIZE.0,
            rows: SIZE.1,
            policy: SizePolicy::Smallest,
            tabs: vec![TabDoc {
                id: TabId(tab),
                name: None,
                root: Node::Leaf(PaneId(pane)),
                focused: PaneId(pane),
                zoomed: None,
                history: Vec::new(),
                bell: false,
                activity: false,
                progress: Progress::None,
            }],
            active_tab: TabId(tab),
            tray: Vec::new(),
            panes: vec![PaneFacts {
                pane: PaneId(pane),
                instance: Instance(1),
                profile: None,
                program: "sh".into(),
                integrated: false,
                exited: None,
                command_since_ms: None,
                program_running: None,
                monitor_activity: false,
                monitor_silence_s: 0,
            }],
        }
    }

    /// Starts `script` under `/bin/sh` on a pseudoterminal of this test, in
    /// the root's environment, and hands it to the root's daemon as the only
    /// pane of a session called [`NAME`]. Returns the session's id.
    fn hand_over(root: &Root, script: &str) -> u64 {
        let pty = crabitty_pty::spawn(&crabitty_pty::SpawnOptions {
            command: crabitty_pty::Command {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                login: false,
                cwd: Some(root.dir.join("home")),
                inherit_env: false,
                env: root
                    .env()
                    .into_iter()
                    .map(|(k, v)| (k.into(), Some(v.into())))
                    .collect(),
            },
            size: crabitty_pty::WinSize {
                cols: SIZE.0,
                rows: SIZE.1,
                pixel_width: 0,
                pixel_height: 0,
            },
            conpty: crabitty_pty::ConptySource::Auto,
        })
        .expect("a pseudoterminal");
        let term = engine(root);
        let snapshot = crabitty_session_proto::snapshot::encode(
            &term.save_state(&SaveOptions { history_rows: None }),
            &term.engine_params(),
            &crabitty_session_proto::snapshot::EncodeOptions {
                history_rows: None,
                inline_images: true,
                seq: 0,
                input_ack: 0,
            },
        )
        .expect("a snapshot")
        .bytes;

        let endpoint = crabitty_session_transport::Endpoint {
            path: root.socket.clone(),
        };
        let mut c = Client::connect(
            &crabitty_sessiond::upgrade::adopt_path(&endpoint),
            env!("CARGO_PKG_VERSION"),
            WAIT,
        )
        .expect("the daemon's adopt endpoint");
        let r = c
            .reserve(Reserve {
                name: NAME.into(),
                cols: SIZE.0,
                rows: SIZE.1,
                tabs: 1,
                panes: 1,
                parked: 0,
            })
            .expect("a reservation");
        let pane = r.pane_ids[0];
        c.send_session(
            layout(r.session, r.tab_ids[0], pane),
            vec![PaneStart {
                pane,
                profile: None,
                argv: vec!["/bin/sh".into()],
                cwd: None,
                title: "pane".into(),
            }],
        )
        .expect("the layout is sent");
        let h = pty.control.handover().expect("the pane's descriptors");
        c.send_pane(
            &PaneMsg {
                session: r.session,
                pane,
                size: [SIZE.0, SIZE.1, 0, 0],
                launch: LaunchMsg {
                    program: "sh".into(),
                    ..LaunchMsg::default()
                },
                pid: pty.child.id(),
                live: true,
                exited: None,
                pending_input: Vec::new(),
                snapshot,
            },
            Some((h.master.as_fd(), h.pidfd.as_fd())),
        )
        .expect("the pane is sent");
        let b = c.end().expect("the window is bound");
        assert!(b.not_started.is_empty(), "{b:?}");
        // The daemon runs the shell: the window closes its copies, no signal.
        pty.control.release();
        b.session
    }

    #[test]
    fn a_handed_over_shell_is_known_to_be_in_its_session() {
        needs_tools!();
        let mut root = Root::new("");
        root.start_daemon();
        let script = format!(
            "{}{}exec sleep 600",
            super::step(
                &root,
                "go1",
                &format!("client attach -t {NAME}"),
                "said1",
                "code1"
            ),
            super::step(&root, "go2", "ctl detach", "said2", "code2"),
        );
        let session = hand_over(&root, &script);
        let listed = root.session(NAME).expect("the handed-over session");
        assert_eq!(listed["id"], session, "{listed}");
        // No session variable in that shell, and still the daemon places it.
        super::check_inside(&root, NAME);
    }
}
