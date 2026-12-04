//! Wiping of the secrets this crate copies (mobile spec 18.4; the Phase 6
//! finding that the wrappers' copies into `ControlMsg` were never
//! overwritten).
//!
//! A wrapper copies a caller's secret (a pairing URI, a short code, a
//! proof, a join wrap, a service URL with its credential, a grant, a
//! channel secret, a broker ticket) into the request it sends. That copy
//! travels to the writer thread, which overwrites it once the encoder has
//! taken the bytes ([`wipe`]), and overwrites its frame buffer when the
//! encoder is idle again. The answer validators overwrite the received
//! vectors they copy into fixed-size secrets (`phase6::take_array`), and
//! [`crate::Secret`] overwrites itself on drop.
//!
//! What stays: the encoder's transient copy of the body (session-proto's
//! `Encoder` owns it and frees it after framing) and the bytes in the
//! transport's own buffers; neither is reachable from here.

use crabitty_session_proto::Message;
use crabitty_session_proto::msg::{BrokerRoute, ControlMsg, DialTarget, PairTarget};
use zeroize::Zeroize;

/// Overwrites the secret fields of `m`; returns whether it held any.
pub(crate) fn wipe(m: &mut Message) -> bool {
    let Message::Control(c) = m else {
        return false;
    };
    wipe_control(c)
}

