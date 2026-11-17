//! The daemon's adoption against the scripted fake over in-process pipes:
//! panes are daemon panes fed from `%output`, input goes out as
//! `send-keys -H`, a pane's queries never become input (threat model
//! checklist 21), intents map to commands, and the end of tmux ends the
//! adoption. No real tmux ran (none is installed here).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_core::Waker;
use hermitty_core::env::SessionEnv;
use hermitty_core::stream::RingConfig;
use hermitty_session_proto::ids::{PaneId, SessionId};
use hermitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};

use super::adopt::{
    AdoptEvent, AdoptOptions, AdoptSink, Adoption, TmuxIo, adopt_targets, hook_env_lines,
    resolve_tmux, tmux_args, tmux_pane_from_env, unique_session_name,
};
use super::fake::{FakeConn, FakeTmux};
use crate::panes::PaneHandle;

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

#[derive(Default)]
struct Sink(Mutex<Vec<AdoptEvent>>);

impl AdoptSink for Sink {
    fn event(&self, _: SessionId, e: AdoptEvent) {
        self.0.lock().unwrap().push(e);
    }
    fn waker(&self, _: PaneId) -> Arc<dyn Waker> {
        Arc::new(NoWake)
    }
}

impl Sink {
    fn wait(&self, what: &str, f: impl Fn(&[AdoptEvent]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if f(&self.0.lock().unwrap()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for {what}: {:?}", self.0.lock().unwrap());
    }

    fn handles(&self) -> Vec<(PaneId, PaneHandle)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                AdoptEvent::PaneAdded { pane, handle } => Some((*pane, handle.clone())),
                _ => None,
            })
            .collect()
    }
}

fn text(h: &PaneHandle) -> String {
    let p = h.pane();
    let t = p.lock();
    String::from_utf8_lossy(&hermitty_core::restore::styled_rows(&t, 200)).into_owned()
}

fn wait_text(h: &PaneHandle, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if text(h).contains(needle) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("pane never showed {needle:?}: {:?}", text(h));
}

fn start() -> (FakeConn, Arc<Sink>, Adoption, u32) {
    let mut t = FakeTmux::new();
    let _ = t.add_session("other", 80, 24);
    let (_, _, p) = t.add_session("work", 80, 24);
    t.panes.get_mut(&p).unwrap().lines = vec!["hello from tmux".into()];
    t.panes.get_mut(&p).unwrap().pid = Some(4242);
    // `tmux -C attach` without -t attaches to some session; the engine
    // then switches to the named one by id.
    t.attach(None);
    let conn = FakeConn::new(t);
    let (r, w) = conn.ends();
    let c2 = conn.clone();
    let io = TmuxIo {
        reader: Box::new(r),
        writer: Box::new(w),
        stop: Box::new(move || c2.close()),
    };
    let sink = Arc::new(Sink::default());
    let a = Adoption::start(
        AdoptOptions {
            tmux_session: "work".into(),
            session: SessionId(42),
            pause_after_s: 5,
            engine: hermitty_vt_core::Config::default(),
            ring: RingConfig { bytes: 1 << 20 },
            size: None,
        },
        io,
        sink.clone(),
    )
    .unwrap();
    sink.wait("ready", |e| {
        e.iter().any(|x| matches!(x, AdoptEvent::Ready))
    });
    (conn, sink, a, p)
}

#[test]
fn adopted_panes_show_the_capture_then_live_output() {
    let (conn, sink, a, p) = start();
    assert_eq!(a.name().as_deref(), Some("tmux:work"));
    let hs = sink.handles();
    assert_eq!(hs.len(), 1);
    let (pane, h) = &hs[0];
    assert_eq!(a.pane_of_tmux(p), Some(*pane));
    wait_text(h, "hello from tmux");
    conn.with(|t| t.print(p, b"\r\nlive \x1b[32mgreen\x1b[0m"));
    wait_text(h, "live ");
    // The document arrived after the pane, with the session's id.
    let ev = sink.0.lock().unwrap();
    let added = ev
        .iter()
        .position(|x| matches!(x, AdoptEvent::PaneAdded { .. }));
    let layout = ev.iter().position(|x| matches!(x, AdoptEvent::Layout(_)));
    assert!(added < layout);
    let Some(AdoptEvent::Layout(d)) = layout.map(|i| &ev[i]) else {
        panic!()
    };
    assert_eq!(d.session, SessionId(42));
    assert_eq!(d.name, "tmux:work");
}

