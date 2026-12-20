//! The Phase 6 kinds of the attach protocol (supporter-services spec 6.4;
//! `WIRE.md` 4.1 and 6): every capped field at its cap and one over, at the
//! sender and at the receiver; hostile length prefixes refused before any
//! allocation of the claimed size; unknown kinds and wrong lanes; feature
//! gating in the decoder; round trips of every kind and of every variant of
//! the nested Phase 6 enums (pinned by `tests/fixtures/nested-phase6.bin`);
//! hostile bodies.
#![cfg(feature = "codec")]

#[allow(dead_code)] // the golden test uses the rest
mod support;

use std::path::Path;

use crabitty_session_proto::command::{
    CommandRec, CommandRows, CommandState, MarkLevel, Refusal, RowsLost,
};
use crabitty_session_proto::control::{
    ControlInfo, ControlTransport, ReadCursor, Rights, RowText, SendMode, TokenInfo, WaitResult,
};
use crabitty_session_proto::ids::{Instance, PaneId, SessionId};
use crabitty_session_proto::msg::{
    BrokerRoute, BrokerState, ControlMsg, DaemonCounters, DeviceInfo, DeviceRole, DialTarget,
    IdentityWhich, InviteVia, KnownDaemonInfo, NamedLimit, OwnKeyOutcome, OwnKeyResult, PairTarget,
    Platform, ProofPurpose, RotationStep, ServiceKind, ServiceState, SessionTarget, SyncStatusInfo,
};
use crabitty_session_proto::{
    Decoder, Encoder, FLAG_MORE, FrameHeader, Lane, Limits, MAX_MAX_FRAME, MIN_MAX_FRAME, Message,
    ProtoError, features, kind_of, kind_table,
};

use support::samples;

// ------------------------------------------------------------------ helpers

/// What the receiving side of these tests negotiated: every bit a build
/// may offer. `PROMOTE`, `SHARING` and `ROSTER` are named because
/// `OFFERED` holds them on Linux only, and their kinds are tested on every
/// platform.
const EVERY_BIT: u64 = features::OFFERED
    | features::PROMOTE
    | features::SHARING
    | features::ROSTER
    | features::ACCOUNT_IDS;

/// The Phase 6 samples of the golden fixtures (control kinds from 0x70).
fn phase6_samples() -> Vec<ControlMsg> {
    samples::all()
        .into_iter()
        .filter_map(|m| match m {
            Message::Control(c) if kind_of(&Message::Control(c.clone())).1 >= 0x70 => Some(c),
            _ => None,
        })
        .collect()
}

/// The postcard body of `c` without its variant index (a varint).
fn body(c: &ControlMsg) -> Vec<u8> {
    let b = postcard::to_stdvec(c).unwrap();
    let idx_len = b.iter().position(|x| x & 0x80 == 0).unwrap() + 1;
    b[idx_len..].to_vec()
}

fn kind(c: &ControlMsg) -> u8 {
    kind_of(&Message::Control(c.clone())).1
}

fn header(lane: Lane, kind: u8, len: usize, flags: u8) -> [u8; 8] {
    FrameHeader {
        len: u32::try_from(len).unwrap(),
        lane,
        kind,
        flags,
    }
    .to_bytes()
}

/// One unfragmented frame of `body` under `kind` on `lane`, bypassing the
/// encoder's own checks (what a hostile peer sends).
fn raw(lane: Lane, kind: u8, body: &[u8]) -> Vec<u8> {
    let mut w = header(lane, kind, body.len(), 0).to_vec();
    w.extend_from_slice(body);
    w
}

/// `c` framed raw on the control lane.
fn raw_msg(c: &ControlMsg) -> Vec<u8> {
    raw(Lane::Control, kind(c), &body(c))
}

fn decoder(features: u64) -> Decoder {
    let mut d = Decoder::new(Limits::default());
    d.set_features(features);
    d.set_max_frame(MAX_MAX_FRAME);
    d
}

/// Decodes one message from `wire` (framing errors included).
fn decode(wire: &[u8], features: u64) -> Result<Option<Message>, ProtoError> {
    let mut d = decoder(features);
    d.push(wire)?;
    d.next()
}

/// The sender emits `c` and the receiver yields it unchanged.
fn accepted(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let mut out = Vec::new();
    if Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut out)
        .is_err()
    {
        return false;
    }
    decode(&out, EVERY_BIT) == Ok(Some(m))
}

/// The sender refuses `c` and the receiver refuses its raw frame.
fn refused(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let sender = Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut Vec::new())
        .is_err();
    let receiver = decode(&raw_msg(c), EVERY_BIT).is_err();
    sender && receiver
}

fn key(n: usize) -> Vec<u8> {
    let mut k = vec![7u8; n];
    if let Some(b) = k.first_mut() {
        *b = 4;
    }
    k
}

fn device(name: usize, added_by: usize) -> DeviceInfo {
    DeviceInfo {
        key_id: [1; 16],
        name: "n".repeat(name),
        platform: Platform::Linux,
        role: DeviceRole::ReadOnly,
        added_by: "a".repeat(added_by),
        added_ms: 1,
        expires_ms: None,
        last_seen_ms: None,
        push: false,
        this_device: false,
    }
}

fn invitation(endpoints: Vec<String>, broker: Option<BrokerRoute>, uri: usize) -> ControlMsg {
    ControlMsg::Invitation {
        inv_id: [1; 16],
        secret: [2; 32],
        expires_ms: 3,
        endpoints,
        broker,
        uri: "u".repeat(uri),
    }
}

fn route(url: usize, ticket: usize) -> BrokerRoute {
    BrokerRoute {
        url: "b".repeat(url),
        routing_id: [3; 16],
        ticket: vec![1; ticket],
    }
}

fn info(listen: Option<usize>, broker: Option<BrokerState>, app: usize) -> ControlMsg {
    ControlMsg::DaemonInfoReply {
        app_version: "v".repeat(app),
        daemon_key_id: None,
        install_id: [0; 16],
        listen: listen.map(|n| "l".repeat(n)),
        broker,
        counters: None,
    }
}

fn status(url: usize, reason: Option<usize>) -> ControlMsg {
    ControlMsg::ServiceStatusReply {
        url_redacted: "u".repeat(url),
        grant_exp_ms: None,
        state: ServiceState::Ready,
        reason: reason.map(|n| "r".repeat(n)),
    }
}

/// A field with a cap: `make(n)` builds a message whose field has `n`
/// bytes or elements.
struct Capped {
    what: &'static str,
    cap: usize,
    /// Exactly `cap` (keys, signatures, tickets) rather than at most.
    exact: bool,
    make: fn(usize) -> ControlMsg,
}

