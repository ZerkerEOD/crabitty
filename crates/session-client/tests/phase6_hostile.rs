//! A hostile daemon against the Phase 6 requests (supporter-services spec
//! 6.4; threat model B2, client view): a reply of the wrong kind, a list
//! or field over its cap, an answer that contradicts the request, and a
//! Phase 6 kind the hello did not grant each close the connection with
//! `Error{Protocol}`; the attached session tolerates the unprompted
//! notices and closes on unrequested Phase 6 replies.

mod phase6_support;
mod support;

use std::time::Duration;

use crabitty_core::session::{ConnectionState, SessionLink, SessionUpdate};
use crabitty_session_client::{InviteParams, RequestError};
use crabitty_session_proto::features;
use crabitty_session_proto::msg::{
    BrokerRoute, ControlMsg, DeviceRole, ErrorCode, IdentityWhich, InviteVia, Platform, Role,
    ServiceKind,
};
use phase6_support::{
    ALL6, assert_closed_for_protocol, daemon_key, daemon_key_id, device, invitation, is_protocol,
    raw6, serving6, ticket, wire,
};
use support::{attach, doc, wait_for};

const T: Duration = Duration::from_secs(5);

/// Runs `call` against a daemon that answers its first request with
/// `bytes`; the call fails with a protocol error and the client closes
/// with `Error{Protocol}`.
fn hostile<R: std::fmt::Debug>(
    f: u64,
    bytes: Vec<u8>,
    call: impl FnOnce(&mut crabitty_session_client::Connection) -> Result<R, RequestError>,
) {
    let once = std::sync::Mutex::new(Some(bytes));
    let (mut c, h) = serving6(f, true, move |m| match m {
        ControlMsg::Error { .. } => None,
        _ => once.lock().unwrap().take(),
    });
    let r = call(&mut c);
    match &r {
        Err(e) if is_protocol(e) => {}
        other => panic!("expected a protocol error, got {other:?}"),
    }
    // Closed: a later request fails without an answer.
    assert!(c.daemon_info().is_err());
    drop(c);
    assert_closed_for_protocol(&h.join().unwrap());
}

fn invitation_with(edit: impl FnOnce(&mut ControlMsg)) -> ControlMsg {
    let mut m = invitation();
    edit(&mut m);
    m
}

// ------------------------------------------------------ wrong reply kinds

#[test]
fn a_reply_of_the_wrong_kind_closes() {
    hostile(ALL6, wire(&ControlMsg::Done), |c| c.devices());
    hostile(ALL6, wire(&ControlMsg::Nonce { nonce: [0; 32] }), |c| {
        c.daemon_info()
    });
    hostile(ALL6, wire(&ControlMsg::JoinWrap { wrap: vec![1] }), |c| {
        c.grant_needs()
    });
    hostile(ALL6, wire(&invitation()), |c| c.revoke([1; 16]));
    hostile(
        ALL6,
        wire(&ControlMsg::IdentityKey {
            key_id: daemon_key_id(),
            public: daemon_key(),
        }),
        |c| c.sync_status(),
    );
}

// ------------------------------------------------------------- the codec

#[test]
fn a_device_list_over_64_closes() {
    let template = ControlMsg::Devices { devices: vec![] };
    let big = ControlMsg::Devices {
        devices: (0..65).map(|i| device(i, false)).collect(),
    };
    hostile(ALL6, raw6(&template, &big), |c| c.devices());
}

#[test]
fn fields_over_their_caps_close() {
    let uri = invitation_with(|m| {
        if let ControlMsg::Invitation { uri, .. } = m {
            *uri = format!("{uri}{}", "x".repeat(1100));
        }
    });
    hostile(ALL6, raw6(&invitation(), &uri), |c| {
        c.invite(InviteParams::default())
    });
    let short_ticket = ControlMsg::TicketIssued {
        ticket: vec![1; 105],
        broker_url: "https://b".into(),
    };
    let template = ControlMsg::TicketIssued {
        ticket: ticket(),
        broker_url: "https://b".into(),
    };
    hostile(ALL6, raw6(&template, &short_ticket), |c| c.ticket_renew());
    let info = |v: String| ControlMsg::DaemonInfoReply {
        app_version: v,
        daemon_key_id: None,
        install_id: [0; 16],
        listen: None,
        broker: None,
        counters: None,
    };
    hostile(ALL6, raw6(&info("1".into()), &info("v".repeat(65))), |c| {
        c.daemon_info()
    });
    let missing = |n: usize, l: usize| ControlMsg::ManagedApplied {
        missing_secrets: vec!["s".repeat(l); n],
    };
    hostile(ALL6, raw6(&missing(1, 1), &missing(65, 1)), |c| {
        c.managed_apply("")
    });
    hostile(ALL6, raw6(&missing(1, 1), &missing(1, 65)), |c| {
        c.managed_apply("")
    });
    let wrap = |n: usize| ControlMsg::JoinWrap { wrap: vec![1; n] };
    hostile(ALL6, raw6(&wrap(1), &wrap(257)), |c| c.join_fetch([1; 16]));
    let needs = |key: Vec<u8>, n: usize| ControlMsg::GrantNeedsReply {
        install_id: [0; 16],
        daemon_key: key,
        platform: Platform::Linux,
        wanted: vec![ServiceKind::Relay; n],
    };
    hostile(
        ALL6,
        raw6(&needs(daemon_key(), 1), &needs(vec![4; 64], 1)),
        |c| c.grant_needs(),
    );
    hostile(
        ALL6,
        raw6(&needs(daemon_key(), 1), &needs(daemon_key(), 4)),
        |c| c.grant_needs(),
    );
    let reason = |r: String| ControlMsg::ServiceStatusReply {
        url_redacted: String::new(),
        grant_exp_ms: None,
        state: crabitty_session_proto::msg::ServiceState::Failed,
        reason: Some(r),
    };
    hostile(
        ALL6,
        raw6(&reason("r".into()), &reason("r".repeat(257))),
        |c| c.service_status(ServiceKind::Sync),
    );
}

