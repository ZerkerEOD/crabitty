//! The Phase 6 request wrappers (supporter-services spec 6.4): each
//! request and its reply against a scripted daemon, the local refusals
//! (feature bits, unpaired connections, caps), the unpaired `pair` flow,
//! the daemon's unprompted notices and the fingerprint helper.

mod phase6_support;
mod support;

use crabitty_session_client::{
    ClientError, DaemonNotice, DeviceChange, EnrollArgs, Feature, InviteParams, PairArgs,
    RequestError, Secret, fingerprint,
};
use crabitty_session_proto::features;
use crabitty_session_proto::msg::{
    BrokerState, ControlMsg, DaemonCounters, DeviceRole, ErrorCode, IdentityWhich, InviteVia,
    Platform, ProofPurpose, Role, ServiceKind, ServiceState, SyncStatusInfo,
};
use phase6_support::{
    ALL6, daemon_key, daemon_key_id, device, error, invitation, paired, serving_unpaired, serving6,
    ticket, wire,
};

fn key(b: u8) -> [u8; 65] {
    let mut k = [b; 65];
    k[0] = 4;
    k
}

/// The scripted answers of a cooperative daemon.
fn answers(c: &ControlMsg) -> Option<Vec<u8>> {
    use ControlMsg as C;
    let r = match c {
        C::InviteCreate { .. } => invitation(),
        C::InviteCancel { .. }
        | C::JoinDeposit { .. }
        | C::DeviceAdd { .. }
        | C::DeviceSet { .. }
        | C::DeviceRevoke { .. }
        | C::RotateDeviceKey { .. }
        | C::PushTarget { .. }
        | C::ServiceSet { .. }
        | C::ServiceClear { .. }
        | C::GrantDeposit { .. } => C::Done,
        C::DeviceProof { .. } => C::Proof {
            device_key: key(2).to_vec(),
            sig: vec![7; 64],
        },
        C::DevicesList => C::Devices {
            devices: vec![device(1, true), device(2, false)],
        },
        C::EnrollNonce => C::Nonce { nonce: [5; 32] },
        C::EnrollOverSsh { .. } | C::PairRequest { .. } => paired(DeviceRole::Admin),
        C::WatchPaired { .. } => C::WatchPairedGranted {
            handle: [1; 16],
            relay_url: "https://relay.example".into(),
            host_id: "0123456789abcdef".into(),
            deadline_s: 300,
            epoch: 2,
        },
        C::TicketRenew => C::TicketIssued {
            ticket: ticket(),
            broker_url: "https://broker.example".into(),
        },
        C::IdentityRequest2 { .. } => C::IdentityKey {
            key_id: daemon_key_id(),
            public: daemon_key(),
        },
        C::DaemonInfo => C::DaemonInfoReply {
            app_version: "1.2\u{1b}.3".into(),
            daemon_key_id: Some(daemon_key_id()),
            install_id: [8; 16],
            listen: Some("100.64.0.1:7000".into()),
            broker: Some(BrokerState::Refused {
                reason: "limit\u{7}".into(),
                limit: Some("tunnels".into()),
            }),
            counters: Some(DaemonCounters {
                auth_failures: 1,
                rate_limited: 2,
                unpaired_closed: 3,
            }),
        },
        C::ServiceStatus { .. } => C::ServiceStatusReply {
            url_redacted: "https://***@relay.example".into(),
            grant_exp_ms: Some(99),
            state: ServiceState::Ready,
            reason: Some("ok\u{1b}".into()),
        },
        C::GrantNeeds => C::GrantNeedsReply {
            install_id: [6; 16],
            daemon_key: daemon_key(),
            platform: Platform::Linux,
            wanted: vec![ServiceKind::Relay, ServiceKind::Tunnel],
        },
        C::SyncStatus => C::SyncStatusReply(SyncStatusInfo {
            enabled: true,
            epoch: Some(1),
            blobs: 3,
            last_sync_ms: Some(4),
            conflicts: 0,
            error: Some("e\u{1b}rr".into()),
        }),
        C::JoinFetch { .. } => C::JoinWrap {
            wrap: vec![0x77; 100],
        },
        C::ManagedApply { .. } => C::ManagedApplied {
            missing_secrets: vec!["smtp\u{1b}".into()],
        },
        _ => return None,
    };
    Some(wire(&r))
}

