//! The request wrappers added after Phase 6: `known_daemons`,
//! `rotate_own_key`, `broker_link_status` and `join_mint`, each against a
//! scripted daemon, with their hostile answers.

mod phase6_support;
mod support;

use hermitty_session_client::RequestError;
use hermitty_session_proto::msg::{
    BrokerState, ControlMsg, DeviceRole, KeyChange, KnownDaemonInfo, KnownRoute, NamedLimit,
    OwnKeyOutcome, OwnKeyResult,
};
use phase6_support::{ALL6, is_protocol, serving6, wire};

fn key(b: u8) -> Vec<u8> {
    let mut k = vec![b; 65];
    k[0] = 4;
    k
}

fn known() -> KnownDaemonInfo {
    KnownDaemonInfo {
        daemon_key: key(9),
        next_key_id: None,
        name: "build\u{1b}box".into(),
        endpoints: vec!["100.64.0.7:7420".into()],
        broker: Some(KnownRoute {
            url: "https://broker.example".into(),
            routing_id: [3; 16],
        }),
        role: DeviceRole::ReadWrite,
        key_changed: Some(KeyChange {
            presented_key_id: Some([4; 16]),
            at_ms: 5,
        }),
    }
}

fn cooperative(c: &ControlMsg) -> Option<Vec<u8>> {
    use ControlMsg as C;
    let r = match c {
        C::KnownDaemons => C::KnownDaemonList {
            daemons: vec![known()],
        },
        C::RotateOwnKey { finish } => C::OwnKeyRotation {
            current_key_id: [1; 16],
            next_key_id: (!finish).then_some([2; 16]),
            results: vec![OwnKeyResult {
                daemon_key_id: [5; 16],
                name: "a\u{7}b".into(),
                outcome: OwnKeyOutcome::Unreachable {
                    reason: "no route\u{1b}".into(),
                },
            }],
            finished: *finish,
        },
        C::BrokerLinkStatus => C::BrokerLinkStatusReply {
            state: BrokerState::Registered {
                routing_id: [6; 16],
            },
            limits: vec![NamedLimit {
                name: "max_devices".into(),
                value: 64,
            }],
            last_refusal: Some(("busy\u{1b}".into(), Some("max_conns".into()))),
            error: None,
        },
        C::JoinMint { .. } => C::JoinMinted {
            secret: vec![7; 32],
            wrap: vec![8; 61],
        },
        _ => return None,
    };
    Some(wire(&r))
}

#[test]
fn the_post6_wrappers_get_their_typed_answers() {
    let (mut c, h) = serving6(ALL6, true, cooperative);
    let k = c.known_daemons().unwrap();
    assert_eq!(k.len(), 1);
    let d = &k[0];
    assert_eq!(d.key_id, hermitty_session_client::key_id(&key(9)));
    assert_eq!(d.name, "buildbox");
    assert_eq!(d.key_changed, Some((Some([4; 16]), 5)));
    assert!(matches!(
        d.direct(),
        Some(hermitty_session_proto::msg::DialTarget::Tls { .. })
    ));
    match d.hosted() {
        Some(hermitty_session_proto::msg::DialTarget::Broker {
            routing_id, ticket, ..
        }) => {
            assert_eq!(routing_id, [3; 16]);
            assert!(ticket.is_empty());
        }
        t => panic!("{t:?}"),
    }
    let r = c.rotate_own_key(false).unwrap();
    assert_eq!(r.next_key_id, Some([2; 16]));
    assert_eq!(r.results[0].1, "ab");
    assert_eq!(
        r.results[0].2,
        OwnKeyOutcome::Unreachable {
            reason: "no route".into()
        }
    );
    assert!(c.rotate_own_key(true).unwrap().finished);
    let s = c.broker_link_status().unwrap();
    assert_eq!(s.limits, vec![("max_devices".to_owned(), 64)]);
    assert_eq!(
        s.last_refusal,
        Some(("busy".to_owned(), Some("max_conns".to_owned())))
    );
    let j = c.join_mint([9; 16]).unwrap();
    assert_eq!(j.secret.expose(), &[7; 32]);
    assert!(!format!("{j:?}").contains("7, 7"));
    drop(c);
    let seen = h.join().unwrap();
    for m in [
        ControlMsg::KnownDaemons,
        ControlMsg::RotateOwnKey { finish: true },
        ControlMsg::BrokerLinkStatus,
        ControlMsg::JoinMint { inv_id: [9; 16] },
    ] {
        assert!(seen.contains(&m), "{m:?}");
    }
}

#[test]
fn a_known_daemon_whose_key_is_not_a_point_closes() {
    let (mut c, _h) = serving6(ALL6, true, |c| match c {
        ControlMsg::KnownDaemons => {
            let mut d = known();
            d.daemon_key[0] = 2;
            Some(wire(&ControlMsg::KnownDaemonList { daemons: vec![d] }))
        }
        _ => None,
    });
    let r = c.known_daemons();
    assert!(r.as_ref().is_err_and(is_protocol), "{r:?}");
}

#[test]
fn an_empty_join_wrap_closes() {
    let (mut c, _h) = serving6(ALL6, true, |c| match c {
        ControlMsg::JoinMint { .. } => Some(wire(&ControlMsg::JoinMinted {
            secret: vec![1; 32],
            wrap: Vec::new(),
        })),
        _ => None,
    });
    let r = c.join_mint([1; 16]);
    assert!(
        matches!(r, Err(RequestError::Answer(_))) || r.as_ref().is_err_and(is_protocol),
        "{r:?}"
    );
}