#[allow(clippy::too_many_lines)] // one entry per capped field
fn capped() -> Vec<Capped> {
    use ControlMsg as C;
    let c = |what, cap, exact, make| Capped {
        what,
        cap,
        exact,
        make,
    };
    vec![
        c("PairRequest.name", 64, false, |n| C::PairRequest {
            inv_id: [0; 16],
            name: "n".repeat(n),
            platform: Platform::Other,
            install_id: [0; 16],
            proof: [0; 32],
        }),
        c("Paired.daemon_name", 255, false, |n| C::Paired {
            role: DeviceRole::Admin,
            daemon_name: "d".repeat(n),
            notify_epoch: 1,
            ticket: None,
        }),
        c("Paired.ticket", 106, true, |n| C::Paired {
            role: DeviceRole::Admin,
            daemon_name: String::new(),
            notify_epoch: 1,
            ticket: Some(vec![1; n]),
        }),
        c("Invitation.uri", 1024, false, |n| {
            invitation(vec![], None, n)
        }),
        c("Invitation.endpoints", 4, false, |n| {
            invitation(vec!["127.0.0.1:1".into(); n], None, 0)
        }),
        c("Invitation.endpoints[]", 255, false, |n| {
            invitation(vec!["e".repeat(n)], None, 0)
        }),
        c("Invitation.broker.url", 2048, false, |n| {
            invitation(vec![], Some(route(n, 106)), 0)
        }),
        c("Invitation.broker.ticket", 106, true, |n| {
            invitation(vec![], Some(route(1, n)), 0)
        }),
        c("JoinDeposit.wrap", 256, false, |n| C::JoinDeposit {
            inv_id: [0; 16],
            wrap: vec![9; n],
        }),
        c("DeviceAdd.public", 65, true, |n| C::DeviceAdd {
            public: key(n),
            name: String::new(),
            platform: Platform::Ios,
            role: DeviceRole::ReadWrite,
        }),
        c("DeviceAdd.name", 64, false, |n| C::DeviceAdd {
            public: key(65),
            name: "n".repeat(n),
            platform: Platform::Ios,
            role: DeviceRole::ReadWrite,
        }),
        c("Proof.device_key", 65, true, |n| C::Proof {
            device_key: key(n),
            sig: vec![1; 64],
        }),
        c("Proof.sig", 64, true, |n| C::Proof {
            device_key: key(65),
            sig: vec![1; n],
        }),
        c("Devices", 64, false, |n| C::Devices {
            devices: vec![device(1, 3); n],
        }),
        c("Devices[].name", 64, false, |n| C::Devices {
            devices: vec![device(n, 3)],
        }),
        c("Devices[].added_by", 64, false, |n| C::Devices {
            devices: vec![device(1, n)],
        }),
        c("DeviceSet.name", 64, false, |n| C::DeviceSet {
            key_id: [0; 16],
            name: Some("n".repeat(n)),
            role: None,
            expires_ms: None,
        }),
        c("EnrollOverSsh.public", 65, true, |n| C::EnrollOverSsh {
            public: key(n),
            name: String::new(),
            platform: Platform::Linux,
            install_id: [0; 16],
            sig: vec![1; 64],
        }),
        c("EnrollOverSsh.name", 64, false, |n| C::EnrollOverSsh {
            public: key(65),
            name: "n".repeat(n),
            platform: Platform::Linux,
            install_id: [0; 16],
            sig: vec![1; 64],
        }),
        c("EnrollOverSsh.sig", 64, true, |n| C::EnrollOverSsh {
            public: key(65),
            name: String::new(),
            platform: Platform::Linux,
            install_id: [0; 16],
            sig: vec![1; n],
        }),
        c("RotateDeviceKey.new_public", 65, true, |n| {
            C::RotateDeviceKey {
                new_public: key(n),
                sig_new: vec![1; 64],
            }
        }),
        c("RotateDeviceKey.sig_new", 64, true, |n| {
            C::RotateDeviceKey {
                new_public: key(65),
                sig_new: vec![1; n],
            }
        }),
        c("DaemonRotation.next_public", 65, true, |n| {
            C::DaemonRotation {
                next_public: key(n),
                sig_old: vec![1; 64],
                sig_next: vec![1; 64],
            }
        }),
        c("DaemonRotation.sig_old", 64, true, |n| C::DaemonRotation {
            next_public: key(65),
            sig_old: vec![1; n],
            sig_next: vec![1; 64],
        }),
        c("DaemonRotation.sig_next", 64, true, |n| C::DaemonRotation {
            next_public: key(65),
            sig_old: vec![1; 64],
            sig_next: vec![1; n],
        }),
        c("WatchPairedGranted.relay_url", 2048, false, |n| {
            C::WatchPairedGranted {
                handle: [0; 16],
                relay_url: "r".repeat(n),
                host_id: String::new(),
                deadline_s: 1,
                epoch: 1,
            }
        }),
        c("WatchPairedGranted.host_id", 64, false, |n| {
            C::WatchPairedGranted {
                handle: [0; 16],
                relay_url: String::new(),
                host_id: "h".repeat(n),
                deadline_s: 1,
                epoch: 1,
            }
        }),
        c("PushTarget.relay_url", 2048, false, |n| C::PushTarget {
            push_id: [0; 16],
            relay_url: "r".repeat(n),
            enabled: true,
        }),
        c("TicketIssued.ticket", 106, true, |n| C::TicketIssued {
            ticket: vec![1; n],
            broker_url: String::new(),
        }),
        c("TicketIssued.broker_url", 2048, false, |n| {
            C::TicketIssued {
                ticket: vec![1; 106],
                broker_url: "b".repeat(n),
            }
        }),
        c("Dial.Tls.addr", 255, false, |n| C::Dial {
            target: DialTarget::Tls {
                addr: "a".repeat(n),
                daemon_key: key(65),
            },
        }),
        c("Dial.Tls.daemon_key", 65, true, |n| C::Dial {
            target: DialTarget::Tls {
                addr: String::new(),
                daemon_key: key(n),
            },
        }),
        c("Dial.Broker.url", 2048, false, |n| C::Dial {
            target: DialTarget::Broker {
                url: "u".repeat(n),
                routing_id: [0; 16],
                daemon_key: key(65),
                ticket: vec![1; 106],
            },
        }),
        c("Dial.Broker.daemon_key", 65, true, |n| C::Dial {
            target: DialTarget::Broker {
                url: String::new(),
                routing_id: [0; 16],
                daemon_key: key(n),
                ticket: vec![1; 106],
            },
        }),
        c("Dial.Broker.ticket", 106, true, |n| C::Dial {
            target: DialTarget::Broker {
                url: String::new(),
                routing_id: [0; 16],
                daemon_key: key(65),
                ticket: vec![1; n],
            },
        }),
        c("DaemonInfoReply.app_version", 64, false, |n| {
            info(None, None, n)
        }),
        c("DaemonInfoReply.listen", 255, false, |n| {
            info(Some(n), None, 0)
        }),
        c("DaemonInfoReply.broker.reason", 256, false, |n| {
            info(
                None,
                Some(BrokerState::Refused {
                    reason: "r".repeat(n),
                    limit: None,
                }),
                0,
            )
        }),
        c("DaemonInfoReply.broker.limit", 64, false, |n| {
            info(
                None,
                Some(BrokerState::Refused {
                    reason: String::new(),
                    limit: Some("l".repeat(n)),
                }),
                0,
            )
        }),
        c("ServiceSet.url", 2048, false, |n| C::ServiceSet {
            service: ServiceKind::Relay,
            url: "u".repeat(n),
        }),
        c("ServiceStatusReply.url_redacted", 2048, false, |n| {
            status(n, None)
        }),
        c("ServiceStatusReply.reason", 256, false, |n| {
            status(0, Some(n))
        }),
        c("GrantDeposit.grant", 2048, false, |n| C::GrantDeposit {
            service: ServiceKind::Sync,
            grant: "g".repeat(n),
        }),
        c("GrantNeedsReply.daemon_key", 65, true, |n| {
            C::GrantNeedsReply {
                install_id: [0; 16],
                daemon_key: key(n),
                platform: Platform::Windows,
                wanted: vec![],
            }
        }),
        c("GrantNeedsReply.wanted", 3, false, |n| C::GrantNeedsReply {
            install_id: [0; 16],
            daemon_key: key(65),
            platform: Platform::Windows,
            wanted: vec![ServiceKind::Tunnel; n],
        }),
        c("SyncStatusReply.error", 1024, false, |n| {
            C::SyncStatusReply(SyncStatusInfo {
                error: Some("e".repeat(n)),
                ..SyncStatusInfo::default()
            })
        }),
        c("JoinWrap.wrap", 256, false, |n| C::JoinWrap {
            wrap: vec![9; n],
        }),
        c("ManagedApplied.missing_secrets", 64, false, |n| {
            C::ManagedApplied {
                missing_secrets: vec!["s".into(); n],
            }
        }),
        c("ManagedApplied.missing_secrets[]", 64, false, |n| {
            C::ManagedApplied {
                missing_secrets: vec!["s".repeat(n)],
            }
        }),
        // J2 additions.
        c("PairVia.target.uri", 1024, false, |n| C::PairVia {
            target: PairTarget::Uri { uri: "u".repeat(n) },
            name: String::new(),
            platform: Platform::Linux,
            expect_key_id: None,
        }),
        c("PairedVia.daemon_name", 255, false, |n| C::PairedVia {
            daemon_key_id: [0; 16],
            daemon_name: "h".repeat(n),
            role: DeviceRole::ReadOnly,
        }),
        c("RecoveryCode.recovery_code", 128, false, |n| {
            C::RecoveryCode {
                recovery_code: "R".repeat(n),
            }
        }),
        // J3 additions.
        c("SyncInviteUri.uri", 1024, false, |n| C::SyncInviteUri {
            uri: "u".repeat(n),
        }),
        c("SyncJoin.uri", 1024, false, |n| C::SyncJoin {
            uri: "u".repeat(n),
        }),
        // After Phase 6.
        c("KnownDaemonsReply.daemons", 256, false, |n| {
            C::KnownDaemonsReply {
                daemons: vec![known(); n],
            }
        }),
        c("KnownDaemonsReply.daemons[].name", 255, false, |n| {
            C::KnownDaemonsReply {
                daemons: vec![KnownDaemonInfo {
                    name: "h".repeat(n),
                    ..known()
                }],
            }
        }),
        c("KnownDaemonsReply.daemons[].endpoints", 4, false, |n| {
            C::KnownDaemonsReply {
                daemons: vec![KnownDaemonInfo {
                    endpoints: vec!["192.0.2.1:7420".into(); n],
                    ..known()
                }],
            }
        }),
        c("KnownDaemonsReply.daemons[].endpoints[]", 255, false, |n| {
            C::KnownDaemonsReply {
                daemons: vec![KnownDaemonInfo {
                    endpoints: vec!["e".repeat(n)],
                    ..known()
                }],
            }
        }),
        c("KnownDaemonsReply.daemons[].broker_url", 2048, false, |n| {
            C::KnownDaemonsReply {
                daemons: vec![KnownDaemonInfo {
                    broker_url: Some("u".repeat(n)),
                    ..known()
                }],
            }
        }),
        c("OwnKeyRotation.results", 256, false, |n| {
            C::OwnKeyRotation {
                current_key_id: [1; 16],
                next_key_id: None,
                results: vec![own_result(String::new()); n],
                finished: false,
            }
        }),
        c("OwnKeyRotation.results[].name", 255, false, |n| {
            C::OwnKeyRotation {
                current_key_id: [1; 16],
                next_key_id: None,
                results: vec![OwnKeyResult {
                    name: "h".repeat(n),
                    ..own_result(String::new())
                }],
                finished: false,
            }
        }),
        c("OwnKeyRotation.results[].outcome.reason", 256, false, |n| {
            C::OwnKeyRotation {
                current_key_id: [1; 16],
                next_key_id: None,
                results: vec![own_result("r".repeat(n))],
                finished: true,
            }
        }),
        c("BrokerLinkStatusReply.limits", 64, false, |n| {
            C::BrokerLinkStatusReply {
                state: BrokerState::Off,
                limits: vec![
                    NamedLimit {
                        name: "l".into(),
                        value: 1
                    };
                    n
                ],
                last_refusal: None,
                error: None,
            }
        }),
        c("BrokerLinkStatusReply.limits[].name", 64, false, |n| {
            C::BrokerLinkStatusReply {
                state: BrokerState::Off,
                limits: vec![NamedLimit {
                    name: "l".repeat(n),
                    value: 1,
                }],
                last_refusal: None,
                error: None,
            }
        }),
        c("BrokerLinkStatusReply.last_refusal.0", 256, false, |n| {
            C::BrokerLinkStatusReply {
                state: BrokerState::Off,
                limits: Vec::new(),
                last_refusal: Some(("r".repeat(n), None)),
                error: None,
            }
        }),
        c("BrokerLinkStatusReply.error", 256, false, |n| {
            C::BrokerLinkStatusReply {
                state: BrokerState::Off,
                limits: Vec::new(),
                last_refusal: None,
                error: Some("e".repeat(n)),
            }
        }),
        c("JoinMinted.secret", 32, true, |n| C::JoinMinted {
            secret: vec![1; n],
            wrap: Vec::new(),
        }),
        c("JoinMinted.wrap", 256, false, |n| C::JoinMinted {
            secret: vec![1; 32],
            wrap: vec![2; n],
        }),
        c("CommandsReply.records", 128, false, |n| {
            commands_reply((0..n).map(|_| command_rec(None, None)).collect())
        }),
        c("CommandsReply.records[].command", 4096, false, |n| {
            commands_reply(vec![command_rec(Some(n), None)])
        }),
        c("CommandsReply.records[].cwd", 4096, false, |n| {
            commands_reply(vec![command_rec(None, Some(n))])
        }),
        c("CallError.message", 256, false, |n| C::CallError {
            call: 1,
            name: Refusal::Invalid,
            message: "m".repeat(n),
        }),
        c("ControlOpen.label", 64, false, |n| C::ControlOpen {
            session: SessionTarget::MostRecent,
            token: None,
            want: Rights::ALL,
            label: "l".repeat(n),
        }),
        c("ControlOpen.session", 64, false, |n| C::ControlOpen {
            session: SessionTarget::Name("s".repeat(n)),
            token: Some(crabitty_session_proto::token::TokenValue::from_bytes(
                [7; 32],
            )),
            want: Rights(Rights::READS),
            label: String::new(),
        }),
        c("ControlOpened.name", 64, false, |n| C::ControlOpened {
            control: 5,
            session: SessionId(1),
            name: "s".repeat(n),
            rights: Rights(Rights::READS),
            layout: samples::layout(),
        }),
        c("PaneSend.bytes", 65_504, false, |n| C::PaneSend {
            call: 1,
            pane: PaneId(2),
            mode: SendMode::Raw,
            bytes: vec![b'x'; n],
        }),
        c("PaneCaptured.rows", 2000, false, |n| {
            captured((0..n).map(|_| row(0)).collect())
        }),
        c("PaneCaptured.rows[].text", 960 << 10, false, |n| {
            captured(vec![row(n / 2), row(n - n / 2)])
        }),
        c("PaneRows.rows", 2000, false, |n| {
            rows_answer((0..n).map(|_| row(0)).collect(), None)
        }),
        c("PaneRows.rows[].text", 960 << 10, false, |n| {
            rows_answer(vec![row(n / 2), row(n - n / 2)], None)
        }),
        c("PaneRows.tail", 16 << 10, false, |n| {
            rows_answer(Vec::new(), Some("t".repeat(n)))
        }),
        c("PaneWaited.result.command", 4096, false, |n| {
            waited(command_rec(Some(n), None))
        }),
        c("PaneWaited.result.cwd", 4096, false, |n| {
            waited(command_rec(None, Some(n)))
        }),
        c("PaneRan.output", 960 << 10, false, |n| C::PaneRan {
            call: 1,
            record: 2,
            finished: true,
            still_running: false,
            end: Some(CommandState::Finished),
            exit_code: Some(0),
            duration_ms: Some(3),
            confirmed: false,
            matched: true,
            output: "o".repeat(n),
            output_truncated: false,
            output_partial: None,
        }),
        c("ControlNotice.controls", 32, false, |n| {
            notice((0..n).map(|_| control_info(0, None)).collect())
        }),
        c("ControlNotice.controls[].label", 64, false, |n| {
            notice(vec![control_info(n, None)])
        }),
        c("ControlNotice.controls[].token", 64, false, |n| {
            notice(vec![control_info(0, Some(n))])
        }),
        c("ControlNotice.controls[].who", 64, false, |n| {
            notice(vec![ControlInfo {
                transport: ControlTransport::Shared,
                who: Some("w".repeat(n)),
                ..control_info(0, None)
            }])
        }),
        c("TokenMint.name", 64, false, |n| ControlMsg::TokenMint {
            name: "n".repeat(n),
            rights: Rights(Rights::READS),
            session: None,
            life_s: 0,
        }),
        c("TokenMint.session", 64, false, |n| ControlMsg::TokenMint {
            name: "n".into(),
            rights: Rights(Rights::READS),
            session: Some("s".repeat(n)),
            life_s: 0,
        }),
        c("TokenMinted.name", 64, false, |n| ControlMsg::TokenMinted {
            name: "n".repeat(n),
            token: crabitty_session_proto::token::TokenValue::from_bytes([7; 32]),
            expires_ms: 1,
        }),
        c("TokenRevoke.name", 64, false, |n| ControlMsg::TokenRevoke {
            name: "n".repeat(n),
        }),
        c("TokenListed.tokens", 64, false, |n| {
            ControlMsg::TokenListed {
                tokens: (0..n).map(|_| token_info(1, None)).collect(),
            }
        }),
        c("TokenListed.tokens[].name", 64, false, |n| {
            ControlMsg::TokenListed {
                tokens: vec![token_info(n, None)],
            }
        }),
        c("TokenListed.tokens[].session", 64, false, |n| {
            ControlMsg::TokenListed {
                tokens: vec![token_info(1, Some(n))],
            }
        }),
    ]
}