#[test]
fn every_devices_request_gets_its_typed_answer() {
    let (mut c, h) = serving6(ALL6, true, answers);
    let inv = c
        .invite(InviteParams {
            ttl_s: 5,
            ..InviteParams::default()
        })
        .unwrap();
    assert_eq!(inv.inv_id, [9; 16]);
    assert_eq!(inv.secret.expose(), &[0x5E; 32]);
    assert_eq!(inv.endpoints, vec!["100.64.0.1:7000".to_owned()]);
    assert_eq!(inv.broker.as_ref().unwrap().ticket.expose().len(), 106);
    assert!(inv.uri.expose().contains("SECRETSECRET"));
    c.invite(InviteParams {
        ttl_s: 100_000,
        ..InviteParams::default()
    })
    .unwrap();
    c.invite_cancel([9; 16]).unwrap();
    c.device_add(
        &key(3),
        "lap\u{1b}top",
        Platform::Windows,
        DeviceRole::ReadOnly,
    )
    .unwrap();
    let p = c
        .device_proof(ProofPurpose::EnrollSsh {
            nonce: [1; 32],
            daemon_key_id: [2; 16],
        })
        .unwrap();
    assert_eq!(p.device_key, key(2));
    let ds = c.devices().unwrap();
    assert_eq!(ds.len(), 2);
    assert_eq!(ds[0].name, "dev1", "names are sanitised");
    c.device_set(
        [1; 16],
        DeviceChange {
            expires_ms: Some(None),
            ..DeviceChange::default()
        },
    )
    .unwrap();
    c.revoke([2; 16]).unwrap();
    assert_eq!(c.enroll_nonce().unwrap(), [5; 32]);
    let e = c
        .enroll_over_ssh(&EnrollArgs {
            public: key(4),
            name: "desk".into(),
            platform: Platform::Linux,
            install_id: [1; 16],
            sig: [9; 64],
        })
        .unwrap();
    assert_eq!(e.role, DeviceRole::Admin);
    c.rotate_device_key(&key(5), &[1; 64]).unwrap();
    c.rotation_ack([4; 16]).unwrap();
    let w = c.watch_paired(true).unwrap();
    assert_eq!((w.host_id.as_str(), w.epoch), ("0123456789abcdef", 2));
    c.push_target([1; 16], "https://relay.example", true)
        .unwrap();
    let t = c.ticket_renew().unwrap();
    assert_eq!(t.ticket.expose()[105], 105);
    let k = c.identity(IdentityWhich::Device).unwrap();
    assert_eq!(k.key_id, daemon_key_id());
    let i = c.daemon_info().unwrap();
    assert_eq!(i.app_version, "1.2.3");
    assert_eq!(
        i.broker,
        Some(BrokerState::Refused {
            reason: "limit".into(),
            limit: Some("tunnels".into())
        })
    );
    drop(c);
    let seen = h.join().unwrap();
    let ttls: Vec<u32> = seen
        .iter()
        .filter_map(|m| match m {
            ControlMsg::InviteCreate { ttl_s, .. } => Some(*ttl_s),
            _ => None,
        })
        .collect();
    assert_eq!(ttls, vec![30, 600], "ttl_s is clamped to 30 to 600");
    assert!(seen.contains(&ControlMsg::DeviceAdd {
        public: key(3).to_vec(),
        name: "laptop".into(),
        platform: Platform::Windows,
        role: DeviceRole::ReadOnly,
    }));
    assert!(seen.contains(&ControlMsg::RotationAck {
        next_key_id: [4; 16]
    }));
    assert!(seen.contains(&ControlMsg::DeviceSet {
        key_id: [1; 16],
        name: None,
        role: None,
        expires_ms: Some(None),
    }));
    assert!(seen.contains(&ControlMsg::IdentityRequest2 {
        which: IdentityWhich::Device
    }));
}

