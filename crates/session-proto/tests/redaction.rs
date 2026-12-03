//! No secret in `Debug` (supporter-services threat model 9; J2): every
//! message that carries a secret is formatted with `{:?}` and `{:#?}`, alone
//! and inside [`Message`], and none of its canaries appears, nor any 8-byte
//! piece of one (as text, as the decimal list a derived `Debug` prints, or
//! as hex). The wire is untouched: the golden fixtures pin the bytes.

use crabitty_session_proto::Message;
use crabitty_session_proto::msg::{
    Area, AttachParams, BrokerRoute, ControlMsg, DeviceRole, DialTarget, PairTarget, Platform,
    Presence, Role, ServiceKind, SessionTarget, Subscription, ViewMode, WatchGranted,
};
use crabitty_session_proto::token::TokenValue;

/// Distinct, non-repeating bytes for canary `n` (no 8-byte window occurs
/// anywhere else in a message).
fn bytes(n: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| {
            let i = u8::try_from(i % 251).unwrap();
            n.wrapping_mul(71)
                .wrapping_add(i.wrapping_mul(29))
                .wrapping_add(0x5B)
        })
        .collect()
}

fn arr<const N: usize>(n: u8) -> [u8; N] {
    bytes(n, N).try_into().unwrap()
}

/// A text canary: letters no other field of these samples uses.
fn text(n: u8) -> String {
    let alphabet = b"QZXJVKWqzxjvkw";
    (0..40)
        .map(|i| {
            let k = (usize::from(n) * 7 + i * 3 + i * i) % alphabet.len();
            char::from(alphabet[k])
        })
        .collect()
}

struct Canaries {
    bytes: Vec<Vec<u8>>,
    texts: Vec<String>,
}

impl Canaries {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            texts: Vec::new(),
        }
    }
    fn b(&mut self, n: u8, len: usize) -> Vec<u8> {
        let v = bytes(n, len);
        self.bytes.push(v.clone());
        v
    }
    fn a<const N: usize>(&mut self, n: u8) -> [u8; N] {
        let v = arr::<N>(n);
        self.bytes.push(v.to_vec());
        v
    }
    fn t(&mut self, n: u8) -> String {
        let s = text(n);
        self.texts.push(s.clone());
        s
    }

    /// Panics if `out` shows any canary or any 8-byte piece of one.
    fn assert_absent(&self, what: &str, out: &str) {
        for c in &self.texts {
            for w in c.as_bytes().windows(8) {
                let w = std::str::from_utf8(w).unwrap();
                assert!(!out.contains(w), "{what}: text canary piece {w:?} in {out}");
            }
        }
        for c in &self.bytes {
            for w in c.windows(8) {
                let list = format!("{w:?}");
                let inner = &list[1..list.len() - 1];
                assert!(!out.contains(inner), "{what}: byte canary {inner} in {out}");
                let hex: String = w.iter().map(|b| format!("{b:02x}")).collect();
                assert!(!out.contains(&hex), "{what}: hex canary in {out}");
                assert!(
                    !out.contains(&hex.to_uppercase()),
                    "{what}: hex canary in {out}"
                );
            }
        }
    }
}

fn params(c: &mut Canaries) -> AttachParams {
    AttachParams {
        role: Role::ReadWrite,
        view: ViewMode::Follow,
        area: Area { cols: 80, rows: 24 },
        cell_px: (0, 0),
        subscribe: Subscription::Visible,
        presence: Presence::default(),
        resume_token: c.a::<16>(40),
        resume: None,
    }
}

