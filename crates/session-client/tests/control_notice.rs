//! The list of programs that control a session (`ControlNotice`, feature
//! `CONTROL`): an attached session reads it and goes on as before. Nothing
//! in this crate shows the list yet.

mod support;

use std::time::Duration;

use crabitty_core::session::{ConnectionState, SessionLink, SessionUpdate};
use crabitty_session_proto::control::{ControlInfo, ControlTransport, Rights};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::msg::{ControlMsg, Role};
use support::{attach_with, doc, timing, wait_for};

const T: Duration = Duration::from_secs(5);

fn info(control: u64) -> ControlInfo {
    ControlInfo {
        control,
        label: "build watcher".into(),
        pid: Some(4242),
        uid: Some(1000),
        transport: ControlTransport::Local,
        rights: Rights(Rights::READS),
        token: None,
        opened_ms: 1,
        writes: 2,
        last_write_ms: Some(3),
        session_grants: 0,
    }
}

#[test]
fn an_attached_session_reads_the_list_and_goes_on() {
    let (link, mut d, _w) = attach_with(
        features::CONTROL,
        doc(1, 1),
        Role::ReadWrite,
        timing(),
        |_| {},
    );
    for controls in [Vec::new(), vec![info(5)], vec![info(5), info(6)]] {
        d.control(ControlMsg::ControlNotice {
            session: SessionId(1),
            controls,
        });
    }
    d.control(ControlMsg::LayoutUpdate { doc: doc(2, 1) });
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Layout(v) if v.rev == 2),
    );
    assert!(matches!(
        link.info().state,
        ConnectionState::Connected { .. }
    ));
    assert_eq!(link.stats().unknown_dropped, 0);
}