#[test]
fn a_phase6_kind_the_hello_did_not_grant_closes() {
    // The daemon granted SERVICES only and sends a DEVICES kind.
    hostile(
        features::SERVICES,
        wire(&ControlMsg::NotifyEpoch { epoch: 1 }),
        |c| c.grant_needs(),
    );
}

// ------------------------------------------- answers that contradict the ask

#[test]
fn an_invitation_uri_longer_than_a_daemon_builds_closes() {
    let long = invitation_with(|m| {
        if let ControlMsg::Invitation { uri, .. } = m {
            *uri = format!("{uri}&{}", "x".repeat(979 - uri.len() - 1));
            assert_eq!(uri.len(), 979);
        }
    });
    hostile(ALL6, wire(&long), |c| c.invite(InviteParams::default()));
}

#[test]
fn an_invitation_with_a_join_secret_another_scheme_or_no_path_closes() {
    let j = invitation_with(|m| {
        if let ControlMsg::Invitation { uri, .. } = m {
            uri.push_str("&j=AAAA");
        }
    });
    hostile(ALL6, wire(&j), |c| c.invite(InviteParams::default()));
    let scheme = invitation_with(|m| {
        if let ControlMsg::Invitation { uri, .. } = m {
            *uri = "https://example/".into();
        }
    });
    hostile(ALL6, wire(&scheme), |c| c.invite(InviteParams::default()));
    let none = invitation_with(|m| {
        if let ControlMsg::Invitation {
            endpoints, broker, ..
        } = m
        {
            endpoints.clear();
            *broker = None;
        }
    });
    hostile(ALL6, wire(&none), |c| c.invite(InviteParams::default()));
    let control = invitation_with(|m| {
        if let ControlMsg::Invitation { endpoints, .. } = m {
            endpoints[0] = "100.64.0.1:7000\u{1b}[2J".into();
        }
    });
    hostile(ALL6, wire(&control), |c| c.invite(InviteParams::default()));
}

#[test]
fn an_invitation_path_not_asked_for_closes() {
    let tls_only = InviteParams {
        via: InviteVia {
            tls: true,
            broker: false,
        },
        ..InviteParams::default()
    };
    hostile(ALL6, wire(&invitation()), move |c| c.invite(tls_only));
    let broker_only = InviteParams {
        via: InviteVia {
            tls: false,
            broker: true,
        },
        ..InviteParams::default()
    };
    let with_route = invitation_with(|m| {
        if let ControlMsg::Invitation { broker, .. } = m {
            *broker = Some(BrokerRoute {
                url: "https://b".into(),
                routing_id: [1; 16],
                ticket: ticket(),
            });
        }
    });
    hostile(ALL6, wire(&with_route), move |c| c.invite(broker_only));
}

#[test]
fn an_identity_key_with_another_keys_id_closes() {
    hostile(
        ALL6,
        wire(&ControlMsg::IdentityKey {
            key_id: [0; 16],
            public: daemon_key(),
        }),
        |c| c.identity(IdentityWhich::Daemon),
    );
    let mut compressed = daemon_key();
    compressed[0] = 3;
    hostile(
        ALL6,
        wire(&ControlMsg::IdentityKey {
            key_id: crabitty_session_client::key_id(&compressed),
            public: compressed,
        }),
        |c| c.identity(IdentityWhich::Device),
    );
}

