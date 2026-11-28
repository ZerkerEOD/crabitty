//! The host thread's part of views (spec 25): a host with one plugin whose
//! instance runs on a worker queue the test reads, and whose reports the
//! test makes.

use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::events::CommandLog;
use crabitty_core::layout::WindowId;
use crabitty_core::plugins::{Invocation, PluginRequest};
use crabitty_core::views::{Hits, ViewAnswer, ViewRequest, ViewStart};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};
use crabitty_plugin_package::store::Layout;

use super::{INVALIDATE_PER_SECOND, MAX_OUT, MAX_WAITING};
use crate::activation::Failure;
use crate::env::{HostEnv, HostServices, PluginShared, RequestQueue, lock};
use crate::hostloop::{HostLoop, HostMsg, LoopConfig, SlotState};
use crate::runtime::Limits;
use crate::view_calls::ViewMsg;
use crate::worker::{self, Call, WorkerEvent, WorkerMsg};

const ID: &str = "dev.example.views";
const VIEW: &str = "history";
/// The instance that runs.
const CURRENT: u64 = 3;
/// An instance before it.
const OLD: u64 = 1;

fn manifest_text(version: &str) -> String {
    format!(
        "manifest = 1\nid = \"{ID}\"\nname = \"Views\"\nversion = \"{version}\"\n\
         api = \"1.0.0-draft.1\"\nkind = \"component\"\ncapabilities = [\"ui.view\"]\n\
         activation = [\"onView:{VIEW}\"]\n\
         [entry]\ncomponent = \"x.wasm\"\n\
         [[views]]\nid = \"{VIEW}\"\ntitle = \"Command History\"\n"
    )
}

fn entry(version: &str) -> IndexEntry {
    IndexEntry {
        manifest: crabitty_plugin_api::Manifest::parse(manifest_text(version).as_bytes()).unwrap(),
        trust: TrustLevel::Bundled,
        enabled: true,
        dir: "/nonexistent/plugin".into(),
        manifest_stamp: FileStamp::default(),
        entry_sha256: [0; 32],
        palette: Vec::new(),
        profiles: Vec::new(),
    }
}

/// A host with plugin [`ID`] running as instance [`CURRENT`] on a worker
/// queue the test reads.
fn host() -> (HostLoop, Receiver<WorkerMsg>) {
    let (tx, _rx) = std::sync::mpsc::channel();
    let dir = std::env::temp_dir().join(format!(
        "plugin-views-test-{}-nonexistent",
        std::process::id()
    ));
    let env = HostEnv::new(
        Arc::new(RequestQueue::default()),
        Arc::new(crabitty_core::plugins::NoPanes),
        HostServices::default(),
        tx,
        Layout {
            data: dir.join("d"),
            state: dir.join("s"),
            cache: dir.join("c"),
            config: dir.join("cfg"),
            bundled: None,
        },
    );
    let mut h = HostLoop::new(LoopConfig {
        env: Arc::new(env),
        config: crabitty_config::model::Plugins::default(),
        commands: Arc::new(CommandLog::new()),
        contributions: Arc::default(),
        logs: Arc::default(),
        published: Arc::default(),
    });
    h.add_entry(entry("1.0.0"));
    h.check_availability();
    let i = h.slot_idx(ID).unwrap();
    let env = h.env.clone();
    let s = &mut h.slots[i];
    let sh = Arc::new(PluginShared::new(
        s.manifest.clone(),
        TrustLevel::Bundled,
        s.grants.clone(),
        s.log.clone(),
        Limits::default(),
        CURRENT,
        env,
    ));
    let (wtx, wrx) = worker::channel();
    s.generation = CURRENT;
    s.shared = Some(sh);
    s.worker = Some(wtx);
    s.state = SlotState::Active;
    (h, wrx)
}

fn take(h: &HostLoop) -> Vec<PluginRequest> {
    h.env.requests.take()
}

