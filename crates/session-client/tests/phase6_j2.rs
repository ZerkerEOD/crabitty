//! The J2 request wrappers (supporter-services 6.4 as amended at J2):
//! `pair_via` in both forms, `rotate_daemon_key`, `sync_now`, `sync_rotate`
//! and `sync_recovery`, each against a scripted daemon, with their local
//! refusals and hostile answers.

mod phase6_support;
mod support;

use hermitty_session_client::{PairTarget, PairedVia, RequestError, SecretText};
use hermitty_session_proto::features;
use hermitty_session_proto::msg::{
    ControlMsg, DeviceRole, ErrorCode, PairTarget as WireTarget, Platform, RotationStep,
};
use phase6_support::{ALL6, error, is_protocol, serving6, wire};

fn cooperative(c: &ControlMsg) -> Option<Vec<u8>> {
    use ControlMsg as C;
    let r = match c {
        C::PairVia {
            expect_key_id: None,
            target: WireTarget::ShortCode { .. },
            ..
        } => C::PairViaCheck {
            daemon_key_id: [7; 16],
        },
        C::PairVia { .. } => C::PairedVia {
            daemon_key_id: [7; 16],
            daemon_name: "build\u{1b}-box".into(),
            role: DeviceRole::ReadWrite,
        },
        C::RotateDaemonKey { step } => C::DaemonKeyRotation {
            current_key_id: [1; 16],
            next_key_id: (*step != RotationStep::Status).then_some([2; 16]),
            announced_ms: (*step != RotationStep::Status).then_some(5),
            acked: 1,
            devices: 2,
            due: false,
        },
        C::SyncNow | C::SyncRotate | C::SyncJoin { .. } | C::RotateRoute => C::Done,
        C::SyncInvite => C::SyncInviteUri {
            uri: "join-uri-text".into(),
        },
        C::SyncRecovery => C::RecoveryCode {
            recovery_code: "ABCDE-FGHJK".into(),
        },
        _ => return None,
    };
    Some(wire(&r))
}

#[test]
fn pair_via_in_both_forms() {
    let (mut c, h) = serving6(ALL6, true, cooperative);
    let uri = PairTarget::Uri(SecretText("  pair-uri-text \n".into()));
    let p = c.pair_via(&uri, "desk", Platform::Linux, None).unwrap();
    assert_eq!(
        p,
        PairedVia::Paired {
            daemon_key_id: [7; 16],
            daemon_name: "build-box".into(),
            role: DeviceRole::ReadWrite,
        }
    );
    let short = PairTarget::ShortCode {
        endpoint: "100.64.0.7:7420".into(),
        code: SecretText("0123A-BCDEF".into()),
    };
    // First step: the key to compare; then the confirmed request.
    let check = c.pair_via(&short, "desk", Platform::Linux, None).unwrap();
    assert_eq!(
        check,
        PairedVia::Check {
            daemon_key_id: [7; 16]
        }
    );
    let p = c
        .pair_via(&short, "desk", Platform::Linux, Some([7; 16]))
        .unwrap();
    assert!(matches!(p, PairedVia::Paired { .. }));
    // Debug of the target never shows the secrets.
    let d = format!("{uri:?} {short:?}");
    assert!(!d.contains("pair-uri-text") && !d.contains("0123A"), "{d}");
    drop(c);
    let seen = h.join().unwrap();
    assert!(seen.contains(&ControlMsg::PairVia {
        target: WireTarget::Uri {
            uri: "pair-uri-text".into()
        },
        name: "desk".into(),
        platform: Platform::Linux,
        expect_key_id: None,
    }));
}

#[test]
fn pair_via_refuses_bad_input_and_hostile_answers() {
    let (mut c, _h) = serving6(ALL6, true, cooperative);
    for t in [
        PairTarget::Uri(SecretText(String::new())),
        PairTarget::Uri(SecretText("a b".into())),
        PairTarget::Uri(SecretText("u".repeat(1025))),
        PairTarget::ShortCode {
            endpoint: "e".repeat(256),
            code: SecretText("c".into()),
        },
        PairTarget::ShortCode {
            endpoint: "h:1".into(),
            code: SecretText("c".repeat(65)),
        },
    ] {
        assert!(matches!(
            c.pair_via(&t, "desk", Platform::Linux, None),
            Err(RequestError::Invalid(_))
        ));
    }
    // A daemon that pairs with another key than the one confirmed.
    let (mut c, _h) = serving6(ALL6, true, |m| match m {
        ControlMsg::PairVia { .. } => Some(wire(&ControlMsg::PairedVia {
            daemon_key_id: [9; 16],
            daemon_name: "x".into(),
            role: DeviceRole::ReadOnly,
        })),
        _ => None,
    });
    let r = c.pair_via(
        &PairTarget::Uri(SecretText("u".into())),
        "desk",
        Platform::Linux,
        Some([7; 16]),
    );
    assert!(r.as_ref().is_err_and(is_protocol), "{r:?}");
    // A key check after the key was confirmed.
    let (mut c, _h) = serving6(ALL6, true, |m| match m {
        ControlMsg::PairVia { .. } => Some(wire(&ControlMsg::PairViaCheck {
            daemon_key_id: [7; 16],
        })),
        _ => None,
    });
    let r = c.pair_via(
        &PairTarget::Uri(SecretText("u".into())),
        "desk",
        Platform::Linux,
        Some([7; 16]),
    );
    assert!(r.as_ref().is_err_and(is_protocol), "{r:?}");
}