/// [`wipe`] for a control message.
pub(crate) fn wipe_control(c: &mut ControlMsg) -> bool {
    use ControlMsg as C;
    match c {
        // Requests the wrappers (or a caller of `control`) build.
        C::PairRequest { proof, .. } => proof.zeroize(),
        C::JoinDeposit { wrap, .. } => wrap.zeroize(),
        C::SecretSet { value, .. } => value.zeroize(),
        C::ServiceSet { url, .. } => url.zeroize(),
        C::GrantDeposit { grant, .. } => grant.zeroize(),
        C::SyncJoin { uri } => uri.zeroize(),
        C::PairVia { target, .. } => match target {
            PairTarget::Uri { uri } => uri.zeroize(),
            PairTarget::ShortCode { short_code, .. } => short_code.zeroize(),
        },
        C::Dial {
            target: DialTarget::Broker { ticket, .. },
        } => ticket.zeroize(),
        // A control token (session-control 6.2).
        C::ControlOpen { token: Some(t), .. } => t.zeroize(),
        // A window's environment: tokens and keys live there.
        C::ClientEnv { vars } => {
            for (k, v) in vars.iter_mut() {
                k.zeroize();
                v.zeroize();
            }
        }
        // A restored window's kept text: what was on its screens.
        C::NewSessionLayout2 { preludes, .. } => {
            for p in preludes.iter_mut() {
                p.zeroize();
            }
        }
        // Answers, for a caller that holds one (the validators move the
        // fields they keep).
        C::Invitation {
            secret,
            uri,
            broker,
            ..
        } => {
            secret.zeroize();
            uri.zeroize();
            if let Some(BrokerRoute { ticket, .. }) = broker {
                ticket.zeroize();
            }
        }
        C::Paired {
            ticket: Some(t), ..
        } => t.zeroize(),
        C::TicketIssued { ticket, .. } => ticket.zeroize(),
        C::JoinWrap { wrap } => wrap.zeroize(),
        C::RecoveryCode { recovery_code } => recovery_code.zeroize(),
        C::SyncInviteUri { uri } => uri.zeroize(),
        C::JoinMinted { secret, wrap } => {
            secret.zeroize();
            wrap.zeroize();
        }
        C::TokenMinted { token, .. } => token.zeroize(),
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_session_proto::msg::{Platform, ServiceKind};

    fn s(n: usize) -> String {
        "S".repeat(n)
    }

    /// Every secret-bearing kind loses its secret and keeps its shape
    /// (vectors and strings are cleared, arrays zeroed).
    #[test]
    fn every_secret_field_is_overwritten() {
        use ControlMsg as C;
        let route = || BrokerRoute {
            url: "https://b".into(),
            routing_id: [1; 16],
            ticket: vec![7; 106],
        };
        let mut all = vec![
            C::PairRequest {
                inv_id: [1; 16],
                name: "n".into(),
                platform: Platform::Linux,
                install_id: [2; 16],
                proof: [9; 32],
            },
            C::JoinDeposit {
                inv_id: [1; 16],
                wrap: vec![9; 40],
            },
            C::SecretSet {
                name: "k".into(),
                value: vec![9; 10],
            },
            C::ServiceSet {
                service: ServiceKind::Relay,
                url: s(20),
            },
            C::GrantDeposit {
                service: ServiceKind::Sync,
                grant: s(30),
            },
            C::SyncJoin { uri: s(12) },
            C::PairVia {
                target: PairTarget::Uri { uri: s(40) },
                name: "n".into(),
                platform: Platform::Linux,
                expect_key_id: None,
            },
            C::PairVia {
                target: PairTarget::ShortCode {
                    endpoint: "127.0.0.1:1".into(),
                    short_code: s(9),
                },
                name: "n".into(),
                platform: Platform::Linux,
                expect_key_id: None,
            },
            C::Dial {
                target: DialTarget::Broker {
                    url: "https://b".into(),
                    routing_id: [1; 16],
                    daemon_key: vec![4; 65],
                    ticket: vec![9; 106],
                },
            },
            C::Invitation {
                inv_id: [1; 16],
                secret: [9; 32],
                expires_ms: 1,
                endpoints: vec![],
                broker: Some(route()),
                uri: s(50),
            },
            C::Paired {
                role: crabitty_session_proto::msg::DeviceRole::ReadOnly,
                daemon_name: "d".into(),
                notify_epoch: 1,
                ticket: Some(vec![9; 106]),
            },
            C::TicketIssued {
                ticket: vec![9; 106],
                broker_url: "https://b".into(),
            },
            C::JoinWrap { wrap: vec![9; 60] },
            C::RecoveryCode {
                recovery_code: s(11),
            },
            C::SyncInviteUri { uri: s(30) },
            C::JoinMinted {
                secret: vec![9; 32],
                wrap: vec![9; 61],
            },
            C::ControlOpen {
                session: crabitty_session_proto::msg::SessionTarget::Name("w".into()),
                token: Some(crabitty_session_proto::token::TokenValue::from_bytes(
                    [9; 32],
                )),
                want: crabitty_session_proto::control::Rights::ALL,
                label: "l".into(),
            },
            C::TokenMinted {
                name: "n".into(),
                token: crabitty_session_proto::token::TokenValue::from_bytes([9; 32]),
                expires_ms: 1,
            },
        ];
        for c in &mut all {
            // `Debug` redacts these fields: the serialised form shows them.
            let marked = |c: &ControlMsg| {
                let b = postcard::to_stdvec(c).unwrap();
                b.windows(4)
                    .any(|w| w == b"SSSS" || w == [9; 4] || w == [7; 4])
            };
            assert!(marked(c), "{c:?}");
            assert!(wipe_control(c), "{c:?}");
            assert!(!marked(c), "a secret kept: {c:?}");
        }
    }

    #[test]
    fn messages_without_secrets_are_left_alone() {
        let mut m = Message::Control(ControlMsg::ListSessions { dormant: true });
        assert!(!wipe(&mut m));
        assert_eq!(
            m,
            Message::Control(ControlMsg::ListSessions { dormant: true })
        );
        let mut t = ControlMsg::Dial {
            target: DialTarget::Tls {
                addr: "127.0.0.1:1".into(),
                daemon_key: vec![4; 65],
            },
        };
        let before = t.clone();
        assert!(!wipe_control(&mut t));
        assert_eq!(t, before);
    }
}