#[test]
fn every_services_request_gets_its_typed_answer() {
    let (mut c, h) = serving6(features::SERVICES, true, answers);
    c.service_set(ServiceKind::Relay, "https://TESTKEY-abc@relay.example")
        .unwrap();
    c.service_clear(ServiceKind::Sync).unwrap();
    let s = c.service_status(ServiceKind::Relay).unwrap();
    assert_eq!(s.state, ServiceState::Ready);
    assert_eq!(s.reason.as_deref(), Some("ok"));
    c.grant_deposit(ServiceKind::Tunnel, "v1.grant.sig")
        .unwrap();
    let g = c.grant_needs().unwrap();
    assert_eq!(g.daemon_key.to_vec(), daemon_key());
    assert_eq!(g.wanted, vec![ServiceKind::Relay, ServiceKind::Tunnel]);
    drop(c);
    let seen = h.join().unwrap();
    assert!(seen.contains(&ControlMsg::ServiceSet {
        service: ServiceKind::Relay,
        url: "https://TESTKEY-abc@relay.example".into()
    }));
}

#[test]
fn every_sync_request_gets_its_typed_answer() {
    let (mut c, h) = serving6(features::SYNC, true, answers);
    c.join_deposit([1; 16], &[3; 256]).unwrap();
    let s = c.sync_status().unwrap();
    assert_eq!(s.error.as_deref(), Some("err"));
    assert_eq!(c.join_fetch([1; 16]).unwrap().expose(), &[0x77; 100][..]);
    let doc = "a".repeat((1 << 20) - 3);
    assert_eq!(c.managed_apply(&doc).unwrap(), vec!["smtp".to_owned()]);
    drop(c);
    let seen = h.join().unwrap();
    assert!(
        seen.iter()
            .any(|m| matches!(m, ControlMsg::ManagedApply { doc } if doc.len() == (1 << 20) - 3)),
        "the longest document that travels arrived"
    );
}

#[test]
fn a_kind_whose_feature_was_not_granted_is_refused_without_sending() {
    let (mut c, h) = serving6(features::RELAY_WATCH, true, answers);
    let unsupported = |r: Result<(), RequestError>, f: Feature| match r {
        Err(RequestError::Unsupported(g)) => assert_eq!(g, f),
        other => panic!("{other:?}"),
    };
    unsupported(c.daemon_info().map(drop), Feature::Devices);
    unsupported(
        c.invite(InviteParams::default()).map(drop),
        Feature::Devices,
    );
    unsupported(c.devices().map(drop), Feature::Devices);
    unsupported(c.rotation_ack([1; 16]), Feature::Devices);
    unsupported(
        c.service_set(ServiceKind::Relay, "https://x"),
        Feature::Services,
    );
    unsupported(c.grant_needs().map(drop), Feature::Services);
    unsupported(c.sync_status().map(drop), Feature::Sync);
    unsupported(c.join_deposit([1; 16], &[1]), Feature::Sync);
    unsupported(c.managed_apply("").map(drop), Feature::Sync);
    let e = c.daemon_info().unwrap_err();
    assert!(
        e.to_string().contains("does not offer paired devices"),
        "{e}"
    );
    // The generic path names the feature too.
    match c.control(ControlMsg::GrantNeeds) {
        Err(ClientError::Unsupported(w)) => assert!(w.contains("the hosted services"), "{w}"),
        other => panic!("{other:?}"),
    }
    drop(c);
    let seen = h.join().unwrap();
    assert!(seen.is_empty(), "nothing was sent: {seen:?}");
}