fn search(q: &str) -> ViewRequest {
    ViewRequest::Search {
        query: q.into(),
        next: None,
        max: 50,
    }
}

fn ask(h: &mut HostLoop, id: u64, request: ViewRequest) {
    h.handle(HostMsg::View(ViewMsg::Request {
        plugin: ID.into(),
        view: VIEW.into(),
        id,
        request,
    }));
}

fn open(generation: u64) -> HostMsg {
    HostMsg::View(ViewMsg::Open {
        plugin: ID.into(),
        generation,
        view: VIEW.into(),
        window: Some(5),
        start: ViewStart::Search("make".into()),
    })
}

/// The ids of the view calls the worker got.
fn sent(w: &Receiver<WorkerMsg>) -> Vec<u64> {
    let mut ids = Vec::new();
    while let Ok(m) = w.try_recv() {
        if let WorkerMsg::Call(Call::View { id, view, .. }) = m {
            assert_eq!(view, VIEW);
            ids.push(id);
        }
    }
    ids
}

/// The answers filed for the UI thread: (id, error sentence or "ok").
fn answers(rs: &[PluginRequest]) -> Vec<(u64, String)> {
    rs.iter()
        .filter_map(|r| match r {
            PluginRequest::ViewAnswer {
                plugin,
                view,
                id,
                answer,
            } => {
                assert_eq!((plugin.as_str(), view.as_str()), (ID, VIEW));
                let e = match answer {
                    ViewAnswer::Hits(r) => r.as_ref().err(),
                    ViewAnswer::Page(r) => r.as_ref().err(),
                    ViewAnswer::Details(r) => r.as_ref().err(),
                    ViewAnswer::Done(r) => r.as_ref().err(),
                };
                Some((*id, e.cloned().unwrap_or_else(|| "ok".into())))
            }
            _ => None,
        })
        .collect()
}

fn answered(h: &mut HostLoop, generation: u64, id: u64, answer: Option<ViewAnswer>) {
    h.handle(HostMsg::Worker {
        plugin: ID.into(),
        generation,
        event: WorkerEvent::View { id, answer },
    });
}

fn hits(note: &str) -> ViewAnswer {
    ViewAnswer::Hits(Ok(Hits {
        note: Some(note.into()),
        ..Hits::default()
    }))
}

#[test]
fn open_view_reaches_the_core_with_the_declared_title() {
    let (mut h, _w) = host();
    h.handle(open(OLD));
    assert!(take(&h).is_empty(), "an old instance opens nothing");
    h.handle(open(CURRENT));
    assert_eq!(
        take(&h),
        [PluginRequest::OpenView {
            plugin: ID.into(),
            view: VIEW.into(),
            title: "Command History".into(),
            window: Some(WindowId(5)),
            start: ViewStart::Search("make".into()),
        }]
    );
    assert!(h.views.pins(ID), "an open view keeps the plugin loaded");
    h.handle(HostMsg::View(ViewMsg::Close {
        plugin: ID.into(),
        generation: CURRENT,
        view: VIEW.into(),
    }));
    assert_eq!(
        take(&h),
        [PluginRequest::CloseView {
            plugin: ID.into(),
            view: VIEW.into(),
        }]
    );
    assert!(!h.views.pins(ID));
}