/// Every message that carries a secret, with canaries in each secret.
#[allow(clippy::too_many_lines)]
fn secret_messages(c: &mut Canaries) -> Vec<ControlMsg> {
    use ControlMsg as C;
    let ticket = |c: &mut Canaries, n| c.b(n, 106);
    vec![
        C::PairRequest {
            inv_id: [1; 16],
            name: "phone".into(),
            platform: Platform::Android,
            install_id: [2; 16],
            proof: c.a::<32>(1),
        },
        C::Paired {
            role: DeviceRole::ReadWrite,
            daemon_name: "host".into(),
            notify_epoch: 1,
            ticket: Some(ticket(c, 2)),
        },
        C::Invitation {
            inv_id: [3; 16],
            secret: c.a::<32>(3),
            expires_ms: 1,
            endpoints: vec!["100.64.0.1:7420".into()],
            broker: Some(BrokerRoute {
                url: format!("https://{}@broker.example", c.t(4)),
                routing_id: [4; 16],
                ticket: ticket(c, 5),
            }),
            uri: c.t(6),
        },
        C::JoinDeposit {
            inv_id: [3; 16],
            wrap: c.b(7, 93),
        },
        C::JoinWrap { wrap: c.b(8, 93) },
        C::TicketIssued {
            ticket: ticket(c, 9),
            broker_url: format!("https://{}@broker.example", c.t(10)),
        },
        C::Dial {
            target: DialTarget::Broker {
                url: format!("https://{}@broker.example", c.t(11)),
                routing_id: [5; 16],
                daemon_key: vec![4; 65],
                ticket: ticket(c, 12),
            },
        },
        C::ServiceSet {
            service: ServiceKind::Relay,
            url: format!("https://TESTKEY-{}@relay.example/x", c.t(13)),
        },
        C::GrantDeposit {
            service: ServiceKind::Tunnel,
            grant: c.t(14),
        },
        C::PairVia {
            target: PairTarget::Uri { uri: c.t(15) },
            name: "desk".into(),
            platform: Platform::Linux,
            expect_key_id: None,
        },
        C::PairVia {
            target: PairTarget::ShortCode {
                endpoint: "100.64.0.1:7420".into(),
                short_code: c.t(16),
            },
            name: "desk".into(),
            platform: Platform::Linux,
            expect_key_id: Some([6; 16]),
        },
        C::RecoveryCode {
            recovery_code: c.t(17),
        },
        C::SyncInviteUri { uri: c.t(23) },
        C::SyncJoin { uri: c.t(24) },
        // After Phase 6: the join secret and wrap handed to `pair -H --join`.
        C::JoinMinted {
            secret: c.b(25, 32),
            wrap: c.b(26, 61),
        },
        // Phase 5 secrets too.
        C::SecretSet {
            name: "webhook".into(),
            value: c.b(18, 48),
        },
        C::RelayEnroll {
            url: "https://relay.example".into(),
            token: c.t(19),
        },
        C::RelayEnroll {
            url: format!("https://{}@relay.example", c.t(20)),
            token: String::new(),
        },
        C::WatchGranted(WatchGranted {
            handle: [7; 16],
            k_notify: c.a::<32>(21),
            relay_url: "https://relay.example".into(),
            host_id: "0123456789abcdef".into(),
            host_label: "host".into(),
            deadline_s: 60,
        }),
        C::WatchInstall {
            granted: WatchGranted {
                handle: [8; 16],
                k_notify: c.a::<32>(22),
                relay_url: "https://relay.example".into(),
                host_id: "0123456789abcdef".into(),
                host_label: "host".into(),
                deadline_s: 60,
            },
        },
        C::Attach {
            target: SessionTarget::Name("s".into()),
            params: params(c),
        },
        // Control tokens: redacted by their type, whatever the field.
        C::ControlOpen {
            session: SessionTarget::Name("s".into()),
            token: Some(TokenValue::from_bytes(c.a::<32>(40))),
            want: crabitty_session_proto::control::Rights(1),
            label: "a bot".into(),
        },
        C::TokenMinted {
            name: "build-bot".into(),
            token: TokenValue::from_bytes(c.a::<32>(41)),
            expires_ms: 1,
        },
        // A window's environment: names and values alike.
        C::ClientEnv {
            vars: vec![(c.t(42), c.t(43))],
        },
    ]
}

