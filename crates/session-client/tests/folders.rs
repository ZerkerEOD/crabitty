//! A window that is a session reads its panes' folders from the background
//! session service, for its record: one `TreeRequest2` on the attached
//! connection when the record is written, at most one in the record's
//! debounce, only its own session's folders kept, and nothing asked of a
//! service without the request, over SSH, or for another account's
//! session. Against a scripted daemon.

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::layout::PaneId as CorePaneId;
use crabitty_core::session::{SessionLink, SessionUpdate};
use crabitty_core::window_registry::recorder::DEBOUNCE;
use crabitty_session_client::{AttachedSession, FOLDERS_WAIT};
use crabitty_session_proto::automation::{TreePane2, TreeSession2, TreeTab2};
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::msg::{ControlMsg, Role, SessionInfo};
use crabitty_session_proto::overview::TreePane;
use crabitty_session_proto::{Message, features};
use crabitty_session_transport::PeerKind;
use support::{FakeDaemon, QueueDialer, attach, attach_over, attach_with, doc, timing};

fn tree_pane(pane: u64, cwd: Option<&str>) -> TreePane2 {
    TreePane2 {
        pane: TreePane {
            pane: PaneId(pane),
            title: String::new(),
            cwd: cwd.map(Into::into),
            program: "sh".into(),
            cols: 80,
            rows: 24,
            focused: false,
            running: Some(false),
            exited: false,
            command_since_ms: None,
        },
        pid: Some(4242),
        exit: None,
        held: false,
    }
}

fn tree_session(id: u64, tab: &[TreePane2], parked: &[TreePane2]) -> TreeSession2 {
    TreeSession2 {
        info: SessionInfo {
            id: SessionId(id),
            name: format!("s{id}"),
            tabs: 1,
            panes: 1,
            cols: 80,
            rows: 24,
            policy: SizePolicy::Smallest,
            clients: 1,
            created_ms: 0,
            last_attached_ms: None,
            dormant: false,
            tmux: false,
            last_active_ms: None,
            running: false,
        },
        tabs: vec![TreeTab2 {
            tab: TabId(10),
            name: None,
            active: true,
            panes: tab.to_vec(),
        }],
        parked: parked.to_vec(),
    }
}

/// The daemon's side on its own thread: every `TreeRequest2` is counted
/// and, unless `silent`, answered with `answer()`.
struct Service {
    asked: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<FakeDaemon>>,
}

impl Service {
    fn run(
        mut d: FakeDaemon,
        silent: bool,
        answer: impl Fn() -> Vec<TreeSession2> + Send + 'static,
    ) -> Self {
        let asked = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (a, s) = (asked.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                if let Some(Message::Control(ControlMsg::TreeRequest2 { dormant })) =
                    d.recv(Duration::from_millis(50))
                {
                    assert!(!dormant, "the link asks for live sessions only");
                    a.fetch_add(1, Ordering::SeqCst);
                    if !silent {
                        d.control(ControlMsg::SessionTree2 {
                            sessions: answer(),
                            truncated: false,
                        });
                    }
                }
            }
            d
        });
        Self {
            asked,
            stop,
            thread: Some(thread),
        }
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    fn stop(mut self) -> FakeDaemon {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().unwrap().join().unwrap()
    }
}

/// The window's ids of the attached session's panes, in layout order.
fn panes(link: &AttachedSession) -> Vec<CorePaneId> {
    link.take_updates()
        .into_iter()
        .find_map(|u| match u {
            SessionUpdate::Layout(v) => Some(v.layout.pane_ids()),
            _ => None,
        })
        .expect("the first layout")
}

fn read(link: &AttachedSession, p: CorePaneId) -> Option<String> {
    link.folder_probe(p)
        .read()
        .map(|f| f.to_string_lossy().into_owned())
}