fn token_info(name: usize, session: Option<usize>) -> TokenInfo {
    TokenInfo {
        name: "n".repeat(name),
        rights: Rights(Rights::READ_SCREEN),
        session: session.map(|n| "s".repeat(n)),
        expires_ms: 2,
        created_ms: 1,
        created_pid: None,
        created_uid: None,
        last_used_ms: None,
        uses: 0,
    }
}

fn row(n: usize) -> RowText {
    RowText {
        text: "r".repeat(n),
        wrapped: false,
    }
}

fn captured(rows: Vec<RowText>) -> ControlMsg {
    ControlMsg::PaneCaptured {
        call: 1,
        pane: PaneId(2),
        instance: Instance(1),
        epoch: 0,
        first: 0,
        rows,
        cursor: (0, 0),
        size: (80, 24),
        alt_screen: false,
        truncated: false,
        next: ReadCursor {
            instance: Instance(1),
            epoch: 0,
            row: 0,
        },
    }
}

fn rows_answer(rows: Vec<RowText>, tail: Option<String>) -> ControlMsg {
    ControlMsg::PaneRows {
        call: 1,
        pane: PaneId(2),
        gap: None,
        rows,
        tail,
        cursor: ReadCursor {
            instance: Instance(1),
            epoch: 0,
            row: 0,
        },
        alt_screen: false,
        exited: false,
        timed_out: false,
    }
}

