//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain
//! (docs/specs/supporter-services.md 23.4; `just fuzz-regressions`).
//! `write_seeds` (ignored) regenerates the seeds of `answers` and
//! `dial_preamble`. The body of `windows_pipe_names` is
//! `pipe_names_fuzz_body/mod.rs` beside this file, which the fuzz binary
//! includes; its seeds are text files written by hand.
//!
//! Broken, this shows a committed input on which a target's body panics
//! or breaks one of the rules it checks, or a target without seeds.

mod pipe_names_fuzz_body;

use std::path::Path;

use crabitty_session_proto::msg::{
    BrokerRoute, BrokerState, ControlMsg, DaemonCounters, DeviceInfo, DeviceRole, ErrorAbout,
    ErrorCode, KnownDaemonInfo, LimitSummary, NamedLimit, OwnKeyOutcome, OwnKeyResult, Platform,
    Role, ServiceKind, ServiceState, SyncStatusInfo,
};
use crabitty_session_proto::{Encoder, MIN_MAX_FRAME, Message, features};

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("answers", crabitty_session_client::fuzz::answers),
    (
        "dial_preamble",
        crabitty_session_client::fuzz::dial_preamble,
    ),
    (
        "proc_net_unix",
        crabitty_session_client::fuzz::proc_net_unix,
    ),
    ("windows_pipe_names", pipe_names_fuzz_body::check),
];

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
    for (name, body) in TARGETS {
        let mut n = 0;
        for sub in ["seeds", "regressions"] {
            let dir = base.join(sub).join(name);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                // `regressions/<target>/` exists only once a finding is
                // committed.
                assert_eq!(sub, "regressions", "{}", dir.display());
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                let data = std::fs::read(&path).unwrap();
                let r = std::panic::catch_unwind(|| body(&data));
                assert!(r.is_ok(), "{} panics", path.display());
                n += 1;
            }
        }
        assert!(n > 0, "no seeds for {name}");
    }
}

fn enc(max_frame: u32, ms: &[ControlMsg]) -> Vec<u8> {
    let mut e = Encoder::new(max_frame, false);
    let mut b = Vec::new();
    for m in ms {
        e.encode(&Message::Control(m.clone()), &mut b).unwrap();
    }
    b
}

fn key(b: u8) -> Vec<u8> {
    let mut k = vec![b; 65];
    k[0] = 4;
    k
}

fn device(k: u8, this: bool) -> DeviceInfo {
    DeviceInfo {
        key_id: [k; 16],
        name: "d".into(),
        platform: Platform::Linux,
        role: DeviceRole::Admin,
        added_by: "ssh".into(),
        added_ms: 1,
        expires_ms: Some(2),
        last_seen_ms: None,
        push: true,
        this_device: this,
    }
}