#[test]
fn a_proof_or_grant_needs_without_a_sec1_point_closes() {
    let mut k = daemon_key();
    k[0] = 0;
    hostile(
        ALL6,
        wire(&ControlMsg::Proof {
            device_key: k.clone(),
            sig: vec![0; 64],
        }),
        |c| {
            c.device_proof(crabitty_session_proto::msg::ProofPurpose::EnrollSsh {
                nonce: [0; 32],
                daemon_key_id: [0; 16],
            })
        },
    );
    hostile(
        ALL6,
        wire(&ControlMsg::GrantNeedsReply {
            install_id: [0; 16],
            daemon_key: k,
            platform: Platform::Linux,
            wanted: vec![],
        }),
        |c| c.grant_needs(),
    );
    hostile(
        ALL6,
        wire(&ControlMsg::GrantNeedsReply {
            install_id: [0; 16],
            daemon_key: daemon_key(),
            platform: Platform::Linux,
            wanted: vec![ServiceKind::Sync, ServiceKind::Sync],
        }),
        |c| c.grant_needs(),
    );
}

#[test]
fn a_device_list_with_duplicates_or_others_for_a_non_admin_closes() {
    hostile(
        ALL6,
        wire(&ControlMsg::Devices {
            devices: vec![device(1, false), device(1, false)],
        }),
        |c| c.devices(),
    );
    hostile(
        ALL6,
        wire(&ControlMsg::Devices {
            devices: vec![device(1, true), device(2, true)],
        }),
        |c| c.devices(),
    );
    // A non-admin.
    let (mut c, h) = serving6(ALL6, false, |m| {
        matches!(m, ControlMsg::DevicesList).then(|| {
            wire(&ControlMsg::Devices {
                devices: vec![device(1, true), device(2, false)],
            })
        })
    });
    assert!(matches!(c.devices(), Err(RequestError::Answer(_))));
    drop(c);
    assert_closed_for_protocol(&h.join().unwrap());
}

#[test]
fn bad_watch_ticket_and_wrap_answers_close() {
    let watch = |host_id: &str, url: &str| ControlMsg::WatchPairedGranted {
        handle: [0; 16],
        relay_url: url.into(),
        host_id: host_id.into(),
        deadline_s: 1,
        epoch: 1,
    };
    hostile(ALL6, wire(&watch("0123456789ABCDEF", "https://r")), |c| {
        c.watch_paired(false)
    });
    hostile(ALL6, wire(&watch("0123", "https://r")), |c| {
        c.watch_paired(false)
    });
    hostile(
        ALL6,
        wire(&watch("0123456789abcdef", "https://r\u{1b}")),
        |c| c.watch_paired(false),
    );
    hostile(
        ALL6,
        wire(&ControlMsg::TicketIssued {
            ticket: ticket(),
            broker_url: "".into(),
        }),
        |c| c.ticket_renew(),
    );
    hostile(ALL6, wire(&ControlMsg::JoinWrap { wrap: vec![] }), |c| {
        c.join_fetch([1; 16])
    });
}

#[test]
fn an_unpaired_connection_rejects_a_paired_answer_of_another_kind() {
    let (mut c, h) = phase6_support::serving_unpaired(ALL6, |m| {
        matches!(m, ControlMsg::PairRequest { .. }).then(|| wire(&ControlMsg::Done))
    });
    let r = c.pair(&crabitty_session_client::PairArgs {
        inv_id: [1; 16],
        name: "x".into(),
        platform: Platform::Linux,
        install_id: [0; 16],
        proof: crabitty_session_client::Secret([0; 32]),
    });
    assert!(matches!(&r, Err(e) if is_protocol(e)), "{r:?}");
    assert!(c.is_unpaired());
    drop(c);
    assert_closed_for_protocol(&h.join().unwrap());
}

// ------------------------------------------------------ attached sessions

#[test]
fn an_attached_session_drops_rotation_and_epoch_notices() {
    let (link, mut d, _w) = attach(features::DEVICES, doc(1, 1), Role::ReadWrite);
    d.control(ControlMsg::DaemonRotation {
        next_public: daemon_key(),
        sig_old: vec![1; 64],
        sig_next: vec![2; 64],
    });
    d.control(ControlMsg::NotifyEpoch { epoch: 2 });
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
    assert!(link.stats().unknown_dropped >= 2);
}

#[test]
fn an_attached_session_closes_on_an_unrequested_phase6_reply() {
    let (link, mut d, _w) = attach(features::DEVICES, doc(1, 1), Role::ReadWrite);
    d.control(phase6_support::paired(DeviceRole::Admin));
    let e = d.recv_control(T, |c| matches!(c, ControlMsg::Error { .. }));
    assert!(matches!(
        e,
        Some(ControlMsg::Error {
            code: ErrorCode::Protocol,
            ..
        })
    ));
    assert!(d.closed_by_client(T));
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Connection(ConnectionState::Closed(t)) if t.contains("protocol")),
    );
}