fn waited(rec: CommandRec) -> ControlMsg {
    ControlMsg::PaneWaited {
        call: 1,
        met: Some(0),
        result: WaitResult::CommandEnded(rec),
        cursor: ReadCursor {
            instance: Instance(1),
            epoch: 0,
            row: 0,
        },
    }
}

fn control_info(label: usize, token: Option<usize>) -> ControlInfo {
    ControlInfo {
        control: 5,
        label: "l".repeat(label),
        pid: Some(4242),
        uid: Some(1000),
        transport: ControlTransport::Local,
        rights: Rights(Rights::READS),
        token: token.map(|n| "t".repeat(n)),
        opened_ms: 1,
        writes: 0,
        last_write_ms: None,
        who: None,
    }
}

fn notice(controls: Vec<ControlInfo>) -> ControlMsg {
    ControlMsg::ControlNotice {
        session: SessionId(1),
        controls,
    }
}

fn command_rec(command: Option<usize>, cwd: Option<usize>) -> CommandRec {
    CommandRec {
        id: 9,
        instance: Instance(1),
        state: CommandState::Finished,
        command: command.map(|n| "c".repeat(n)),
        cwd: cwd.map(|n| "d".repeat(n)),
        exit_code: Some(0),
        started_ms: 1,
        ended_ms: Some(2),
        duration_ms: Some(1),
        alt_screen: false,
        rows: CommandRows::Lost(RowsLost::Untracked),
    }
}

fn commands_reply(records: Vec<CommandRec>) -> ControlMsg {
    ControlMsg::CommandsReply {
        call: 1,
        pane: PaneId(2),
        instance: Instance(1),
        marks: MarkLevel::Full,
        at_prompt: true,
        running: None,
        oldest: 9,
        newest: 9,
        records,
    }
}

fn known() -> KnownDaemonInfo {
    KnownDaemonInfo {
        key_id: [4; 16],
        name: String::new(),
        endpoints: Vec::new(),
        broker_url: None,
        role: DeviceRole::ReadOnly,
        notify_epoch: 0,
        rotating: false,
        key_changed: false,
        ticket_exp_ms: None,
    }
}

fn own_result(reason: String) -> OwnKeyResult {
    OwnKeyResult {
        daemon_key_id: [2; 16],
        name: String::new(),
        outcome: OwnKeyOutcome::Unreachable { reason },
    }
}

// ------------------------------------------------------------------ caps

#[test]
fn every_capped_phase6_field_is_accepted_at_its_cap_and_refused_one_over() {
    for f in capped() {
        let at = (f.make)(f.cap);
        assert!(accepted(&at), "{} at its cap {}", f.what, f.cap);
        assert!(refused(&(f.make)(f.cap + 1)), "{} one over", f.what);
        if f.exact {
            assert!(refused(&(f.make)(f.cap - 1)), "{} one short", f.what);
            assert!(refused(&(f.make)(0)), "{} empty", f.what);
        } else {
            assert!(accepted(&(f.make)(0)), "{} empty", f.what);
        }
        // The receiver's verdict for a field over its cap is a message error
        // (the caller closes, spec 6.13): never a panic, never the message.
        let over = decode(&raw_msg(&(f.make)(f.cap + 1)), EVERY_BIT);
        assert!(
            matches!(
                over,
                Err(ProtoError::TooLarge { .. } | ProtoError::Malformed(_))
            ),
            "{}: {over:?}",
            f.what
        );
    }
}

/// Every Phase 6 kind with a capped field appears in the table above, so a
/// field added to `msg.rs` without a cap test fails here.
#[test]
fn the_cap_table_covers_every_phase6_kind_with_a_variable_field() {
    let covered: std::collections::BTreeSet<u8> =
        capped().iter().map(|f| kind(&(f.make)(f.cap))).collect();
    // Kinds whose fields are all fixed-size, plus `InviteCreate` (a range,
    // below) and `ManagedApply` (its own test).
    let fixed = [
        "InviteCreate",
        "InviteCancel",
        "DeviceProof",
        "DevicesList",
        "DeviceRevoke",
        "EnrollNonce",
        "Nonce",
        "RotationAck",
        "WatchPaired",
        "NotifyEpoch",
        "TicketRenew",
        "IdentityRequest2",
        "Dialed",
        "DaemonInfo",
        "ServiceClear",
        "ServiceStatus",
        "GrantNeeds",
        "SyncStatus",
        "JoinFetch",
        "ManagedApply",
        "PairViaCheck",
        "RotateDaemonKey",
        "DaemonKeyRotation",
        "SyncNow",
        "SyncRotate",
        "SyncRecovery",
        "SyncInvite",
        "RotateRoute",
        "KnownDaemons",
        "RotateOwnKey",
        "BrokerLinkStatus",
        "JoinMint",
        "DeviceLeave",
        "NotifyEpochAck",
        "WhereAmI",
        "Here",
        "Nowhere",
        // Sharing: no field, and four whose caps `tests/sharing.rs` and the
        // codec's own tests check.
        "SharingStatusRequest",
        "SharingStatus",
        "SharingStatus2",
        "SharingStatus3",
        "Roster",
        "CommandsRequest",
        "CallCancel",
        "PaneSent",
        "PaneCapture",
        "ControlKick",
        "TokenList",
        // Bounded by the message's cap; the daemon answers a value it does
        // not allow with `CallError`.
        "PaneRead",
        "PaneWait",
        "PaneRun",
        // The screen stream: its lists' caps are in `tests/automation.rs`.
        "ScreenWatch",
        "ScreenAck",
        "ScreenFrame",
        "ScreenGone",
        "ScreenUnwatch",
        // A window as a session: their caps are in `tests/window_session.rs`.
        "NewSessionLayout",
        "SessionBuilt",
        "BreakTab",
        // One large paste: its cap is in `tests/paste.rs`.
        "PanePaste",
        // A restored window's first lines: in `tests/window_session.rs`.
        "NewSessionLayout2",
        // Moving into a session, who shows a session and where, raising a
        // view, and the figures of the daemon's computer: fixed bodies, or
        // caps checked in `tests/move_shown_stats.rs`.
        "MoveIn",
        "MovedIn",
        "SessionMerged",
        "BreakPane",
        "ClientPlace",
        "SessionShown",
        "RaiseView",
        "RaiseDone",
        "RaiseAsked",
        "StatsSubscribe",
        "StatsUnsubscribe",
        "HostStats",
        // Whether the daemon could read its config file: the cap of its
        // one text is checked in `tests/config_state.rs`.
        "ConfigWatch",
        "ConfigState",
        // Panes connected with ssh: the caps of its facts are checked in
        // `tests/remote_marks.rs`.
        "IntentSsh",
        "LayoutRemotes",
    ];
    for (lane, k, name) in kind_table() {
        if lane != Lane::Control || k < 0x70 {
            continue;
        }
        assert!(
            covered.contains(&k) || fixed.contains(&name),
            "{name} (0x{k:02X}) has no cap test"
        );
        assert!(!(covered.contains(&k) && fixed.contains(&name)), "{name}");
    }
}

#[test]
fn an_invitation_lifetime_outside_30_to_600_seconds_is_refused() {
    let invite = |ttl_s| ControlMsg::InviteCreate {
        role: DeviceRole::ReadWrite,
        ttl_s,
        via: InviteVia {
            tls: true,
            broker: false,
        },
        join: false,
    };
    for ttl in [30, 120, 600] {
        assert!(accepted(&invite(ttl)), "{ttl}");
    }
    for ttl in [0, 29, 601, u32::MAX] {
        assert!(refused(&invite(ttl)), "{ttl}");
    }
}