/// One valid answer per selector of `fuzz::answers` (0 to 22).
fn answers() -> Vec<(u8, ControlMsg)> {
    let ticket: Vec<u8> = (0..106).map(|i| i as u8).collect();
    let k = key(7);
    let id = crabitty_session_client::key_id(&k);
    vec![
        (
            0xE0,
            ControlMsg::Invitation {
                inv_id: [1; 16],
                secret: [2; 32],
                expires_ms: 3,
                endpoints: vec!["10.0.0.1:7000".into()],
                broker: Some(BrokerRoute {
                    url: "https://b".into(),
                    routing_id: [4; 16],
                    ticket: ticket.clone(),
                }),
                uri: format!("{}:v1?d=x&i=y", crabitty_brand::PAIR_URI_SCHEME),
            },
        ),
        (
            1,
            ControlMsg::Paired {
                role: DeviceRole::ReadOnly,
                daemon_name: "n".into(),
                notify_epoch: 1,
                ticket: Some(ticket.clone()),
            },
        ),
        (
            2,
            ControlMsg::Proof {
                device_key: k.clone(),
                sig: vec![1; 64],
            },
        ),
        (
            0x83,
            ControlMsg::Devices {
                devices: vec![device(1, true), device(2, false)],
            },
        ),
        (4, ControlMsg::Nonce { nonce: [9; 32] }),
        (
            5,
            ControlMsg::WatchPairedGranted {
                handle: [1; 16],
                relay_url: "https://r".into(),
                host_id: "0123456789abcdef".into(),
                deadline_s: 1,
                epoch: 1,
            },
        ),
        (
            6,
            ControlMsg::TicketIssued {
                ticket,
                broker_url: "https://b".into(),
            },
        ),
        (
            7,
            ControlMsg::IdentityKey {
                key_id: id,
                public: k.clone(),
            },
        ),
        (
            8,
            ControlMsg::DaemonInfoReply {
                app_version: "1".into(),
                daemon_key_id: Some(id),
                install_id: [1; 16],
                listen: Some("10.0.0.1:7000".into()),
                broker: Some(BrokerState::Refused {
                    reason: "r".into(),
                    limit: Some("l".into()),
                }),
                counters: Some(DaemonCounters::default()),
            },
        ),
        (
            9,
            ControlMsg::ServiceStatusReply {
                url_redacted: "https://***@r".into(),
                grant_exp_ms: Some(1),
                state: ServiceState::Renewing,
                reason: Some("x".into()),
            },
        ),
        (
            10,
            ControlMsg::GrantNeedsReply {
                install_id: [1; 16],
                daemon_key: k,
                platform: Platform::Other,
                wanted: vec![ServiceKind::Relay, ServiceKind::Sync, ServiceKind::Tunnel],
            },
        ),
        (
            11,
            ControlMsg::SyncStatusReply(SyncStatusInfo {
                enabled: true,
                epoch: None,
                blobs: 1,
                last_sync_ms: None,
                conflicts: 2,
                error: Some("e".into()),
            }),
        ),
        (12, ControlMsg::JoinWrap { wrap: vec![5; 80] }),
        (
            13,
            ControlMsg::ManagedApplied {
                missing_secrets: vec!["a".into(), "b".into()],
            },
        ),
        // J2 additions.
        (
            14,
            ControlMsg::PairedVia {
                daemon_key_id: [7; 16],
                daemon_name: "h".into(),
                role: crabitty_session_proto::msg::DeviceRole::ReadWrite,
            },
        ),
        (
            15,
            ControlMsg::DaemonKeyRotation {
                current_key_id: [1; 16],
                next_key_id: Some([2; 16]),
                announced_ms: Some(3),
                acked: 1,
                devices: 2,
                due: false,
            },
        ),
        (
            16,
            ControlMsg::RecoveryCode {
                recovery_code: "ABCDE-FGHJK".into(),
            },
        ),
        (
            17,
            ControlMsg::SyncInviteUri {
                uri: "join:0123456789abcdef#k=AAAA".into(),
            },
        ),
        (18, ControlMsg::Done),
        // After Phase 6 (mobile spec 18.2 for `KnownDaemonsReply`).
        (
            19,
            ControlMsg::KnownDaemonsReply {
                daemons: vec![
                    KnownDaemonInfo {
                        key_id: [1; 16],
                        name: "box".into(),
                        endpoints: vec!["10.0.0.1:7000".into(), "[fd00::1]:7000".into()],
                        broker_url: Some("https://b".into()),
                        role: DeviceRole::Admin,
                        notify_epoch: 3,
                        rotating: true,
                        key_changed: false,
                        ticket_exp_ms: Some(9),
                    },
                    KnownDaemonInfo {
                        key_id: [2; 16],
                        name: "other".into(),
                        endpoints: Vec::new(),
                        broker_url: None,
                        role: DeviceRole::ReadOnly,
                        notify_epoch: 0,
                        rotating: false,
                        key_changed: true,
                        ticket_exp_ms: None,
                    },
                ],
            },
        ),
        (
            20,
            ControlMsg::OwnKeyRotation {
                current_key_id: [1; 16],
                next_key_id: Some([2; 16]),
                results: vec![OwnKeyResult {
                    daemon_key_id: [3; 16],
                    name: "n".into(),
                    outcome: OwnKeyOutcome::Refused { reason: "r".into() },
                }],
                finished: false,
            },
        ),
        (
            21,
            ControlMsg::BrokerLinkStatusReply {
                state: BrokerState::Registered {
                    routing_id: [4; 16],
                },
                limits: vec![NamedLimit {
                    name: "max_devices".into(),
                    value: 64,
                }],
                last_refusal: Some(("busy".into(), None)),
                error: None,
            },
        ),
        (
            22,
            ControlMsg::JoinMinted {
                secret: vec![5; 32],
                wrap: vec![6; 61],
            },
        ),
    ]
}