#[test]
fn caps_are_checked_before_sending_and_the_connection_stays_up() {
    let (mut c, h) = serving6(ALL6, true, answers);
    let invalid = |r: Result<(), RequestError>| {
        assert!(matches!(r, Err(RequestError::Invalid(_))), "{r:?}");
    };
    invalid(c.device_add(&key(1), &"n".repeat(65), Platform::Linux, DeviceRole::Admin));
    let mut not_a_point = key(1);
    not_a_point[0] = 2;
    invalid(c.device_add(&not_a_point, "n", Platform::Linux, DeviceRole::Admin));
    invalid(c.rotate_device_key(&not_a_point, &[0; 64]));
    invalid(c.device_set([1; 16], DeviceChange::default()));
    invalid(c.device_set(
        [1; 16],
        DeviceChange {
            name: Some("x".repeat(65)),
            ..DeviceChange::default()
        },
    ));
    let long_url = format!("https://{}", "a".repeat(2041));
    invalid(c.service_set(ServiceKind::Relay, &long_url));
    invalid(c.service_set(ServiceKind::Relay, "https://a b"));
    invalid(c.service_set(ServiceKind::Relay, ""));
    invalid(c.push_target([1; 16], &long_url, true));
    invalid(c.grant_deposit(ServiceKind::Relay, &"g".repeat(2049)));
    invalid(c.join_deposit([1; 16], &[0; 257]));
    invalid(c.join_deposit([1; 16], &[]));
    invalid(c.managed_apply(&"a".repeat((1 << 20) - 2)).map(drop));
    invalid(
        c.pair(&PairArgs {
            inv_id: [1; 16],
            name: "n".repeat(65),
            platform: Platform::Linux,
            install_id: [0; 16],
            proof: Secret([0; 32]),
        })
        .map(drop),
    );
    // The credential is in no error.
    let e = c
        .service_set(ServiceKind::Relay, "https://TESTKEY-zzz@a b")
        .unwrap_err();
    assert!(!format!("{e} {e:?}").contains("TESTKEY"), "{e:?}");
    // Still up.
    assert_eq!(c.daemon_info().unwrap().install_id, [8; 16]);
    drop(c);
    let seen = h.join().unwrap();
    assert_eq!(
        seen,
        vec![ControlMsg::DaemonInfo],
        "only the last request was sent"
    );
}

#[test]
fn the_daemons_errors_come_back_typed() {
    let (mut c, _h) = serving6(ALL6, false, |m| match m {
        ControlMsg::ServiceSet { .. } => Some(wire(&error(ErrorCode::Forbidden, "network peer"))),
        ControlMsg::TicketRenew => Some(wire(&error(ErrorCode::Unsupported, "no broker"))),
        ControlMsg::ManagedApply { .. } => Some(wire(&error(
            ErrorCode::Invalid,
            "line 3: unknown key\u{1b}",
        ))),
        _ => None,
    });
    let code = |r: Result<(), RequestError>| match r {
        Err(RequestError::Client(ClientError::Daemon { code, message })) => (code, message),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        code(c.service_set(ServiceKind::Relay, "https://x")).0,
        ErrorCode::Forbidden
    );
    assert_eq!(code(c.ticket_renew().map(drop)).0, ErrorCode::Unsupported);
    assert_eq!(
        code(c.managed_apply("[notify]").map(drop)),
        (ErrorCode::Invalid, "line 3: unknown key".to_owned())
    );
}

#[test]
fn a_non_admin_gets_daemon_info_without_the_admin_fields() {
    let (mut c, _h) = serving6(ALL6, false, |m| {
        matches!(m, ControlMsg::DaemonInfo).then(|| {
            wire(&ControlMsg::DaemonInfoReply {
                app_version: "1".into(),
                daemon_key_id: None,
                install_id: [1; 16],
                listen: None,
                broker: None,
                counters: None,
            })
        })
    });
    assert!(!c.server().admin);
    let i = c.daemon_info().unwrap();
    assert_eq!((i.listen, i.broker, i.counters), (None, None, None));
}