#[test]
fn an_adopted_pane_carries_its_tmux_process_id() {
    // `pane_pid` from the pane listing, so hooks from the pane can be
    // verified by process ancestry (spec 16.3, 17.6).
    let (_conn, sink, _a, _p) = start();
    let hs = sink.handles();
    let (_, h) = &hs[0];
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.pid().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(h.pid(), Some(4242));
    assert_eq!(h.pane().process_id(), Some(4242));
}

#[test]
fn client_input_goes_out_as_hex_and_queries_never_do() {
    let (conn, sink, _a, p) = start();
    let (_, h) = sink.handles().remove(0);
    // Input as the connection reader delivers it.
    h.write(b"ls -l\r".to_vec());
    assert!(conn.wait_for(Duration::from_secs(10), |t| {
        t.keys.iter().any(|k| k.1 == b"ls -l\r")
    }));
    // A pane printing queries (device attributes, cursor position, OSC 52
    // read, window report) must not make our engine answer into tmux:
    // tmux answers its programs itself (engine role Mirror).
    conn.with(|t| {
        t.keys.clear();
        t.print(p, b"\x1b[c\x1b[6n\x1b]52;c;?\x07\x1b[18t\x1b[>q");
        t.print(p, b"after");
    });
    wait_text(&h, "after");
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        conn.with(|t| t.keys.is_empty()),
        "{:?}",
        conn.with(|t| t.keys.clone())
    );
}

#[test]
fn intents_split_the_tmux_window_and_add_a_pane() {
    let (conn, sink, a, _) = start();
    let (pane, _) = sink.handles().remove(0);
    let _ = a.intent(
        9,
        Intent::Split {
            pane,
            axis: Axis::Horizontal,
            launch: Launch::default(),
        },
    );
    sink.wait("the split", |e| {
        e.iter().any(|x| {
            matches!(
                x,
                AdoptEvent::IntentDone {
                    id: 9,
                    outcome: IntentOutcome::Applied { .. }
                }
            )
        }) && e
            .iter()
            .filter(|x| matches!(x, AdoptEvent::PaneAdded { .. }))
            .count()
            == 2
    });
    assert!(conn.with(|t| {
        t.received
            .iter()
            .any(|l| l.starts_with("split-window -t '%") && l.ends_with(" -h"))
    }));
    // The first pane was resized to its half (tmux decides sizes).
    let hs = sink.handles();
    assert_eq!(hs[0].1.size(), (40, 24));
    assert_eq!(hs[1].1.size(), (39, 24));
    // An unsupported intent: refused with the reason, nothing sent. The
    // split's last follow-up (the new pane's capture) is sent after its
    // `PaneAdded`; it must be in before counting.
    assert!(conn.wait_for(Duration::from_secs(10), |t| {
        t.received
            .iter()
            .filter(|l| l.starts_with("capture-pane "))
            .count()
            == 2
    }));
    let before = conn.with(|t| t.received.len());
    let _ = a.intent(10, Intent::ToggleTraySeen);
    sink.wait("the refusal", |e| {
        e.iter().any(|x| {
            matches!(
                x,
                AdoptEvent::IntentDone {
                    id: 10,
                    outcome: IntentOutcome::Failed(_)
                }
            )
        })
    });
    assert_eq!(conn.with(|t| t.received.len()), before);
}

#[test]
fn the_end_of_tmux_ends_the_adoption() {
    let (conn, sink, _a, _) = start();
    conn.with(|t| t.exit(Some("server exited")));
    sink.wait("the end", |e| {
        e.iter()
            .any(|x| matches!(x, AdoptEvent::Ended { reason } if reason == "server exited"))
    });
}

#[test]
fn a_closed_pipe_ends_the_adoption() {
    let (conn, sink, _a, _) = start();
    conn.close();
    sink.wait("the end", |e| {
        e.iter().any(|x| matches!(x, AdoptEvent::Ended { .. }))
    });
}

#[test]
fn detaching_ends_the_adoption_and_leaves_tmux_running() {
    let (conn, sink, a, _) = start();
    a.detach();
    sink.wait("the end", |e| {
        e.iter()
            .any(|x| matches!(x, AdoptEvent::Ended { reason } if reason == "detached"))
    });
    assert!(conn.with(|t| t.received.iter().any(|l| l == "detach-client")));
    assert!(!conn.with(|t| t.received.iter().any(|l| l.starts_with("kill"))));
}