#[test]
fn invalidate_is_joined_not_dropped() {
    let (mut h, _w) = host();
    let t0 = Instant::now() + Duration::from_secs(5);
    let calls = [
        Some("a"),
        Some("a"),
        None,
        Some("a"),
        Some("a"),
        Some("b"),
        Some("a"),
    ];
    for s in calls {
        h.view_invalidate(ID, VIEW.into(), s.map(str::to_owned), t0);
    }
    let sources = |rs: Vec<PluginRequest>| -> Vec<Option<String>> {
        rs.into_iter()
            .filter_map(|r| match r {
                PluginRequest::InvalidateView { source, .. } => Some(source),
                _ => None,
            })
            .collect()
    };
    // A burst of the bucket's size passes at once.
    assert_eq!(
        sources(take(&h)),
        [Some("a".into()), Some("a".into()), None, Some("a".into())]
    );
    assert_eq!(INVALIDATE_PER_SECOND, 4);
    // The rest are one call, due when a token is.
    let due = h.views.next_due().expect("a joined call waits");
    assert!(
        due > t0 && due <= t0 + Duration::from_millis(250),
        "{:?}",
        due - t0
    );
    h.views_tick(due - Duration::from_millis(1));
    assert!(take(&h).is_empty());
    h.views_tick(due);
    // `a` and `b` joined are everything.
    assert_eq!(sources(take(&h)), [None]);
    assert_eq!(h.views.next_due(), None);
    // The same source joined stays that source.
    let t1 = due + Duration::from_millis(1);
    h.view_invalidate(ID, VIEW.into(), Some("c".into()), t1);
    h.view_invalidate(ID, VIEW.into(), Some("c".into()), t1);
    assert!(take(&h).is_empty());
    h.views_tick(t1 + Duration::from_secs(1));
    assert_eq!(sources(take(&h)), [Some("c".into())]);
}

#[test]
fn at_most_four_requests_are_out() {
    let (mut h, w) = host();
    for id in 1..=6 {
        ask(&mut h, id, search(&id.to_string()));
    }
    assert_eq!(MAX_OUT, 4);
    assert_eq!(sent(&w), [1, 2, 3, 4]);
    assert_eq!(h.slots[h.slot_idx(ID).unwrap()].busy, 4);
    // An answer goes to the window as it is, and the fifth goes out.
    answered(&mut h, CURRENT, 2, Some(hits("two")));
    let rs = take(&h);
    assert_eq!(
        rs,
        [PluginRequest::ViewAnswer {
            plugin: ID.into(),
            view: VIEW.into(),
            id: 2,
            answer: hits("two"),
        }]
    );
    assert_eq!(sent(&w), [5]);
    // An answer of an old instance counts for nothing.
    answered(&mut h, OLD, 1, Some(hits("old")));
    assert!(take(&h).is_empty());
    assert!(sent(&w).is_empty());

    // Beyond the waiting queue, the oldest waiting search is dropped
    // with an answer; a details request is never the one dropped first.
    ask(
        &mut h,
        100,
        ViewRequest::Details {
            source: "s".into(),
            block: "b".into(),
        },
    );
    for id in 101..(99 + MAX_WAITING as u64) {
        ask(&mut h, id, search("x"));
    }
    // Waiting: 6, 100 and 101..=114 (16).
    assert!(take(&h).is_empty());
    ask(&mut h, 200, search("y"));
    assert_eq!(
        answers(&take(&h)),
        [(6, "Too many requests are waiting for Views.".to_owned())]
    );
    assert!(sent(&w).is_empty(), "still four out");
}

#[test]
fn an_answer_of_a_replaced_instance_is_dropped() {
    let (mut h, w) = host();
    h.handle(open(CURRENT));
    ask(&mut h, 7, search("q"));
    for id in 8..=12 {
        ask(&mut h, id, search("q"));
    }
    assert_eq!(sent(&w), [7, 8, 9, 10]);
    take(&h);
    // New files while it runs: the instance is told to stop, its view
    // closes, its requests out fail at once, the rest wait.
    h.reconcile(ManifestIndex {
        api_version: crabitty_plugin_api::API_VERSION.into(),
        entries: vec![entry("1.1.0")],
    });
    let rs = take(&h);
    assert!(rs.contains(&PluginRequest::CloseView {
        plugin: ID.into(),
        view: VIEW.into(),
    }));
    let restarted = "Views was restarted before it answered.".to_owned();
    assert_eq!(
        answers(&rs),
        [
            (7, restarted.clone()),
            (8, restarted.clone()),
            (9, restarted.clone()),
            (10, restarted)
        ]
    );
    // The old instance's answer, late, reaches nobody.
    answered(&mut h, CURRENT, 7, Some(hits("late")));
    assert!(answers(&take(&h)).is_empty());
    assert!(h.views.pins(ID), "11 and 12 wait for the next instance");
}