#[test]
fn a_non_admin_gets_its_own_device_entry() {
    let (mut c, _h) = serving6(ALL6, false, |m| {
        matches!(m, ControlMsg::DevicesList).then(|| {
            wire(&ControlMsg::Devices {
                devices: vec![device(1, true)],
            })
        })
    });
    assert_eq!(c.devices().unwrap().len(), 1);
}

// ------------------------------------------------------------- unpaired

#[test]
fn an_unpaired_connection_sends_only_the_pair_request() {
    let (mut c, h) = serving_unpaired(ALL6, answers);
    assert!(c.is_unpaired());
    assert!(matches!(c.daemon_info(), Err(RequestError::Unpaired)));
    assert!(matches!(c.devices(), Err(RequestError::Unpaired)));
    assert!(matches!(
        c.service_status(ServiceKind::Relay),
        Err(RequestError::Unpaired)
    ));
    assert!(matches!(
        c.list(false),
        Err(ClientError::Unsupported(w)) if w.contains("unpaired")
    ));
    assert!(matches!(
        c.subscribe_events(vec!["*".into()]),
        Err(ClientError::Unsupported(_))
    ));
    let p = c
        .pair(&PairArgs {
            inv_id: [1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            name: "pho\u{1b}ne".into(),
            platform: Platform::Android,
            install_id: [7; 16],
            proof: Secret([0xA5; 32]),
        })
        .unwrap();
    assert_eq!(p.role, DeviceRole::Admin);
    assert_eq!(p.daemon_name, "workbox");
    assert_eq!(p.host_label, "remotehost");
    assert_eq!(p.daemon_key_id, Some(daemon_key_id()));
    assert_eq!(p.notify_epoch, 1);
    assert_eq!(p.ticket.as_ref().unwrap().expose().to_vec(), ticket());
    assert!(!c.is_unpaired());
    assert!(c.server().admin);
    assert_eq!(c.server().role_ceiling, Role::ReadWrite);
    // An ordinary connection now.
    c.daemon_info().unwrap();
    drop(c);
    let seen = h.join().unwrap();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(
        seen[0],
        ControlMsg::PairRequest {
            inv_id: [1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            name: "phone".into(),
            platform: Platform::Android,
            install_id: [7; 16],
            proof: [0xA5; 32],
        }
    );
}

#[test]
fn pair_over_is_one_call_and_a_read_only_role_lowers_the_ceiling() {
    let (t, mut d) = support::pair();
    let h = std::thread::spawn(move || {
        phase6_support::accept6(&mut d, ALL6, false);
        let m = d.recv_control(std::time::Duration::from_secs(5), |c| {
            matches!(c, ControlMsg::PairRequest { .. })
        });
        assert!(m.is_some());
        d.control(paired(DeviceRole::ReadOnly));
        d
    });
    let (c, p) = crabitty_session_client::Connection::pair_over(
        t,
        support::hello(),
        support::timing(),
        &PairArgs {
            inv_id: [1; 16],
            name: "tablet".into(),
            platform: Platform::Ios,
            install_id: [2; 16],
            proof: Secret([3; 32]),
        },
    )
    .unwrap();
    assert_eq!(p.role, DeviceRole::ReadOnly);
    assert!(!c.server().admin);
    assert_eq!(c.server().role_ceiling, Role::ReadOnly);
    let _d = h.join().unwrap();
}

#[test]
fn a_failed_proof_is_forbidden() {
    let (mut c, _h) = serving_unpaired(ALL6, |m| {
        matches!(m, ControlMsg::PairRequest { .. })
            .then(|| wire(&error(ErrorCode::Forbidden, "proof")))
    });
    let e = c
        .pair(&PairArgs {
            inv_id: [1; 16],
            name: "x".into(),
            platform: Platform::Linux,
            install_id: [2; 16],
            proof: Secret([3; 32]),
        })
        .unwrap_err();
    assert!(
        matches!(
            e,
            RequestError::Client(ClientError::Daemon {
                code: ErrorCode::Forbidden,
                ..
            })
        ),
        "{e:?}"
    );
    assert!(c.is_unpaired());
}

// -------------------------------------------------------------- notices

#[test]
fn rotation_and_epoch_notices_are_kept_for_the_caller() {
    let (mut c, _h) = serving6(ALL6, true, |m| {
        matches!(m, ControlMsg::DaemonInfo).then(|| {
            let mut b = wire(&ControlMsg::DaemonRotation {
                next_public: key(9).to_vec(),
                sig_old: vec![1; 64],
                sig_next: vec![2; 64],
            });
            b.extend(wire(&ControlMsg::NotifyEpoch { epoch: 4 }));
            b.extend(answers(m).unwrap());
            b
        })
    });
    c.daemon_info().unwrap();
    assert_eq!(
        c.take_notices(),
        vec![
            DaemonNotice::Rotation {
                next_public: key(9),
                sig_old: [1; 64],
                sig_next: [2; 64]
            },
            DaemonNotice::NotifyEpoch(4)
        ]
    );
    assert!(c.take_notices().is_empty());
}

// ------------------------------------------------------------- secrets

#[test]
fn secrets_never_reach_debug() {
    let (mut c, _h) = serving6(ALL6, true, answers);
    let inv = c.invite(InviteParams::default()).unwrap();
    let t = c.ticket_renew().unwrap();
    let w = c.join_fetch([1; 16]).unwrap();
    let d = format!("{inv:?} {t:?} {w:?}");
    assert!(!d.contains("SECRETSECRET"), "{d}");
    assert!(!d.contains("94, 94"), "the invitation secret: {d}");
    assert!(!d.contains("104, 105"), "the ticket: {d}");
    assert!(!d.contains("119, 119"), "the join wrap: {d}");
    let dd = crabitty_session_client::DialDialer {
        local: crabitty_session_transport::Endpoint {
            path: "/run/x".into(),
        },
        target: crabitty_session_proto::msg::DialTarget::Broker {
            url: "https://b".into(),
            routing_id: [1; 16],
            daemon_key: daemon_key(),
            ticket: ticket(),
        },
    };
    let d = format!("{dd:?}");
    assert!(!d.contains("104, 105"), "{d}");
}

#[test]
fn invite_paths_follow_the_request() {
    // Only TLS asked for: the daemon's answer has no broker route.
    let (mut c, _h) = serving6(ALL6, true, |m| {
        matches!(m, ControlMsg::InviteCreate { .. }).then(|| {
            let ControlMsg::Invitation {
                inv_id,
                secret,
                expires_ms,
                endpoints,
                uri,
                ..
            } = invitation()
            else {
                unreachable!()
            };
            wire(&ControlMsg::Invitation {
                inv_id,
                secret,
                expires_ms,
                endpoints,
                broker: None,
                uri,
            })
        })
    });
    let inv = c
        .invite(InviteParams {
            via: InviteVia {
                tls: true,
                broker: false,
            },
            role: DeviceRole::Admin,
            ttl_s: 600,
            join: true,
        })
        .unwrap();
    assert!(inv.broker.is_none());
}

#[test]
fn the_fingerprint_is_sha256_and_unpadded_base64_of_the_key_id() {
    let id: [u8; 16] = core::array::from_fn(|i| i as u8);
    assert_eq!(fingerprint(&id), "SHA256:AAECAwQFBgcICQoLDA0ODw");
    let f = fingerprint(&daemon_key_id());
    assert_eq!(f.len(), 29);
    assert!(f.starts_with("SHA256:") && !f.ends_with('='));
}