#[test]
fn debug_never_shows_a_secret() {
    let mut c = Canaries::new();
    let all = secret_messages(&mut c);
    assert!(c.bytes.len() + c.texts.len() >= 20);
    for m in &all {
        for out in [format!("{m:?}"), format!("{m:#?}")] {
            c.assert_absent("ControlMsg", &out);
            assert!(out.contains("<redacted>"), "{out}");
        }
        let wrapped = Message::Control(m.clone());
        for out in [format!("{wrapped:?}"), format!("{wrapped:#?}")] {
            c.assert_absent("Message", &out);
        }
    }
    // A list of them, and the nested types on their own.
    c.assert_absent("all", &format!("{all:?}"));
    for m in &all {
        match m {
            ControlMsg::Invitation {
                broker: Some(b), ..
            } => c.assert_absent("BrokerRoute", &format!("{b:?}")),
            ControlMsg::Dial { target } => c.assert_absent("DialTarget", &format!("{target:#?}")),
            ControlMsg::PairVia { target, .. } => {
                c.assert_absent("PairTarget", &format!("{target:?}"));
            }
            ControlMsg::WatchInstall { granted } => {
                c.assert_absent("WatchGranted", &format!("{granted:?}"));
            }
            ControlMsg::Attach { params, .. } => {
                c.assert_absent("AttachParams", &format!("{params:?}"));
            }
            _ => {}
        }
    }
}

/// The search finds a canary when it is there (the test is not blind).
#[test]
fn the_canary_search_finds_what_it_looks_for() {
    let mut c = Canaries::new();
    let b = c.b(1, 32);
    let t = c.t(2);
    let found = |out: &str| std::panic::catch_unwind(|| c.assert_absent("probe", out)).is_err();
    assert!(found(&format!("{:?}", &b[3..11])));
    assert!(found(&t[5..13]));
    let hex: String = b[10..18].iter().map(|x| format!("{x:02x}")).collect();
    assert!(found(&hex));
    assert!(!found("nothing secret here"));
}

/// A token's name is not secret: it stays readable where a token's value
/// would not be.
#[test]
fn a_token_name_stays_readable() {
    let m = ControlMsg::ControlNotice {
        session: crabitty_session_proto::ids::SessionId(1),
        controls: vec![crabitty_session_proto::control::ControlInfo {
            control: 2,
            label: "a bot".into(),
            pid: None,
            uid: None,
            transport: crabitty_session_proto::control::ControlTransport::Local,
            rights: crabitty_session_proto::control::Rights(
                crabitty_session_proto::control::Rights::READS,
            ),
            token: Some("build-bot".into()),
            opened_ms: 0,
            writes: 0,
            last_write_ms: None,
            who: Some("dana".into()),
        }],
    };
    assert!(format!("{m:?}").contains("token: Some(\"build-bot\")"));
    // Nor is the name of the account or device behind a connection.
    assert!(format!("{m:?}").contains("who: Some(\"dana\")"));
    let m = ControlMsg::TokenMinted {
        name: "build-bot".into(),
        token: TokenValue::from_bytes([0xAB; 32]),
        expires_ms: 0,
    };
    let out = format!("{m:?}");
    assert!(
        out.contains("name: \"build-bot\", token: <redacted>"),
        "{out}"
    );
}

/// What is not secret stays readable: names, ids, URLs without userinfo,
/// and the shape of a derived `Debug`.
#[test]
fn debug_keeps_what_is_not_secret() {
    let m = ControlMsg::PushTarget {
        push_id: [9; 16],
        relay_url: "https://relay.example".into(),
        enabled: true,
    };
    assert_eq!(
        format!("{m:?}"),
        "PushTarget { push_id: [9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9], \
         relay_url: \"https://relay.example\", enabled: true }"
    );
    assert_eq!(format!("{:?}", ControlMsg::TicketRenew), "TicketRenew");
    let p = ControlMsg::PairRequest {
        inv_id: [1; 16],
        name: "phone".into(),
        platform: Platform::Android,
        install_id: [2; 16],
        proof: [3; 32],
    };
    let out = format!("{p:#?}");
    assert!(out.contains("PairRequest {\n"), "{out}");
    assert!(out.contains("name: \"phone\""), "{out}");
    assert!(out.contains("platform: Android"), "{out}");
    assert!(out.contains("proof: <redacted>"), "{out}");
    assert_eq!(
        format!(
            "{:?}",
            ControlMsg::DeviceSet {
                key_id: [0; 16],
                name: None,
                role: Some(DeviceRole::Admin),
                expires_ms: Some(None),
            }
        ),
        "DeviceSet { key_id: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], \
         name: None, role: Some(Admin), expires_ms: Some(None) }"
    );
}