/// `ManagedApply.doc` is capped at 1 MiB, and so is the whole message (a
/// large control kind, spec 6.13): the 3-byte length prefix leaves the
/// document 1 MiB − 3 bytes on the wire, as for `ClipboardWrite` in Phase 5.
#[test]
fn a_managed_rules_document_fills_the_large_control_cap() {
    let doc = |n| ControlMsg::ManagedApply { doc: "#".repeat(n) };
    let l = Limits::default();
    let most = l.large_control_bytes - 3;
    let m = doc(most);
    assert_eq!(body(&m).len(), l.large_control_bytes);
    assert!(accepted(&m));
    // Compressed and in 64 KiB fragments too.
    let mut out = Vec::new();
    Encoder::new(MIN_MAX_FRAME, true)
        .encode(&Message::Control(m.clone()), &mut out)
        .unwrap();
    assert_eq!(
        decode(&out, EVERY_BIT | features::ZSTD),
        Ok(Some(Message::Control(m)))
    );
    let mut out = Vec::new();
    Encoder::new(MIN_MAX_FRAME, false)
        .encode(&Message::Control(doc(most)), &mut out)
        .unwrap();
    assert!(out.len() > 16 * usize::try_from(MIN_MAX_FRAME).unwrap());
    assert!(decode(&out, EVERY_BIT).unwrap().is_some());
    // One more byte: the message is over its cap at the sender and closes
    // the receiver's stream while reassembling.
    assert!(refused(&doc(most + 1)));
    let over = body(&doc(most + 1));
    let (a, b) = over.split_at(over.len() / 2);
    let mut wire = header(Lane::Control, 0xA5, a.len(), FLAG_MORE).to_vec();
    wire.extend_from_slice(a);
    wire.extend_from_slice(&header(Lane::Control, 0xA5, b.len(), 0));
    wire.extend_from_slice(b);
    let mut d = decoder(EVERY_BIT);
    assert!(matches!(
        d.push(&wire),
        Err(ProtoError::TooLarge {
            what: "message",
            ..
        })
    ));
    // The field cap itself (what `check_message` applies to a document
    // built locally).
    assert!(crabitty_session_proto::check_message(&Message::Control(doc(1 << 20)), &l).is_ok());
    assert!(
        crabitty_session_proto::check_message(&Message::Control(doc((1 << 20) + 1)), &l).is_err()
    );
}

// ------------------------------------------------------------------ before allocation

fn varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// A body claiming a huge string, byte vector or list is refused from the
/// bytes actually present: nothing of the claimed size is allocated (an
/// allocation of 2^62 bytes would abort the test process).
#[test]
fn hostile_length_prefixes_are_refused_before_allocation() {
    let huge = [1u64 << 62, u64::from(u32::MAX), 1 << 32, 65_537];
    for claimed in huge {
        let mut cases: Vec<(&str, u8, Vec<u8>)> = Vec::new();
        // GrantDeposit: service, then the grant's length.
        let mut b = vec![0];
        varint(claimed, &mut b);
        b.extend_from_slice(b"eyJ2");
        cases.push(("GrantDeposit.grant", 0x94, b));
        // DeviceAdd: the key's length.
        let mut b = Vec::new();
        varint(claimed, &mut b);
        b.extend_from_slice(&[4; 65]);
        cases.push(("DeviceAdd.public", 0x75, b));
        // Devices: the entry count.
        let mut b = Vec::new();
        varint(claimed, &mut b);
        b.extend_from_slice(&[0; 40]);
        cases.push(("Devices", 0x79, b));
        // ManagedApplied: the name count.
        let mut b = Vec::new();
        varint(claimed, &mut b);
        b.extend_from_slice(&[1, b's']);
        cases.push(("ManagedApplied", 0xA6, b));
        // JoinWrap: the wrap's length.
        let mut b = Vec::new();
        varint(claimed, &mut b);
        b.extend_from_slice(&[0; 8]);
        cases.push(("JoinWrap", 0xA4, b));
        // ManagedApply (1 MiB kind): the document's length.
        let mut b = Vec::new();
        varint(claimed, &mut b);
        b.extend_from_slice(b"x");
        cases.push(("ManagedApply", 0xA5, b));
        for (what, k, b) in cases {
            let r = decode(&raw(Lane::Control, k, &b), EVERY_BIT);
            assert!(r.is_err(), "{what} claiming {claimed}: {r:?}");
        }
    }
}

/// A message is refused while it is reassembled, at the fragment that
/// crosses its kind's cap: the decoder never buffers more than the cap.
#[test]
fn fragments_over_the_kind_cap_close_before_buffering_more() {
    let l = Limits::default();
    for (k, cap) in [
        (0x94u8, l.control_bytes),     // GrantDeposit (64 KiB)
        (0xA5, l.large_control_bytes), // ManagedApply (1 MiB)
    ] {
        let piece = vec![b'x'; 60 << 10];
        let mut d = decoder(EVERY_BIT);
        let mut sent = 0;
        let err = loop {
            let mut w = header(Lane::Control, k, piece.len(), FLAG_MORE).to_vec();
            w.extend_from_slice(&piece);
            match d.push(&w) {
                Ok(()) => sent += piece.len(),
                Err(e) => break e,
            }
            assert!(sent <= cap, "0x{k:02X}: buffered past the cap");
        };
        assert!(sent + piece.len() > cap && sent <= cap);
        assert_eq!(
            err,
            ProtoError::TooLarge {
                what: "message",
                limit: cap as u64
            }
        );
        assert!(d.failed().is_some());
    }
}

// ------------------------------------------------------------------ kinds and lanes

#[test]
fn every_unassigned_kind_on_every_lane_closes() {
    let assigned: std::collections::BTreeSet<(u8, u8)> =
        kind_table().map(|(l, k, _)| (l as u8, k)).collect();
    let mut free_control = Vec::new();
    for lane in Lane::ALL {
        for k in 0..=255u8 {
            if assigned.contains(&(lane as u8, k)) {
                continue;
            }
            if lane == Lane::Control {
                free_control.push(k);
            }
            let mut d = decoder(EVERY_BIT);
            assert_eq!(
                d.push(&raw(lane, k, &[])),
                Err(ProtoError::Malformed("unknown kind")),
                "{lane:?} 0x{k:02X}"
            );
            assert!(d.failed().is_some());
        }
    }
    // The gaps WIRE.md leaves between the Phase 6 groups stay free (0x63
    // to 0x6E and 0x99 to 0x9D went to programs that drive sessions, 0x6F,
    // 0x9E, 0x9F and 0xB7 to a window as a session, 0xB8 to one large
    // paste, 0xB9 to a restored window's first lines, 0xBA to 0xBD and
    // 0xC2 to 0xC9 to bring here, who shows a session and the machine's
    // figures, 0xCA and 0xCB to whether the daemon could read its config
    // file, 0xCC and 0xCD to panes connected with ssh).
    for k in (0xBE..=0xBF)
        .chain(0xCE..=0xCF)
        .chain(0xD8..=0xDF)
        .chain(0xFA..=0xFF)
    {
        assert!(free_control.contains(&k), "0x{k:02X}");
    }
}

/// A Phase 6 body sent on any lane but control is an unknown kind there.
#[test]
fn phase6_kinds_on_another_lane_close() {
    for c in phase6_samples() {
        for lane in [Lane::Input, Lane::Stream, Lane::Bulk, Lane::Plugin] {
            let mut d = decoder(EVERY_BIT);
            assert_eq!(
                d.push(&raw(lane, kind(&c), &body(&c))),
                Err(ProtoError::Malformed("unknown kind")),
                "{c:?} on {lane:?}"
            );
        }
    }
}

// ------------------------------------------------------------------ features

