//! Exit test 7 of spec 23.5, `exit_tmux`: the daemon's adoption against a
//! REAL tmux, run only when `tmux -V` reports 3.2 or later; otherwise each
//! test prints why it skipped and passes. tmux is not installed on the
//! development machine or the CI host today, so these tests have NEVER
//! RUN against a real tmux; the CI job that installs the ADR 0107 matrix
//! (3.2a … 3.8) is described in the WP-TMUXI report for the integration
//! owner.
//!
//! Each test starts its own tmux server on a private socket in a temporary
//! directory, with no configuration file (`-f /dev/null`) and `TMUX`
//! removed, and kills that server at the end; the user's tmux is never
//! touched.
//!
//! What they check (spec 23.5 item 7): a tmux session with a split window
//! and zoom is adopted and the layout document matches tmux's own pane
//! sizes; intents become tmux commands with the expected effect; input
//! reaches the pane; detach leaves tmux running, and a second adoption
//! (the reattach) shows the output received since the first. The twelve
//! unverified facts of `tmux/facts.rs` are exercised by these steps (the
//! startup block, `%session-changed`, `%output`, `%layout-change` with
//! zoom, layouts, `refresh-client -C`, `capture-pane` counts, quoting,
//! `send-keys -H`, version and list formats).
//!
//! These tests drive the adoption engine directly. The daemon's
//! `TmuxAdopt` request (an admin request, routed by the actor) is tested
//! against the scripted fake tmux in `tests/tmux_adopt.rs`, not against a
//! real tmux.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::Waker;
use crabitty_core::session_layout::{IdentityIds, SessionLayout};
use crabitty_core::stream::RingConfig;
use crabitty_session_proto::Limits;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_sessiond::panes::PaneHandle;
use crabitty_sessiond::tmux::adopt::{
    AdoptEvent, AdoptOptions, AdoptSink, Adoption, resolve_tmux, spawn_tmux,
};
use crabitty_tmux_cc::TmuxVersion;

/// The tmux on `PATH` when it is 3.2 or later.
fn live_tmux() -> Option<PathBuf> {
    let path = resolve_tmux("tmux", std::env::var_os("PATH").as_deref())?;
    let out = Command::new(&path).arg("-V").output().ok()?;
    let v = String::from_utf8_lossy(&out.stdout);
    let v = TmuxVersion::parse(v.trim().strip_prefix("tmux ")?)?;
    v.supported().then_some(path)
}

macro_rules! need_tmux {
    () => {
        match live_tmux() {
            Some(p) => p,
            None => {
                support::skip(
                    "exit_tmux",
                    "no tmux 3.2 or later on PATH (exit_tmux needs a real tmux; spec 23.5 item 7)",
                );
                return;
            }
        }
    };
}

/// A private tmux server: socket in a temporary directory, no
/// configuration, killed on drop.
struct Server {
    tmux: PathBuf,
    dir: PathBuf,
    sock: PathBuf,
}

impl Server {
    fn start(tmux: &Path, session: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("exit-tmux-{}-{}", std::process::id(), session));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("sock");
        let s = Self {
            tmux: tmux.to_path_buf(),
            dir,
            sock,
        };
        s.run(&[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            session,
            "-x",
            "80",
            "-y",
            "24",
        ]);
        s
    }

    fn run(&self, args: &[&str]) -> String {
        let out = Command::new(&self.tmux)
            .arg("-S")
            .arg(&self.sock)
            .args(args)
            .env_remove("TMUX")
            .env("TMUX_TMPDIR", &self.dir)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// `%id → (width, height)` of the session's panes, from tmux itself.
    fn pane_sizes(&self, session: &str) -> Vec<(u32, u16, u16)> {
        self.run(&[
            "list-panes",
            "-s",
            "-t",
            session,
            "-F",
            "#{pane_id} #{pane_width} #{pane_height}",
        ])
        .lines()
        .filter_map(|l| {
            let mut f = l.split(' ');
            let id = f.next()?.strip_prefix('%')?.parse().ok()?;
            let w = f.next()?.parse().ok()?;
            let h = f.next()?.parse().ok()?;
            Some((id, w, h))
        })
        .collect()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.run(&["kill-server"]);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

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
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if f(&self.0.lock().unwrap()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for {what}: {:?}", self.0.lock().unwrap());
    }

    fn last_doc(&self) -> LayoutDoc {
        self.0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|e| match e {
                AdoptEvent::Layout(d) => Some(d.clone()),
                _ => None,
            })
            .expect("a layout")
    }

    fn handles(&self) -> Vec<(PaneId, PaneHandle)> {
        let ev = self.0.lock().unwrap();
        let gone: Vec<PaneId> = ev
            .iter()
            .filter_map(|e| match e {
                AdoptEvent::PaneGone { pane } => Some(*pane),
                _ => None,
            })
            .collect();
        ev.iter()
            .filter_map(|e| match e {
                AdoptEvent::PaneAdded { pane, handle } if !gone.contains(pane) => {
                    Some((*pane, handle.clone()))
                }
                _ => None,
            })
            .collect()
    }
}