#[test]
fn a_session_that_does_not_exist_ends_at_once() {
    let mut t = FakeTmux::new();
    let _ = t.add_session("main", 80, 24);
    t.attach(None);
    let conn = FakeConn::new(t);
    let (r, w) = conn.ends();
    let c2 = conn.clone();
    let sink = Arc::new(Sink::default());
    let _a = Adoption::start(
        AdoptOptions {
            tmux_session: "missing".into(),
            session: SessionId(1),
            pause_after_s: 5,
            engine: hermitty_vt_core::Config::default(),
            ring: RingConfig { bytes: 1 << 16 },
            size: Some((100, 30)),
        },
        TmuxIo {
            reader: Box::new(r),
            writer: Box::new(w),
            stop: Box::new(move || c2.close()),
        },
        sink.clone(),
    )
    .unwrap();
    sink.wait("the end", |e| {
        e.iter().any(
            |x| matches!(x, AdoptEvent::Ended { reason } if reason.contains("no tmux session")),
        )
    });
}

#[test]
fn settings_come_from_the_configuration() {
    let t = hermitty_config::remote::Tmux {
        path: "definitely-not-a-tmux-binary".into(),
        adopt: vec!["*".into()],
        ..hermitty_config::remote::Tmux::default()
    };
    let s = super::adopt::TmuxSettings::from_config(&t, None);
    assert_eq!(s.path, None);
    assert_eq!(s.pause_after_s, 5);
    assert_eq!(s.adopt, ["*"]);
    assert!(s.open().unwrap_err().contains("not found"));
    assert!(s.list_sessions().is_err());
    // A spawner replaces the process (tests).
    let s = super::adopt::TmuxSettings {
        spawn: Some(Arc::new(|| Err("fake".into()))),
        ..s
    };
    assert_eq!(s.open().unwrap_err(), "fake");
}

#[test]
fn session_names_are_parsed_strictly() {
    let out = b"main\nmy work\r\n\nx\x1by\n".to_vec();
    let mut long = out.clone();
    long.extend(std::iter::repeat_n(b'a', 65));
    assert_eq!(
        super::adopt::parse_session_names(&long),
        vec!["main".to_owned(), "my work".to_owned()]
    );
}

#[test]
fn adopt_targets_follow_the_configuration() {
    let existing: Vec<String> = ["a", "b", "c"].iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(adopt_targets(&["*".into()], &existing), existing);
    assert_eq!(
        adopt_targets(&["c".into(), "x".into(), "a".into(), "c".into()], &existing),
        vec!["c".to_owned(), "a".to_owned()]
    );
    assert!(adopt_targets(&[], &existing).is_empty());
}

#[test]
fn adopted_session_names_are_unique_and_valid() {
    let taken = ["tmux:w", "tmux:w-2"];
    let n = unique_session_name("w", &|n| taken.contains(&n));
    assert_eq!(n, "tmux:w-3");
    let long = "x".repeat(64);
    let n = unique_session_name(&long, &|n| n == format!("tmux:{long}"));
    assert!(hermitty_session_proto::text::is_session_name(&n), "{n}");
    assert!(n.ends_with("-2"));
}

#[test]
fn the_tmux_command_line_carries_no_session_name() {
    assert_eq!(tmux_args(None), vec!["-C", "attach"]);
    let sock = std::path::Path::new("/tmp/x y/sock");
    assert_eq!(
        tmux_args(Some(sock)),
        vec!["-S", "/tmp/x y/sock", "-C", "attach"]
    );
}

#[test]
fn tmux_is_resolved_to_an_absolute_file() {
    let dir = std::env::temp_dir().join(format!("tmuxi-resolve-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("tmux");
    std::fs::write(&bin, b"").unwrap();
    let path = std::env::join_paths([dir.clone()]).unwrap();
    assert_eq!(resolve_tmux("tmux", Some(&path)), Some(bin.clone()));
    assert_eq!(resolve_tmux(bin.to_str().unwrap(), None), Some(bin.clone()));
    assert_eq!(resolve_tmux("bin/tmux", Some(&path)), None);
    assert_eq!(resolve_tmux("", Some(&path)), None);
    assert_eq!(resolve_tmux("nope", Some(&path)), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hook_env_quotes_its_values() {
    let env = SessionEnv {
        socket: "/run/user/1000/x'; rm -rf ~; '/sock".into(),
        session: 5,
        epoch: 9,
    };
    let out = hook_env_lines(&env, PaneId(77));
    let s = hermitty_core::env::session_variable();
    let p = hermitty_core::env::pane_variable();
    assert_eq!(
        out,
        format!(
            "{s}='/run/user/1000/x'\\''; rm -rf ~; '\\''/sock,5,9'; export {s}\n{p}='77'; export {p}\n"
        )
    );
    assert_eq!(tmux_pane_from_env("%12"), Some(12));
    for bad in ["12", "%", "%-1", "%1x", "%99999999999", ""] {
        assert_eq!(tmux_pane_from_env(bad), None, "{bad}");
    }
}