/// The feature of each Phase 6 kind, by name (supporter-services spec 6.4:
/// `DEVICES` pairing, registry, rotation, `Dial`, `DaemonInfo`; `SERVICES`
/// service URLs and grant deposits; `SYNC` sync status, the join mailbox and
/// managed rules).
fn feature_of(name: &str) -> u64 {
    const SERVICES: &[&str] = &[
        "ServiceSet",
        "ServiceClear",
        "ServiceStatus",
        "ServiceStatusReply",
        "GrantDeposit",
        "GrantNeeds",
        "GrantNeedsReply",
        "BrokerLinkStatus",
        "BrokerLinkStatusReply",
    ];
    const SYNC: &[&str] = &[
        "JoinDeposit",
        "SyncStatus",
        "SyncStatusReply",
        "JoinFetch",
        "JoinWrap",
        "ManagedApply",
        "ManagedApplied",
        "SyncNow",
        "SyncRotate",
        "SyncRecovery",
        "RecoveryCode",
        "SyncInvite",
        "SyncInviteUri",
        "SyncJoin",
        "JoinMint",
        "JoinMinted",
    ];
    const PROMOTE: &[&str] = &["WhereAmI", "Here", "Nowhere"];
    const SHARING: &[&str] = &["SharingStatusRequest", "SharingStatus"];
    // The status by account identifier needs both bits.
    if name == "SharingStatus2" {
        return features::SHARING | features::ACCOUNT_IDS;
    }
    // The status with the applied list needs all three.
    if name == "SharingStatus3" {
        return features::SHARING | features::ACCOUNT_IDS | features::SHARE_APPLIED;
    }
    const ROSTER: &[&str] = &["Roster"];
    const AUTOMATION: &[&str] = &[
        "ScreenWatch",
        "ScreenAck",
        "ScreenFrame",
        "ScreenGone",
        "ScreenUnwatch",
    ];
    const CLIENT_ENV: &[&str] = &["NewSessionLayout", "SessionBuilt", "BreakTab"];
    const PASTE: &[&str] = &["PanePaste"];
    const PRELUDE: &[&str] = &["NewSessionLayout2"];
    const MOVE_IN: &[&str] = &["MoveIn", "MovedIn", "SessionMerged", "BreakPane"];
    const SHOWN: &[&str] = &[
        "ClientPlace",
        "SessionShown",
        "RaiseView",
        "RaiseDone",
        "RaiseAsked",
    ];
    const HOST_STATS: &[&str] = &["StatsSubscribe", "StatsUnsubscribe", "HostStats"];
    const CONFIG_STATE: &[&str] = &["ConfigWatch", "ConfigState"];
    const REMOTE_MARKS: &[&str] = &["IntentSsh", "LayoutRemotes"];
    const COMMANDS: &[&str] = &["CommandsRequest", "CommandsReply", "CallError"];
    const CONTROL: &[&str] = &[
        "CallCancel",
        "ControlOpen",
        "ControlOpened",
        "PaneSend",
        "PaneSent",
        "PaneCapture",
        "PaneCaptured",
        "PaneRead",
        "PaneRows",
        "PaneWait",
        "PaneWaited",
        "PaneRun",
        "PaneRan",
        "ControlNotice",
        "ControlKick",
        "TokenMint",
        "TokenMinted",
        "TokenList",
        "TokenListed",
        "TokenRevoke",
    ];
    if PROMOTE.contains(&name) {
        features::PROMOTE
    } else if AUTOMATION.contains(&name) {
        features::AUTOMATION
    } else if CLIENT_ENV.contains(&name) {
        features::CLIENT_ENV
    } else if PASTE.contains(&name) {
        features::PASTE
    } else if PRELUDE.contains(&name) {
        features::PRELUDE
    } else if MOVE_IN.contains(&name) {
        features::MOVE_IN
    } else if SHOWN.contains(&name) {
        features::SHOWN
    } else if HOST_STATS.contains(&name) {
        features::HOST_STATS
    } else if CONFIG_STATE.contains(&name) {
        features::CONFIG_STATE
    } else if REMOTE_MARKS.contains(&name) {
        features::REMOTE_MARKS
    } else if SHARING.contains(&name) {
        features::SHARING
    } else if ROSTER.contains(&name) {
        features::ROSTER
    } else if COMMANDS.contains(&name) {
        features::COMMANDS
    } else if CONTROL.contains(&name) {
        features::CONTROL
    } else if SERVICES.contains(&name) {
        features::SERVICES
    } else if SYNC.contains(&name) {
        features::SYNC
    } else {
        features::DEVICES
    }
}

#[test]
fn the_phase6_bits_extend_version_1_without_changing_it() {
    assert_eq!(features::ALL_V1, (1 << 10) - 1);
    assert_eq!(
        (features::DEVICES, features::SERVICES, features::SYNC),
        (1 << 10, 1 << 11, 1 << 12)
    );
    // Phase 7 (mobile spec 18.1): bit 13, no new kind; bit 14
    // (supporter-services 10.2 as amended): `NotifyEpochAck`.
    assert_eq!(features::CHANNELS_UNATTACHED, 1 << 13);
    assert_eq!(features::EPOCH_ACK, 1 << 14);
    // Window hand-over: bit 15, with `WhereAmI` and its two answers;
    // offered where the build has the endpoint (Linux, macOS and Windows),
    // nowhere else.
    assert_eq!(features::PROMOTE, 1 << 15);
    assert_eq!(
        features::HANDOVER,
        if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
            features::PROMOTE
        } else {
            0
        }
    );
    // Command records: bit 16, offered everywhere, with `CommandsRequest`
    // and its two answers. The control calls: bit 17, offered everywhere.
    assert_eq!(features::COMMANDS, 1 << 16);
    assert_eq!(features::CONTROL, 1 << 17);
    assert_eq!(
        features::OFFERED,
        features::ALL_V1
            | (0b111 << 10)
            | features::CHANNELS_UNATTACHED
            | features::EPOCH_ACK
            | features::HANDOVER
            | features::COMMANDS
            | features::CONTROL
            | features::OVERVIEW
            | features::AUTOMATION
            | features::CLIENT_ENV
            | features::PASTE
            | features::PRELUDE
            | features::SHARE
            | features::ROSTER_OFFERED
            | features::WHERE_AM_I_OFFERED
            | features::ACCOUNT_IDS
            | features::SHARE_APPLIED
            | features::MOVE_IN
            | features::SHOWN
            | features::HOST_STATS
            | features::CONFIG_STATE
            | features::REMOTE_MARKS
            | features::PANE_MOVES
    );
    // Pane moves inside a session, a pane that arrives as a tab and a tab
    // that lands at a place: bit 23, offered everywhere.
    assert_eq!(features::PANE_MOVES, 1 << 23);
    // Bring here, who shows a session and the machine's figures: bits 29,
    // 30 and 31, offered everywhere (the daemon never grants the first to
    // a peer from another account).
    assert_eq!(
        (features::MOVE_IN, features::SHOWN, features::HOST_STATS),
        (1 << 29, 1 << 30, 1 << 31)
    );
    // Whether the daemon could read its config file: bit 32, offered
    // everywhere (the daemon never grants it to a peer from another
    // account).
    assert_eq!(features::CONFIG_STATE, 1 << 32);
    // Panes connected with ssh: bit 33, offered everywhere (never granted
    // to a peer from another account).
    assert_eq!(features::REMOTE_MARKS, 1 << 33);
    // The list the daemon applied, in the sharing status: bit 28, offered
    // everywhere.
    assert_eq!(features::SHARE_APPLIED, 1 << 28);
    assert_eq!(
        crabitty_session_proto::sharing::SHARE_APPLIED_OFFERED,
        features::SHARE_APPLIED
    );
    let unix = cfg!(any(target_os = "linux", target_os = "macos"));
    // Sharing: bit 24, with `SharingStatusRequest` and its answer; offered
    // where the build has the shared socket (Linux and macOS) or the
    // shared pipe (Windows), nowhere else.
    assert_eq!(features::SHARING, 1 << 24);
    assert_eq!(
        features::SHARE,
        if unix || cfg!(windows) {
            features::SHARING
        } else {
            0
        }
    );
    // Accounts by the system's own identifier: bit 27, offered everywhere.
    assert_eq!(features::ACCOUNT_IDS, 1 << 27);
    assert_eq!(
        crabitty_session_proto::sharing::ACCOUNT_IDS_OFFERED,
        features::ACCOUNT_IDS
    );
    // The roster: bit 25, with `Roster`; offered where sharing is.
    assert_eq!(features::ROSTER, 1 << 25);
    assert_eq!(
        features::ROSTER_OFFERED,
        if unix { features::ROSTER } else { 0 }
    );
    // The which-pane question on its own: bit 26, offered where a
    // process's ancestry is read (Linux and macOS); `PROMOTE` allows the
    // same kinds.
    assert_eq!(features::WHERE_AM_I, 1 << 26);
    assert_eq!(
        features::WHERE_AM_I_OFFERED,
        if unix { features::WHERE_AM_I } else { 0 }
    );
    for m in [
        ControlMsg::WhereAmI,
        ControlMsg::Nowhere,
        ControlMsg::Here {
            session: SessionId(1),
            pane: PaneId(2),
        },
    ] {
        let m = Message::Control(m);
        assert!(m.feature_negotiated(features::PROMOTE));
        assert!(m.feature_negotiated(features::WHERE_AM_I));
        assert!(
            !m.feature_negotiated(features::OFFERED & !(features::PROMOTE | features::WHERE_AM_I))
        );
    }
}