#[test]
fn rotation_and_sync_commands_get_their_typed_answers() {
    let (mut c, h) = serving6(ALL6, true, cooperative);
    let s = c.rotate_daemon_key(RotationStep::Status).unwrap();
    assert_eq!((s.next_key_id, s.acked, s.devices), (None, 1, 2));
    let b = c.rotate_daemon_key(RotationStep::Begin).unwrap();
    assert_eq!(b.next_key_id, Some([2; 16]));
    c.rotate_daemon_key(RotationStep::Switch { force: true })
        .unwrap();
    c.sync_now().unwrap();
    c.sync_rotate().unwrap();
    let code = c.sync_recovery().unwrap();
    assert_eq!(code.expose(), "ABCDE-FGHJK");
    assert!(!format!("{code:?}").contains("ABCDE"));
    // J3: `sync invite`, `sync join`, `devices rotate-route`.
    let invite = c.sync_invite().unwrap();
    assert_eq!(invite.expose(), "join-uri-text");
    assert!(!format!("{invite:?}").contains("join-uri"));
    c.sync_join(&SecretText("join-uri-text".into())).unwrap();
    c.rotate_route().unwrap();
    drop(c);
    let seen = h.join().unwrap();
    for m in [
        ControlMsg::SyncNow,
        ControlMsg::SyncRotate,
        ControlMsg::SyncRecovery,
        ControlMsg::RotateDaemonKey {
            step: RotationStep::Switch { force: true },
        },
        ControlMsg::SyncInvite,
        ControlMsg::SyncJoin {
            uri: "join-uri-text".into(),
        },
        ControlMsg::RotateRoute,
    ] {
        assert!(seen.contains(&m), "{m:?}");
    }
}

#[test]
fn a_rotation_answer_that_does_not_add_up_closes() {
    for bad in [
        ControlMsg::DaemonKeyRotation {
            current_key_id: [1; 16],
            next_key_id: None,
            announced_ms: None,
            acked: 3,
            devices: 2,
            due: true,
        },
        ControlMsg::DaemonKeyRotation {
            current_key_id: [1; 16],
            next_key_id: Some([2; 16]),
            announced_ms: None,
            acked: 0,
            devices: 0,
            due: false,
        },
        ControlMsg::DaemonKeyRotation {
            current_key_id: [1; 16],
            next_key_id: Some([1; 16]),
            announced_ms: Some(1),
            acked: 0,
            devices: 0,
            due: false,
        },
    ] {
        let (mut c, _h) = serving6(ALL6, true, move |m| match m {
            ControlMsg::RotateDaemonKey { .. } => Some(wire(&bad)),
            _ => None,
        });
        let r = c.rotate_daemon_key(RotationStep::Status);
        assert!(r.as_ref().is_err_and(is_protocol), "{r:?}");
    }
    // An empty or unprintable recovery code.
    for bad in ["", "a b"] {
        let (mut c, _h) = serving6(ALL6, true, move |m| match m {
            ControlMsg::SyncRecovery => Some(wire(&ControlMsg::RecoveryCode {
                recovery_code: bad.into(),
            })),
            _ => None,
        });
        let r = c.sync_recovery();
        assert!(r.as_ref().is_err_and(is_protocol), "{r:?}");
    }
}

#[test]
fn the_j2_requests_need_their_feature_bits() {
    let (mut c, _h) = serving6(features::SERVICES, true, cooperative);
    assert!(matches!(
        c.rotate_daemon_key(RotationStep::Status),
        Err(RequestError::Unsupported(_))
    ));
    assert!(matches!(
        c.pair_via(
            &PairTarget::Uri(SecretText("u".into())),
            "d",
            Platform::Linux,
            None
        ),
        Err(RequestError::Unsupported(_))
    ));
    assert!(matches!(c.sync_now(), Err(RequestError::Unsupported(_))));
    assert!(matches!(
        c.sync_recovery(),
        Err(RequestError::Unsupported(_))
    ));
    // A daemon without the agent answers Unsupported (a Daemon error).
    let (mut c, _h) = serving6(ALL6, true, |m| match m {
        ControlMsg::SyncNow => Some(wire(&error(ErrorCode::Unsupported, "no sync agent"))),
        _ => None,
    });
    assert!(matches!(c.sync_now(), Err(RequestError::Client(_))));
}