#[test]
fn a_local_session_reads_its_own_panes_folders_once_per_write() {
    let (link, d, _w) = attach(features::OFFERED, doc(1, 3), Role::ReadWrite);
    let ids = panes(&link);
    let here = Arc::new(Mutex::new("/srv/project".to_owned()));
    let h = here.clone();
    let service = Service::run(d, false, move || {
        let at = h.lock().unwrap().clone();
        vec![
            // Another session of the service: never this window's.
            tree_session(2, &[tree_pane(100, Some("/elsewhere"))], &[]),
            tree_session(
                1,
                &[tree_pane(100, Some(&at)), tree_pane(101, None)],
                &[tree_pane(102, Some("/srv/parked"))],
            ),
        ]
    });
    // One write of the record: every pane of the window is read once.
    assert_eq!(read(&link, ids[0]).as_deref(), Some("/srv/project"));
    // The service knows no folder for this one: none (the recorder then
    // takes what the program reported).
    assert_eq!(read(&link, ids[1]), None);
    assert_eq!(read(&link, ids[2]).as_deref(), Some("/srv/parked"));
    assert_eq!(service.asked(), 1);
    assert_eq!(link.stats().folder_requests, 1);
    // More reads within the record's debounce ask nothing more.
    for _ in 0..20 {
        assert_eq!(read(&link, ids[0]).as_deref(), Some("/srv/project"));
    }
    assert_eq!(service.asked(), 1);
    // The program moved; the next write, a debounce later, asks again
    // and records the new folder.
    *here.lock().unwrap() = "/srv/project/src".into();
    std::thread::sleep(DEBOUNCE);
    assert_eq!(read(&link, ids[0]).as_deref(), Some("/srv/project/src"));
    assert_eq!(service.asked(), 2);
    assert_eq!(link.stats().folder_requests, 2);
    service.stop();
}

#[test]
fn an_unanswered_request_is_waited_for_briefly_and_not_repeated() {
    let (link, d, _w) = attach(features::OFFERED, doc(1, 1), Role::ReadWrite);
    let ids = panes(&link);
    let service = Service::run(d, true, Vec::new);
    let start = Instant::now();
    assert_eq!(read(&link, ids[0]), None);
    let waited = start.elapsed();
    assert!(waited >= FOLDERS_WAIT, "{waited:?}");
    assert!(waited < FOLDERS_WAIT * 10, "{waited:?}");
    // While it is unanswered no second request goes out, even after the
    // debounce.
    std::thread::sleep(DEBOUNCE);
    assert_eq!(read(&link, ids[0]), None);
    assert_eq!(service.asked(), 1);
    // The link stays up: an unanswered request is no fault.
    assert!(!service.stop().is_closed());
}

/// Nothing is asked, and no folder is known, where the folders would not
/// be this machine's or this account's, or where the service lacks the
/// request.
fn asks_nothing(link: &AttachedSession, d: FakeDaemon) {
    let ids = panes(link);
    let service = Service::run(d, false, || {
        vec![tree_session(
            1,
            &[tree_pane(100, Some("/srv/project"))],
            &[],
        )]
    });
    assert_eq!(read(link, ids[0]), None);
    std::thread::sleep(DEBOUNCE);
    assert_eq!(read(link, ids[0]), None);
    assert_eq!(service.asked(), 0);
    assert_eq!(link.stats().folder_requests, 0);
    service.stop();
}

#[test]
fn a_service_without_the_request_is_not_asked() {
    let (link, d, _w) = attach(
        features::OFFERED & !features::AUTOMATION,
        doc(1, 1),
        Role::ReadWrite,
    );
    asks_nothing(&link, d);
}

#[test]
fn a_session_over_ssh_is_not_asked() {
    for kind in [PeerKind::Ssh, PeerKind::Tls, PeerKind::Broker] {
        let (link, d, _w) = attach_over(
            kind,
            features::OFFERED,
            doc(1, 1),
            Role::ReadWrite,
            timing(),
            |_| {},
        );
        asks_nothing(&link, d);
    }
}

/// A dialer of another account's sessions (`attach --of`, or root
/// reaching an account): the account's name as `guest_of`.
struct Guest(Arc<QueueDialer>);

impl crabitty_session_client::Dialer for Guest {
    fn dial(
        &self,
    ) -> Result<
        Box<dyn crabitty_session_transport::Transport>,
        crabitty_session_transport::TransportError,
    > {
        crabitty_session_client::Dialer::dial(&*self.0)
    }
    fn guest_of(&self) -> Option<String> {
        Some("dana".into())
    }
}

#[test]
fn another_accounts_session_is_not_asked() {
    let queue = Arc::new(QueueDialer::default());
    let (link, d, _w) = attach_with(
        features::OFFERED,
        doc(1, 1),
        Role::ReadOnly,
        timing(),
        move |c| c.set_dialer(Arc::new(Guest(queue))),
    );
    asks_nothing(&link, d);
}