#[test]
fn each_phase6_kind_needs_its_feature_bit_in_the_decoder() {
    let samples = phase6_samples();
    // 95, the five kinds of the screen stream (0x99 to 0x9D), the three of
    // a window as a session at 0x9E, 0x9F and 0xB7, one large paste at
    // 0xB8, a restored window's first lines at 0xB9, the sharing status by
    // account identifier at 0xD6 and the one with the applied list at 0xD7,
    // the twelve of bring here, who shows a session and the machine's
    // figures (0xBA to 0xBD, 0xC2 to 0xC9), and the two of whether the
    // daemon could read its config file (0xCA, 0xCB), and the two of panes
    // connected with ssh (the intent at 0xCC, a session layout's
    // connections at 0xCD).
    assert_eq!(samples.len(), 123);
    for c in samples {
        let m = Message::Control(c.clone());
        let (_, k, name) = kind_of(&m);
        let bit = feature_of(name);
        assert_eq!(m.required_feature(), bit, "{name}");
        let mut wire = Vec::new();
        Encoder::new(MAX_MAX_FRAME, false)
            .encode(&m, &mut wire)
            .unwrap();
        // `CallError` answers the calls of two bits, so either allows it.
        let allowed_by = if name == "CallError" {
            assert_eq!(
                decode(&wire, features::CONTROL),
                Ok(Some(m.clone())),
                "{name}"
            );
            features::COMMANDS | features::CONTROL
        } else if matches!(name, "WhereAmI" | "Here" | "Nowhere") {
            // The which-pane kinds: window hand-over's bit or their own.
            assert_eq!(
                decode(&wire, features::WHERE_AM_I),
                Ok(Some(m.clone())),
                "{name}"
            );
            features::PROMOTE | features::WHERE_AM_I
        } else {
            bit
        };
        // Never negotiated: refused, and the stream stays in sync.
        for have in [0, features::ALL_V1, EVERY_BIT & !allowed_by] {
            let mut d = decoder(have);
            d.push(&wire).unwrap();
            d.push(&raw(Lane::Control, 0x04, &[7])).unwrap();
            assert_eq!(d.next(), Err(ProtoError::Feature(bit)), "{name} 0x{k:02X}");
            assert_eq!(
                d.next(),
                Ok(Some(Message::Control(ControlMsg::Ping { nonce: 7 }))),
                "{name}: the stream goes on"
            );
        }
        // Its own bit alone suffices.
        assert_eq!(decode(&wire, bit), Ok(Some(m)), "{name}");
    }
}

// ------------------------------------------------------------------ round trips

/// One message per variant of every nested Phase 6 enum and per `None`,
/// so the variant indices of `WIRE.md` 6 are pinned by a golden file.
#[allow(clippy::too_many_lines)]
fn nested() -> Vec<ControlMsg> {
    use ControlMsg as C;
    let mut v = Vec::new();
    for platform in [
        Platform::Linux,
        Platform::Windows,
        Platform::Macos,
        Platform::Ios,
        Platform::Android,
        Platform::Other,
    ] {
        v.push(C::PairRequest {
            inv_id: [0x11; 16],
            name: String::new(),
            platform,
            install_id: [0x22; 16],
            proof: [0x33; 32],
        });
    }
    for role in [
        DeviceRole::ReadOnly,
        DeviceRole::ReadWrite,
        DeviceRole::Admin,
    ] {
        v.push(C::Paired {
            role,
            daemon_name: String::new(),
            notify_epoch: 0,
            ticket: None,
        });
    }
    for service in [ServiceKind::Relay, ServiceKind::Sync, ServiceKind::Tunnel] {
        v.push(C::ServiceStatus { service });
    }
    for state in [
        ServiceState::Unconfigured,
        ServiceState::NoGrant,
        ServiceState::Ready,
        ServiceState::Renewing,
        ServiceState::Failed,
        ServiceState::Ending,
    ] {
        v.push(C::ServiceStatusReply {
            url_redacted: String::new(),
            grant_exp_ms: None,
            state,
            reason: None,
        });
    }
    for which in [IdentityWhich::Daemon, IdentityWhich::Device] {
        v.push(C::IdentityRequest2 { which });
    }
    for broker in [
        BrokerState::Off,
        BrokerState::Connecting,
        BrokerState::Registered {
            routing_id: [0x44; 16],
        },
        BrokerState::NeedsGrant,
        BrokerState::Refused {
            reason: "r".into(),
            limit: None,
        },
    ] {
        v.push(C::DaemonInfoReply {
            app_version: String::new(),
            daemon_key_id: None,
            install_id: [0x55; 16],
            listen: None,
            broker: Some(broker),
            counters: None,
        });
    }
    v.push(C::DaemonInfoReply {
        app_version: "1".into(),
        daemon_key_id: Some([0x66; 16]),
        install_id: [0x55; 16],
        listen: None,
        broker: None,
        counters: Some(DaemonCounters::default()),
    });
    v.push(C::Dial {
        target: DialTarget::Tls {
            addr: "[fd00::1]:7420".into(),
            daemon_key: key(65),
        },
    });
    v.push(C::Invitation {
        inv_id: [0x77; 16],
        secret: [0x88; 32],
        expires_ms: 0,
        endpoints: vec![],
        broker: None,
        uri: String::new(),
    });
    for expires_ms in [None, Some(None), Some(Some(5))] {
        v.push(C::DeviceSet {
            key_id: [0x99; 16],
            name: None,
            role: None,
            expires_ms,
        });
    }
    v.push(C::DeviceProof {
        purpose: ProofPurpose::EnrollSsh {
            nonce: [0xAA; 32],
            daemon_key_id: [0xBB; 16],
        },
    });
    v.push(C::SyncStatusReply(SyncStatusInfo::default()));
    v.push(C::InviteCreate {
        role: DeviceRole::Admin,
        ttl_s: 600,
        via: InviteVia::default(),
        join: false,
    });
    v.push(C::GrantNeedsReply {
        install_id: [0xCC; 16],
        daemon_key: key(65),
        platform: Platform::Other,
        wanted: vec![ServiceKind::Relay, ServiceKind::Sync, ServiceKind::Tunnel],
    });
    v
}