fn adopt(server: &Server, session: &str) -> (Arc<Sink>, Adoption) {
    let io = spawn_tmux(&server.tmux, Some(&server.sock)).unwrap();
    let sink = Arc::new(Sink::default());
    let a = Adoption::start(
        AdoptOptions {
            tmux_session: session.into(),
            session: SessionId(1),
            pause_after_s: 5,
            engine: crabitty_vt_core::Config::default(),
            ring: RingConfig { bytes: 1 << 20 },
            size: None,
        },
        io,
        sink.clone(),
    )
    .unwrap();
    sink.wait("the adoption", |e| {
        e.iter().any(|x| matches!(x, AdoptEvent::Ready))
    });
    (sink, a)
}

fn text(h: &PaneHandle) -> String {
    let p = h.pane();
    let t = p.lock();
    String::from_utf8_lossy(&crabitty_core::restore::styled_rows(&t, 500)).into_owned()
}

fn wait_text(h: &PaneHandle, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !text(h).contains(needle) {
        assert!(
            Instant::now() < deadline,
            "never saw {needle:?}: {:?}",
            text(h)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Our pane sizes (from the document's tree) against tmux's own.
fn assert_sizes_match(doc: &LayoutDoc, a: &Adoption, tmux: &[(u32, u16, u16)]) {
    doc.validate(&Limits::default()).unwrap();
    let layout = SessionLayout::from_doc(doc, &mut IdentityIds).unwrap();
    let active = doc.active_tab;
    let tab = layout.tab(crabitty_core::layout::TabId(active.0)).unwrap();
    let ours = layout.pane_sizes(doc.cols, doc.rows);
    for (id, w, h) in tmux {
        let Some(p) = a.pane_of_tmux(*id) else {
            panic!("tmux pane %{id} is not shown")
        };
        if !tab
            .tree()
            .panes()
            .contains(&crabitty_core::layout::PaneId(p.0))
        {
            continue;
        }
        let size = ours
            .iter()
            .find(|(x, _)| x.0 == p.0)
            .map(|(_, s)| *s)
            .unwrap();
        assert_eq!(size, (*w, *h), "pane %{id}");
    }
}

#[test]
fn exit_tmux_adopts_a_split_and_zoomed_window() {
    let tmux = need_tmux!();
    let s = Server::start(&tmux, "work");
    s.run(&["split-window", "-h", "-t", "work"]);
    s.run(&["split-window", "-v", "-t", "work"]);
    let (sink, a) = adopt(&s, "work");
    let doc = sink.last_doc();
    assert_eq!(doc.name, "tmux:work");
    assert_eq!(doc.tabs.len(), 1);
    assert_eq!(doc.panes.len(), 3);
    assert_sizes_match(&doc, &a, &s.pane_sizes("work"));
    // Zoom from tmux's side: the document follows.
    s.run(&["resize-pane", "-Z", "-t", "work"]);
    sink.wait("the zoom", |e| {
        e.iter()
            .any(|x| matches!(x, AdoptEvent::Layout(d) if d.tabs[0].zoomed.is_some()))
    });
    // And back through an intent.
    let tab = sink.last_doc().tabs[0].id;
    let _ = a.intent(1, Intent::ToggleZoom { tab });
    sink.wait("the unzoom", |e| {
        e.iter().any(|x| {
            matches!(
                x,
                AdoptEvent::IntentDone {
                    id: 1,
                    outcome: IntentOutcome::Applied { .. }
                }
            )
        }) && matches!(e.iter().rev().find(|x| matches!(x, AdoptEvent::Layout(_))), Some(AdoptEvent::Layout(d)) if d.tabs[0].zoomed.is_none())
    });
    a.detach();
}

#[test]
fn exit_tmux_intents_become_tmux_commands() {
    let tmux = need_tmux!();
    let s = Server::start(&tmux, "intents");
    let (sink, a) = adopt(&s, "intents");
    let doc = sink.last_doc();
    let pane = doc.tabs[0].focused;
    let _ = a.intent(
        1,
        Intent::Split {
            pane,
            axis: Axis::Horizontal,
            launch: Launch::default(),
        },
    );
    sink.wait("the split", |e| {
        e.iter()
            .filter(|x| matches!(x, AdoptEvent::PaneAdded { .. }))
            .count()
            == 2
    });
    assert_eq!(s.pane_sizes("intents").len(), 2);
    assert_sizes_match(&sink.last_doc(), &a, &s.pane_sizes("intents"));
    let _ = a.intent(2, Intent::NewTab(Launch::default()));
    sink.wait("the new window", |e| {
        e.iter()
            .any(|x| matches!(x, AdoptEvent::Layout(d) if d.tabs.len() == 2))
    });
    let tab = sink.last_doc().tabs[1].id;
    let _ = a.intent(
        3,
        Intent::RenameTab {
            tab,
            name: Some("logs here".into()),
        },
    );
    sink.wait("the rename", |e| {
        e.iter().any(|x| {
            matches!(x, AdoptEvent::Layout(d) if d.tabs.iter().any(|t| t.name.as_deref() == Some("logs here")))
        })
    });
    assert!(
        s.run(&["list-windows", "-t", "intents", "-F", "#{window_name}"])
            .lines()
            .any(|l| l == "logs here")
    );
    let _ = a.intent(
        4,
        Intent::CloseTab {
            tab,
            confirmed: true,
        },
    );
    sink.wait("the close", |e| {
        e.iter()
            .any(|x| matches!(x, AdoptEvent::Layout(d) if d.tabs.len() == 1))
    });
    a.detach();
}

#[test]
fn exit_tmux_detach_and_reattach_keep_the_output() {
    let tmux = need_tmux!();
    let s = Server::start(&tmux, "keep");
    let (sink, a) = adopt(&s, "keep");
    let (_, h) = sink.handles().remove(0);
    h.write(b"echo exit-tmux-marker-$((6*7))\r".to_vec());
    wait_text(&h, "exit-tmux-marker-42");
    a.detach();
    sink.wait("the detach", |e| {
        e.iter().any(|x| matches!(x, AdoptEvent::Ended { .. }))
    });
    // tmux keeps running; a second adoption shows what the first saw.
    assert!(
        s.run(&["list-sessions", "-F", "#{session_name}"])
            .lines()
            .any(|l| l == "keep")
    );
    let (sink2, a2) = adopt(&s, "keep");
    let (_, h2) = sink2.handles().remove(0);
    wait_text(&h2, "exit-tmux-marker-42");
    a2.detach();
}

#[test]
fn exit_tmux_queries_are_answered_by_tmux_not_by_us() {
    let tmux = need_tmux!();
    let s = Server::start(&tmux, "queries");
    let (sink, a) = adopt(&s, "queries");
    let (_, h) = sink.handles().remove(0);
    // A program asking for device attributes gets tmux's answer; ours
    // would arrive as a second answer typed into the shell.
    h.write(b"printf '\\033[c'; sleep 0.5; echo queries-done\r".to_vec());
    wait_text(&h, "queries-done");
    let shown = text(&h);
    assert!(
        shown.matches("62;").count() + shown.matches("?1;2c").count() <= 1,
        "{shown:?}"
    );
    a.detach();
}