#[test]
fn a_stopped_plugin_closes_its_views() {
    let (mut h, w) = host();
    h.handle(open(CURRENT));
    ask(&mut h, 1, search("q"));
    assert_eq!(sent(&w), [1]);
    take(&h);
    h.handle(HostMsg::Worker {
        plugin: ID.into(),
        generation: CURRENT,
        event: WorkerEvent::Stopped(None),
    });
    let rs = take(&h);
    assert!(rs.contains(&PluginRequest::CloseView {
        plugin: ID.into(),
        view: VIEW.into(),
    }));
    assert_eq!(
        answers(&rs),
        [(1, "Views stopped before it answered.".to_owned())]
    );
    assert!(!h.views.pins(ID));

    // A call that runs out of time ends the instance: its requests say so.
    let (mut h, w) = host();
    ask(&mut h, 2, search("q"));
    assert_eq!(sent(&w), [2]);
    h.handle(HostMsg::Worker {
        plugin: ID.into(),
        generation: CURRENT,
        event: WorkerEvent::Failed(Failure::Timeout {
            export: "search".into(),
        }),
    });
    assert_eq!(
        answers(&take(&h)),
        [(2, "Views took too long to answer.".to_owned())]
    );
}

#[test]
fn requests_a_plugin_cannot_take_are_answered_at_once() {
    let (mut h, w) = host();
    h.handle(HostMsg::View(ViewMsg::Request {
        plugin: ID.into(),
        view: "nope".into(),
        id: 1,
        request: search("q"),
    }));
    h.handle(HostMsg::View(ViewMsg::Request {
        plugin: "dev.example.none".into(),
        view: VIEW.into(),
        id: 2,
        request: search("q"),
    }));
    let rs = take(&h);
    let errs: Vec<String> = rs
        .iter()
        .filter_map(|r| match r {
            PluginRequest::ViewAnswer {
                answer: ViewAnswer::Hits(Err(e)),
                ..
            } => Some(e.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        errs,
        [
            "Views has no view \"nope\".",
            "No plugin dev.example.none is installed."
        ]
    );
    // `Closed` is never answered.
    ask(&mut h, 3, ViewRequest::Closed);
    assert_eq!(sent(&w), [3]);
    answered(&mut h, CURRENT, 3, None);
    assert!(take(&h).is_empty());
    // Switched off: what waits and what comes is answered so.
    h.set_enabled(ID, false);
    take(&h);
    ask(
        &mut h,
        4,
        ViewRequest::Action {
            source: "s".into(),
            block: "b".into(),
            action: "copy".into(),
        },
    );
    let rs = take(&h);
    assert_eq!(
        rs,
        [PluginRequest::ViewAnswer {
            plugin: ID.into(),
            view: VIEW.into(),
            id: 4,
            answer: ViewAnswer::Done(Err("Views is switched off.".into())),
        }]
    );
}

#[test]
fn a_declared_view_has_a_palette_entry_that_opens_it() {
    let (mut h, _w) = host();
    h.publish();
    let c = lock(&h.contributions).clone();
    let e = c
        .palette
        .iter()
        .find(|e| e.title == "Command History")
        .expect("the view's entry");
    assert_eq!(
        e.action.as_str(),
        "plugin_view.open:dev.example.views/history"
    );
    assert_eq!(e.keywords, "Views");
    take(&h);
    h.handle(HostMsg::RunAction {
        action: ActionRef::parse(e.action.as_str()).unwrap(),
        context: Invocation {
            window: Some(WindowId(9)),
            pane: None,
        },
    });
    assert_eq!(
        take(&h),
        [PluginRequest::OpenView {
            plugin: ID.into(),
            view: VIEW.into(),
            title: "Command History".into(),
            window: Some(WindowId(9)),
            start: ViewStart::Search(String::new()),
        }]
    );
}