#[test]
fn nested_phase6_enums_are_pinned_and_round_trip() {
    let mut bytes = Vec::new();
    let mut e = Encoder::new(MIN_MAX_FRAME, false);
    for c in nested() {
        e.encode(&Message::Control(c), &mut bytes).unwrap();
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nested-phase6.bin");
    if std::env::var_os("SESSION_PROTO_BLESS").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    let want = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(want == bytes, "{} differs", path.display());
    let mut d = decoder(EVERY_BIT);
    d.push(&want).unwrap();
    for c in nested() {
        assert_eq!(d.next(), Ok(Some(Message::Control(c))));
    }
    assert_eq!(d.next(), Ok(None));
}

/// The J2 additions' nested enums (`PairTarget`, `RotationStep`), pinned
/// by a fixture of their own so `nested-phase6.bin` stays as it was.
#[test]
fn nested_j2_enums_are_pinned_and_round_trip() {
    let mut bytes = Vec::new();
    let mut e = Encoder::new(MIN_MAX_FRAME, false);
    for c in samples::j2_nested() {
        e.encode(&Message::Control(c), &mut bytes).unwrap();
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nested-j2.bin");
    if std::env::var_os("SESSION_PROTO_BLESS").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    let want = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(want == bytes, "{} differs", path.display());
    let mut d = decoder(EVERY_BIT);
    d.push(&want).unwrap();
    for c in samples::j2_nested() {
        assert_eq!(d.next(), Ok(Some(Message::Control(c))));
    }
    assert_eq!(d.next(), Ok(None));
}

/// The nested enums of the kinds added after Phase 6 (`OwnKeyOutcome`,
/// `KeyChange`, `BrokerState` in `BrokerLinkStatusReply`), pinned by a
/// fixture of their own so the earlier fixtures stay as they were.
#[test]
fn nested_post6_enums_are_pinned_and_round_trip() {
    let mut bytes = Vec::new();
    let mut e = Encoder::new(MIN_MAX_FRAME, false);
    for c in samples::post6_nested() {
        e.encode(&Message::Control(c), &mut bytes).unwrap();
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nested-post6.bin");
    if std::env::var_os("SESSION_PROTO_BLESS").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    let want = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(want == bytes, "{} differs", path.display());
    let mut d = decoder(EVERY_BIT);
    d.push(&want).unwrap();
    for c in samples::post6_nested() {
        assert_eq!(d.next(), Ok(Some(Message::Control(c))));
    }
    assert_eq!(d.next(), Ok(None));
}

/// The caps of the J2 additions, at the cap and one over.
#[test]
fn j2_fields_are_capped() {
    use ControlMsg as C;
    let via = |target| C::PairVia {
        target,
        name: "desk".into(),
        platform: Platform::Linux,
        expect_key_id: None,
    };
    let uri = |n| PairTarget::Uri { uri: "u".repeat(n) };
    let short = |e, s| PairTarget::ShortCode {
        endpoint: "e".repeat(e),
        short_code: "c".repeat(s),
    };
    assert!(accepted(&via(uri(1024))));
    assert!(refused(&via(uri(1025))));
    assert!(accepted(&via(short(255, 64))));
    assert!(refused(&via(short(256, 1))));
    assert!(refused(&via(short(1, 65))));
    let named = |n| C::PairVia {
        target: uri(1),
        name: "n".repeat(n),
        platform: Platform::Linux,
        expect_key_id: None,
    };
    assert!(accepted(&named(64)));
    assert!(refused(&named(65)));
    let paired = |n| C::PairedVia {
        daemon_key_id: [0; 16],
        daemon_name: "h".repeat(n),
        role: DeviceRole::ReadOnly,
    };
    assert!(accepted(&paired(255)));
    assert!(refused(&paired(256)));
    let code = |n| C::RecoveryCode {
        recovery_code: "R".repeat(n),
    };
    assert!(accepted(&code(128)));
    assert!(refused(&code(129)));
    // Feature bits: DEVICES for pairing through the local daemon and the
    // daemon key rotation, SYNC for the sync commands.
    for (m, bit) in [
        (via(uri(1)), features::DEVICES),
        (
            C::RotateDaemonKey {
                step: RotationStep::Begin,
            },
            features::DEVICES,
        ),
        (C::SyncNow, features::SYNC),
        (C::SyncRotate, features::SYNC),
        (C::SyncRecovery, features::SYNC),
        (code(1), features::SYNC),
    ] {
        assert_eq!(Message::Control(m).required_feature(), bit);
    }
}

/// Every Phase 6 kind round-trips compressed or not, at the smallest
/// `max_frame` (the broker's), and through the scheduler.
#[test]
fn every_phase6_kind_round_trips() {
    let all: Vec<ControlMsg> = phase6_samples()
        .into_iter()
        .chain(nested())
        .chain(samples::j2_nested())
        .collect();
    for zstd in [false, true] {
        let mut wire = Vec::new();
        let mut e = Encoder::new(MIN_MAX_FRAME, zstd);
        for c in &all {
            e.queue(&Message::Control(c.clone())).unwrap();
        }
        while e.next_frame(&mut wire).is_some() {}
        let mut d = decoder(EVERY_BIT);
        let mut got = Vec::new();
        for chunk in wire.chunks(97) {
            d.push(chunk).unwrap();
            while let Some(m) = d.next().unwrap() {
                got.push(m);
            }
        }
        let want: Vec<Message> = all.iter().cloned().map(Message::Control).collect();
        assert_eq!(got, want, "zstd {zstd}");
    }
}

// ------------------------------------------------------------------ hostile bodies

#[test]
fn hostile_phase6_bodies_are_refused() {
    use ControlMsg as C;
    let pair = |platform: u8, name: &[u8]| {
        let mut b = vec![1u8; 16];
        b.push(u8::try_from(name.len()).unwrap());
        b.extend_from_slice(name);
        b.push(platform);
        b.extend_from_slice(&[2; 16]);
        b.extend_from_slice(&[3; 32]);
        b
    };
    let good = pair(0, b"laptop");
    assert!(matches!(
        decode(&raw(Lane::Control, 0x70, &good), EVERY_BIT),
        Ok(Some(Message::Control(C::PairRequest { .. })))
    ));
    let mut long = good.clone();
    long.push(0);
    let cases: Vec<(&str, u8, Vec<u8>)> = vec![
        ("platform index 6", 0x70, pair(6, b"laptop")),
        ("platform index 128 (a 2-byte varint)", 0x70, {
            let mut b = vec![1u8; 16];
            b.extend_from_slice(&[0, 0x80, 0x01]);
            b.extend_from_slice(&[2; 16]);
            b.extend_from_slice(&[3; 32]);
            b
        }),
        ("name not UTF-8", 0x70, pair(0, &[0xC3, 0x28])),
        ("trailing byte", 0x70, long),
        ("truncated proof", 0x70, good[..good.len() - 1].to_vec()),
        ("bool 2", 0x82, vec![2]),
        ("identity 2", 0x88, vec![2]),
        ("service 3", 0x91, vec![3]),
        ("role 3", 0x72, vec![3, 120, 1, 0, 0]),
        ("via bool 2", 0x72, vec![0, 120, 2, 0, 0]),
        ("option tag 2", 0x71, vec![0, 0, 1, 2]),
        ("broker state 5", 0x8C, {
            let mut b = vec![0, 0];
            b.extend_from_slice(&[0; 16]);
            b.extend_from_slice(&[0, 1, 5, 0]);
            b
        }),
        ("dial target 2", 0x89, vec![2, 0, 0]),
        ("proof purpose 1", 0x76, vec![1]),
        (
            "u32 varint of 6 bytes",
            0x85,
            vec![0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01],
        ),
        (
            "u32 varint over u32",
            0x85,
            vec![0xFF, 0xFF, 0xFF, 0xFF, 0x7F],
        ),
        ("expiry Option<Option> tag 2", 0x7A, {
            let mut b = vec![0; 16];
            b.extend_from_slice(&[0, 0, 2]);
            b
        }),
        ("empty body for a kind with fields", 0x7D, vec![]),
        ("body for a kind without fields", 0x78, vec![0]),
    ];
    for (what, k, b) in cases {
        let r = decode(&raw(Lane::Control, k, &b), EVERY_BIT);
        assert!(r.is_err(), "{what}: {r:?}");
    }
}

/// Every strict prefix of every Phase 6 body is refused, and so is every
/// body with one byte appended.
#[test]
fn truncated_and_extended_phase6_bodies_are_refused() {
    for c in phase6_samples().into_iter().chain(nested()) {
        let b = body(&c);
        let k = kind(&c);
        for cut in 0..b.len() {
            let r = decode(&raw(Lane::Control, k, &b[..cut]), EVERY_BIT);
            assert!(r.is_err(), "{c:?} cut at {cut}: {r:?}");
        }
        let mut more = b.clone();
        more.push(0);
        assert!(decode(&raw(Lane::Control, k, &more), EVERY_BIT).is_err());
    }
}

/// Single-byte mutations of every Phase 6 body through the `messages` fuzz
/// body: never a panic, and whatever decodes re-encodes to itself (the
/// fuzz body asserts it).
#[test]
fn mutated_phase6_bodies_never_panic() {
    for c in phase6_samples() {
        let b = body(&c);
        let mut seed = vec![0, kind(&c)];
        seed.extend_from_slice(&b);
        for i in 2..seed.len() {
            for v in [0x00, 0x01, 0x02, 0x7F, 0x80, 0xFF] {
                let mut s = seed.clone();
                s[i] = v;
                crabitty_session_proto::fuzz::messages(&s);
                s[0] = 0x80;
                crabitty_session_proto::fuzz::messages(&s);
            }
        }
    }
}

/// Postcard 1.x accepts a varint with redundant continuation bytes (here
/// `epoch` 0 as `80 00` and 5 as `85 80 00`); senders always write the
/// shortest form, so a decoded message re-encodes to the minimal bytes.
/// Nothing in Phase 6 signs or hashes wire bytes (every signature is over
/// fields the receiver rebuilds, supporter-services 7.4, 7.7), so this is
/// recorded in `WIRE.md` 3 rather than refused. A postcard release that
/// starts refusing these fails here and the note is updated.
#[test]
fn non_minimal_varints_decode_and_re_encode_minimally() {
    for (b, epoch) in [(vec![0x80, 0x00], 0), (vec![0x85, 0x80, 0x00], 5)] {
        let m = Message::Control(ControlMsg::NotifyEpoch { epoch });
        assert_eq!(
            decode(&raw(Lane::Control, 0x85, &b), EVERY_BIT),
            Ok(Some(m.clone()))
        );
        let mut out = Vec::new();
        Encoder::new(MIN_MAX_FRAME, false)
            .encode(&m, &mut out)
            .unwrap();
        assert_eq!(out[8..], [epoch as u8]);
    }
}
