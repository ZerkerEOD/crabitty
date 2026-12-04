//! A window that is a session tells plugins where its panes run
//! (`SessionLink::service_place`): the session's and each pane's ids in
//! the service, and whether the link reaches this machine's own service,
//! another account's or another computer's. Against a scripted daemon.

mod support;

use std::sync::Arc;

use crabitty_core::layout::PaneId as CorePaneId;
use crabitty_core::plugins::ServiceLink;
use crabitty_core::session::{SessionLink, SessionUpdate};
use crabitty_session_client::AttachedSession;
use crabitty_session_proto::features;
use crabitty_session_proto::msg::Role;
use crabitty_session_transport::PeerKind;
use support::{QueueDialer, attach, attach_over, attach_with, doc, timing};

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

fn place(link: &AttachedSession, p: CorePaneId) -> Option<(ServiceLink, u64, u64)> {
    link.service_place().expect("a link that can tell").place(p)
}

#[test]
fn a_local_session_gives_the_services_own_ids() {
    let (link, _d, _w) = attach(features::OFFERED, doc(1, 2), Role::ReadWrite);
    let ids = panes(&link);
    // The fake service's session is 1 and its panes 100 and 101.
    assert_eq!(
        place(&link, ids[0]),
        Some((ServiceLink::ThisService, 1, 100))
    );
    assert_eq!(
        place(&link, ids[1]),
        Some((ServiceLink::ThisService, 1, 101))
    );
    // A pane the session does not have.
    assert_eq!(place(&link, CorePaneId(u64::MAX)), None);
    // Detached: once the link has closed, the resolver says nothing more.
    let resolver = link.service_place().unwrap();
    link.detach();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while resolver.place(ids[0]).is_some() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(resolver.place(ids[0]), None);
}

#[test]
fn a_session_over_ssh_tls_or_the_broker_is_another_computers() {
    for kind in [PeerKind::Ssh, PeerKind::Tls, PeerKind::Broker] {
        let (link, _d, _w) = attach_over(
            kind,
            features::OFFERED,
            doc(1, 1),
            Role::ReadWrite,
            timing(),
            |_| {},
        );
        let ids = panes(&link);
        assert_eq!(
            place(&link, ids[0]),
            Some((ServiceLink::OtherComputer, 1, 100)),
            "{kind:?}"
        );
    }
}

/// A dialer of another account's sessions (`attach --of`, or root
/// reaching an account).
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
fn another_accounts_session_is_said_to_be_so() {
    let queue = Arc::new(QueueDialer::default());
    let (link, _d, _w) = attach_with(
        features::OFFERED,
        doc(1, 1),
        Role::ReadOnly,
        timing(),
        move |c| c.set_dialer(Arc::new(Guest(queue))),
    );
    let ids = panes(&link);
    assert_eq!(
        place(&link, ids[0]),
        Some((ServiceLink::OtherAccount, 1, 100))
    );
}
