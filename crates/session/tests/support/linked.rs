//! A client attached through the session client library (the link a
//! window and the in-terminal client use) to the daemon process of a
//! [`super::Root`], over its private socket. It plays the person at the
//! session: it sees the programs that control the session, the questions
//! about their writes, and answers them.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::layout::PaneId as CorePaneId;
use crabitty_core::session::{
    ApprovalPrompt, ClientAnswer, ControlMember, IntentId, KickOutcome, LayoutView, SessionLink,
    SessionUpdate,
};
use crabitty_core::{Pane, Waker};
use crabitty_session_client::{
    AttachKind, AttachRequest, AttachedSession, Connection, Dialer, HelloOptions, Timing,
};
use crabitty_session_proto::control::ApprovalChoice;
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::intent::{Intent, IntentOutcome};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::{ClientKind, Role, SessionTarget};
use crabitty_session_transport::{Autostart, Endpoint, Transport, TransportError, connect_local};

use super::{Root, WAIT};

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

/// Dials the root's socket; never starts a daemon.
struct SocketDialer(Endpoint);

impl Dialer for SocketDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        connect_local(&self.0, Autostart::Never)
    }
}

fn timing() -> Timing {
    Timing {
        hello: Duration::from_secs(5),
        request: Duration::from_secs(20),
        ping_after: Duration::from_secs(2),
        lost_after: Duration::from_secs(6),
        backoff_first: Duration::from_millis(20),
        backoff_max: Duration::from_millis(200),
        prompt_expiry: Duration::from_secs(5),
    }
}

/// One attached client and what it received.
pub struct Linked {
    pub link: AttachedSession,
    /// The last layout.
    pub view: Option<Box<LayoutView>>,
    /// The session's size as last reported.
    pub size: Option<(u16, u16)>,
    /// Every size the daemon reported, in order.
    pub sizes: Vec<(u16, u16)>,
    /// The panes' mirrors.
    pub panes: BTreeMap<CorePaneId, Box<Pane>>,
    /// Questions about writes not yet taken by [`Linked::asked`].
    pub approvals: Vec<ApprovalPrompt>,
    /// Every list of controlling programs, in order.
    pub controls: Vec<Vec<ControlMember>>,
    /// Answers to disconnect requests.
    pub kicks: Vec<(u64, KickOutcome)>,
    /// Intent outcomes by id.
    pub outcomes: BTreeMap<u64, IntentOutcome>,
}

impl Root {
    /// Attaches a client of `role` to the existing session `name` at
    /// `cols`×`rows` and waits for its first layout.
    pub fn link(&self, name: &str, role: Role, cols: u16, rows: u16) -> Linked {
        let dialer: Arc<dyn Dialer> = Arc::new(SocketDialer(Endpoint {
            path: self.socket.clone(),
        }));
        let c = Connection::dial(
            dialer,
            HelloOptions::new(ClientKind::Tui, "0.0.0"),
            timing(),
        )
        .expect("hello with the daemon");
        let mut params = crabitty_sessiond::testing::attach_params(cols, rows);
        params.role = role;
        let link = c
            .attach(
                AttachRequest {
                    kind: AttachKind::Existing(SessionTarget::Name(name.into())),
                    params,
                    detach_others: false,
                },
                Arc::new(NoWake),
            )
            .expect("attach");
        let mut me = Linked {
            link,
            view: None,
            size: None,
            sizes: Vec::new(),
            panes: BTreeMap::new(),
            approvals: Vec::new(),
            controls: Vec::new(),
            kicks: Vec::new(),
            outcomes: BTreeMap::new(),
        };
        me.wait("the first layout", |c| c.view.is_some());
        me
    }
}

impl Linked {
    /// Files every pending update.
    pub fn pump(&mut self) {
        for u in self.link.take_updates() {
            match u {
                SessionUpdate::Layout(v) => self.view = Some(v),
                SessionUpdate::PaneAdded { pane, handle } => {
                    self.panes.insert(pane, handle);
                }
                SessionUpdate::Size { cols, rows, .. } => {
                    self.size = Some((cols, rows));
                    self.sizes.push((cols, rows));
                }
                SessionUpdate::Approval(p) => self.approvals.push(p),
                SessionUpdate::Controls(list) => self.controls.push(list),
                SessionUpdate::ControlKicked { control, outcome } => {
                    self.kicks.push((control, outcome));
                }
                SessionUpdate::IntentResult { id, outcome } => {
                    self.outcomes.insert(id.0, outcome);
                }
                _ => {}
            }
        }
    }

    /// Pumps until `f` holds; panics after [`WAIT`].
    pub fn wait(&mut self, what: &str, f: impl Fn(&Self) -> bool) {
        let until = Instant::now() + WAIT;
        loop {
            self.pump();
            if f(self) {
                return;
            }
            assert!(Instant::now() < until, "{what}: not within {WAIT:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The next question about a write; panics after [`WAIT`].
    pub fn asked(&mut self) -> ApprovalPrompt {
        self.wait("a question about a write", |c| !c.approvals.is_empty());
        self.approvals.remove(0)
    }

    /// Answers the question `id`.
    pub fn answer(&self, id: u64, choice: ApprovalChoice) {
        self.link.answer(ClientAnswer::Approval { id, choice });
    }

    /// The layout (panics before the first).
    pub fn view(&self) -> &LayoutView {
        self.view.as_deref().expect("a layout")
    }

    /// The layout as a wire document.
    pub fn doc(&self) -> LayoutDoc {
        self.link.wire_doc(self.view())
    }

    /// The wire ids of the session's panes.
    pub fn wire_panes(&self) -> Vec<PaneId> {
        self.view().facts.iter().map(|(_, f)| f.pane).collect()
    }

    /// This process's id of wire pane `w`.
    pub fn core_of(&self, w: PaneId) -> CorePaneId {
        self.view()
            .facts
            .iter()
            .find(|(_, f)| f.pane == w)
            .map(|(p, _)| *p)
            .unwrap_or_else(|| panic!("no pane {w:?} in the layout"))
    }

    /// Types `bytes` into wire pane `w` as the person at this client.
    pub fn type_into(&self, w: PaneId, bytes: &[u8]) {
        let sink = self
            .link
            .input_sink(self.core_of(w))
            .expect("an input sink for the pane");
        sink.send(bytes.to_vec());
    }

    /// Sends `i` (this process's ids) and waits for its outcome.
    pub fn intent(&mut self, i: Intent) -> IntentOutcome {
        let IntentId(id) = self.link.send_intent(i);
        self.wait("an intent's outcome", |c| c.outcomes.contains_key(&id));
        let o = self.outcomes[&id].clone();
        if let IntentOutcome::Applied { rev } = o {
            self.wait("the intent's layout", |c| {
                c.view.as_ref().is_some_and(|v| v.rev >= rev)
            });
        }
        o
    }

    /// The last list of controlling programs (empty before the first).
    pub fn programs(&self) -> &[ControlMember] {
        self.controls.last().map_or(&[], Vec::as_slice)
    }
}

impl Drop for Linked {
    fn drop(&mut self) {
        self.link.detach();
    }
}