/// The seeds' answers are accepted by their validators, so the fuzzer
/// starts from the accepting paths.
#[test]
fn the_seed_answers_are_valid() {
    use crabitty_session_client::phase6::answer as a;
    use crabitty_session_proto::msg::InviteVia;
    let via = InviteVia {
        tls: true,
        broker: true,
    };
    for (sel, m) in answers() {
        let ok = match sel & 0x1f {
            0 => a::invitation(m, via).is_ok(),
            1 => a::paired(m, None, "h").is_ok(),
            2 => a::proof(m).is_ok(),
            3 => a::devices(m, true).is_ok(),
            4 => a::nonce(m).is_ok(),
            5 => a::watch_paired(m).is_ok(),
            6 => a::ticket(m).is_ok(),
            7 => a::identity(m).is_ok(),
            8 => a::daemon_info(m).is_ok(),
            9 => a::service_status(m).is_ok(),
            10 => a::grant_needs(m).is_ok(),
            11 => a::sync_status(m).is_ok(),
            12 => a::join_wrap(m).is_ok(),
            13 => a::managed_applied(m).is_ok(),
            14 => a::paired_via(m, None).is_ok(),
            15 => a::daemon_key_rotation(m).is_ok(),
            16 => a::recovery_code(m).is_ok(),
            17 => a::sync_invite_uri(m).is_ok(),
            19 => a::known_daemons(m).is_ok(),
            20 => a::own_key_rotation(m).is_ok(),
            21 => a::broker_link_status(m).is_ok(),
            22 => a::join_minted(m).is_ok(),
            _ => a::done(&m).is_ok(),
        };
        assert!(ok, "selector {sel}");
    }
}

fn server_hello(features: u64) -> ControlMsg {
    ControlMsg::ServerHello {
        version: 1,
        app_version: "0".into(),
        daemon_epoch: 1,
        host_label: "h".into(),
        daemon_key_id: None,
        conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
        saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
        features,
        max_frame: MIN_MAX_FRAME,
        admin: true,
        role_ceiling: Role::ReadWrite,
        limits: LimitSummary::default(),
    }
}

#[test]
#[ignore = "regenerates fuzz/seeds"]
fn write_seeds() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
    let dir = base.join("answers");
    std::fs::create_dir_all(&dir).unwrap();
    for (sel, m) in answers() {
        let mut b = vec![sel];
        b.extend(enc(1 << 20, &[m]));
        std::fs::write(dir.join(format!("answer-{:02}", sel & 0x1f)), b).unwrap();
    }
    // Notices before an answer.
    let mut b = vec![8];
    b.extend(enc(
        1 << 20,
        &[
            ControlMsg::DaemonRotation {
                next_public: key(3),
                sig_old: vec![1; 64],
                sig_next: vec![2; 64],
            },
            ControlMsg::NotifyEpoch { epoch: 3 },
        ],
    ));
    std::fs::write(dir.join("notices"), b).unwrap();

    let dir = base.join("dial_preamble");
    std::fs::create_dir_all(&dir).unwrap();
    for sel in [0u8, 1] {
        let mut k = vec![4u8; 65];
        k[1] = sel;
        let id = crabitty_session_client::key_id(&k);
        let mut b = vec![sel];
        b.extend(enc(1 << 20, &[server_hello(features::DEVICES)]));
        b.extend(enc(
            MIN_MAX_FRAME,
            &[
                ControlMsg::Ping { nonce: 1 },
                ControlMsg::Dialed { daemon_key_id: id },
            ],
        ));
        std::fs::write(dir.join(format!("dialed-{sel}")), b).unwrap();
    }
    let mut b = vec![0];
    b.extend(enc(1 << 20, &[server_hello(features::DEVICES)]));
    b.extend(enc(
        MIN_MAX_FRAME,
        &[ControlMsg::Error {
            code: ErrorCode::Forbidden,
            message: "no".into(),
            about: ErrorAbout::Request,
        }],
    ));
    std::fs::write(dir.join("error"), b).unwrap();
    let mut b = vec![0];
    b.extend(enc(1 << 20, &[server_hello(0)]));
    std::fs::write(dir.join("no-devices"), b).unwrap();
}
