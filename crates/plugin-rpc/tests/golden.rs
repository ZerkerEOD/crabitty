//! Golden byte fixtures of the wire (`WIRE.md`): every control message,
//! frames, call envelopes and the payloads of the Phase 4 service calls.
//! Another implementation (the Go SDK) checks its encoder and decoder
//! against the same files.
//!
//! Fixture format (`tests/fixtures/*.hex`): `#` starts a comment to the
//! end of the line; the rest is pairs of hexadecimal digits, whitespace
//! anywhere between pairs. Regenerate after a deliberate wire change with
//! `BLESS=1 cargo test` on this test (the plugin-rpc crate, `--test golden`) and review the
//! diff; a wire change also bumps `PROTOCOL_VERSION`.

use std::path::PathBuf;

use crabitty_plugin_rpc::api::{
    ActionContext, Activation, Command, KeyValue, OpenMode, Output, WitError,
};
use crabitty_plugin_rpc::call::{Response, request_payload};
use crabitty_plugin_rpc::remote::{
    BusEvent, CapabilityUse, ChannelEvent, ChannelOpened, ChannelPeer, ClientRole, CloseReason,
    CommandStart, Delivered, Delivery, DeliveryError, HookCall, HookReply, Kinds, Kinds2, Launch,
    LossReason, LostDetail, PaneDetails, PaneInfo, RecordingResize, SessionInfo, TerminalEvent,
    names,
};
use crabitty_plugin_rpc::value::{Bytes, Value};
use crabitty_plugin_rpc::{Control, Frame, flags};
use crabitty_plugin_rpc::{capture, place, views};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Parses the fixture format.
pub fn parse_hex(text: &str) -> Vec<u8> {
    let mut digits = String::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        digits.extend(line.chars().filter(|c| !c.is_whitespace()));
    }
    assert!(digits.len().is_multiple_of(2), "odd number of hex digits");
    (0..digits.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).expect("hex digit"))
        .collect()
}

fn to_hex(title: &str, bytes: &[u8]) -> String {
    let mut s = format!("# {title}\n# {} bytes\n", bytes.len());
    for chunk in bytes.chunks(16) {
        let line: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        s.push_str(&line.join(" "));
        s.push('\n');
    }
    s
}

fn frame(channel: u32, fl: u8, payload: Vec<u8>) -> Vec<u8> {
    let mut v = Vec::new();
    Frame {
        channel,
        flags: fl,
        payload,
    }
    .encode_into(&mut v)
    .unwrap();
    v
}

fn hello() -> Control {
    Control::Hello {
        protocol: 1,
        api: "1.0.0-draft.1".into(),
        granted: vec!["fs.read:~/.ssh/config".into(), "process.spawn:ssh".into()],
        nonce: 0x0123_4567_89ab_cdef,
    }
}

fn ready() -> Control {
    Control::Ready {
        protocol: 1,
        api: "1.0.0-draft.1".into(),
        sdk: "go/0.1.0".into(),
        nonce: 0x0123_4567_89ab_cdef,
    }
}

fn command() -> Command {
    Command {
        program: "ssh".into(),
        args: vec!["-G".into(), "--".into(), "web1".into()],
        env: vec![KeyValue {
            key: "LANG".into(),
            value: "C".into(),
        }],
        stdin: vec![],
        timeout_ms: 5000,
    }
}

/// Every fixture: name, description, bytes.
fn fixtures() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let mut v = fixtures_1_0();
    v.extend(fixtures_1_1().into_iter().map(|(n, t, b, _)| (n, t, b)));
    v.extend(fixtures_1_3().into_iter().map(|(n, t, b, _)| (n, t, b)));
    v.extend(fixtures_1_4().into_iter().map(|(n, t, b, _)| (n, t, b)));
    v
}

/// How a 1.1 fixture decodes back: a request of this function with these
/// argument bytes, or a returned response with these result bytes.
enum Back {
    Request(&'static str, Vec<u8>),
    Returned(Vec<u8>),
}

fn req(name: &'static str, args: Vec<u8>) -> (Vec<u8>, Back) {
    (request_payload(name, &args), Back::Request(name, args))
}

fn ret(result: Vec<u8>) -> (Vec<u8>, Back) {
    (
        Response::Returned(result.clone()).payload(),
        Back::Returned(result),
    )
}

fn pane_info() -> PaneInfo {
    PaneInfo {
        id: 31,
        tab: 12,
        window: 7,
        title: "make".into(),
        cwd: Some("/srv/app".into()),
        foreground: Some("claude".into()),
        profile: None,
        rows: 40,
        cols: 120,
        focused: true,
        integrated: true,
        opened_by_caller: false,
    }
}

/// The API 1.1 calls (WIRE.md 5.5): one request and one response of each
/// function, with how each decodes back.
#[allow(clippy::too_many_lines)]
fn fixtures_1_1() -> Vec<(&'static str, &'static str, Vec<u8>, Back)> {
    use names::*;
    let denied = |c: &str| Err::<(), WitError>(WitError::Denied(c.into())).to_bytes();
    let list = vec![
        (
            "request-net-connect",
            "request payload: net-connect.connect(\"smtp.example.com\", 587)",
            req(
                NET_CONNECT,
                ("smtp.example.com".to_owned(), 587u16).to_bytes(),
            ),
        ),
        (
            "frame-response-net-connect",
            "frame on channel 4, flags END|HANDLE, response returned ok(0); the connected socket travels beside it",
            (
                frame(
                    4,
                    flags::END | flags::HANDLE,
                    Response::Returned(Ok::<u32, WitError>(0).to_bytes()).payload(),
                ),
                Back::Returned(Vec::new()),
            ),
        ),
        (
            "response-net-connect-denied",
            "response payload: returned err(error.denied(\"net.connect\"))",
            ret(Err::<u32, WitError>(WitError::Denied("net.connect".into())).to_bytes()),
        ),
        (
            "request-events2-subscribe",
            "request payload: events2.subscribe([\"command.*\", \"plugin:dev.example.agents/*\"])",
            req(
                EVENTS2_SUBSCRIBE,
                (vec![
                    "command.*".to_owned(),
                    "plugin:dev.example.agents/*".to_owned(),
                ],)
                    .to_bytes(),
            ),
        ),
        (
            "response-events2-subscribe-denied",
            "response payload: returned err(error.denied(\"events.read\"))",
            ret(denied("events.read")),
        ),
        (
            "request-events2-emit",
            "request payload: events2.emit(\"waiting\", \"{\\\"agent\\\":\\\"claude\\\"}\")",
            req(
                EVENTS2_EMIT,
                ("waiting".to_owned(), "{\"agent\":\"claude\"}".to_owned()).to_bytes(),
            ),
        ),
        (
            "response-events2-emit",
            "response payload: returned ok(\"01JD3K7Q8W2N5X0V6B9C4M1R7T\")",
            ret(Ok::<String, WitError>("01JD3K7Q8W2N5X0V6B9C4M1R7T".into()).to_bytes()),
        ),
        (
            "request-hooks-reply",
            "request payload: hooks.reply(9, \"{}\")",
            req(HOOKS_REPLY, (9u64, Bytes(b"{}".to_vec())).to_bytes()),
        ),
        (
            "response-hooks-reply-gone",
            "response payload: returned err(error.gone)",
            ret(Err::<(), WitError>(WitError::Gone).to_bytes()),
        ),
        (
            "request-hooks-release",
            "request payload: hooks.release(9)",
            req(HOOKS_RELEASE, (9u64,).to_bytes()),
        ),
        (
            "response-unit",
            "response payload: returned, no value (hooks.release, channels.close, the guest functions without a result)",
            ret(Vec::new()),
        ),
        (
            "request-channels-send",
            "request payload: channels.send(5, \"hi\")",
            req(CHANNELS_SEND, (5u64, Bytes(b"hi".to_vec())).to_bytes()),
        ),
        (
            "response-channels-send-limited",
            "response payload: returned err(error.limited)",
            ret(Err::<(), WitError>(WitError::Limited).to_bytes()),
        ),
        (
            "request-channels-close",
            "request payload: channels.close(5)",
            req(CHANNELS_CLOSE, (5u64,).to_bytes()),
        ),
        (
            "request-channels-open",
            "request payload: channels.open(7, \"dev.example.agents\", \"agents\")",
            req(
                CHANNELS_OPEN,
                (7u64, "dev.example.agents".to_owned(), "agents".to_owned()).to_bytes(),
            ),
        ),
        (
            "response-channels-open-unsupported",
            "response payload: returned err(error.unsupported(\"in the session daemon\"))",
            ret(
                Err::<u64, WitError>(WitError::Unsupported("in the session daemon".into()))
                    .to_bytes(),
            ),
        ),
        (
            "request-sessions-list",
            "request payload: sessions.list-sessions()",
            req(SESSIONS_LIST, Vec::new()),
        ),
        (
            "response-sessions-list",
            "response payload: returned ok([{id: 7, name: \"deploy\", host: \"prod1\", created: 1700000000000, panes: [31, 32], clients: 1}])",
            ret(Ok::<Vec<SessionInfo>, WitError>(vec![SessionInfo {
                id: 7,
                name: "deploy".into(),
                host: "prod1".into(),
                created: 1_700_000_000_000,
                panes: vec![31, 32],
                clients: 1,
            }])
            .to_bytes()),
        ),
        (
            "request-sessions-pane-info2",
            "request payload: sessions.pane-info2(31)",
            req(SESSIONS_PANE_INFO2, (31u64,).to_bytes()),
        ),
        (
            "response-sessions-pane-info2",
            "response payload: returned ok({info: {31, 12, 7, \"make\", some(\"/srv/app\"), some(\"claude\"), none, 40, 120, true, true, false}, session: some(7), host: some(\"prod1\"), pid: some(4242)})",
            ret(Ok::<PaneDetails, WitError>(PaneDetails {
                info: pane_info(),
                session: Some(7),
                host: Some("prod1".into()),
                pid: Some(4242),
            })
            .to_bytes()),
        ),
        (
            "request-sessions-open-in-session",
            "request payload: sessions.open-in-session(7, launch.argv([\"claude\"]), some(\"/srv/app\"))",
            req(
                SESSIONS_OPEN_IN_SESSION,
                (
                    7u64,
                    Launch::Argv(vec!["claude".into()]),
                    Some("/srv/app".to_owned()),
                )
                    .to_bytes(),
            ),
        ),
        (
            "response-sessions-open-in-session",
            "response payload: returned ok(33)",
            ret(Ok::<u64, WitError>(33).to_bytes()),
        ),
        (
            "request-terminal2-set-recording",
            "request payload: terminal2.set-recording(31, true)",
            req(TERMINAL2_SET_RECORDING, (31u64, true).to_bytes()),
        ),
        (
            "response-terminal2-set-recording-denied",
            "response payload: returned err(error.denied(\"terminal.record\"))",
            ret(denied("terminal.record")),
        ),
        (
            "request-terminal2-subscribe",
            "request payload: terminal2.subscribe(command-started|recording-resized|detailed-loss, some([31]))",
            req(
                TERMINAL2_SUBSCRIBE,
                (
                    Kinds2(
                        Kinds2::COMMAND_STARTED | Kinds2::RECORDING_RESIZED | Kinds2::DETAILED_LOSS,
                    ),
                    Some(vec![31u64]),
                )
                    .to_bytes(),
            ),
        ),
        (
            "response-ok",
            "response payload: returned ok() (result<_, error> that succeeded: events2.subscribe, hooks.reply, channels.send, terminal2.*)",
            ret(Ok::<(), WitError>(()).to_bytes()),
        ),
        (
            "request-on-bus-events",
            "request payload: events2-guest.on-bus-events([{\"01JD3K7Q8W2N5X0V6B9C4M1R7T\", \"bell\", 1700000000000, \"daemon\", \"{}\"}], 2)",
            req(
                ON_BUS_EVENTS,
                (
                    vec![BusEvent {
                        id: "01JD3K7Q8W2N5X0V6B9C4M1R7T".into(),
                        event_type: "bell".into(),
                        time: 1_700_000_000_000,
                        origin: "daemon".into(),
                        envelope_json: "{}".into(),
                    }],
                    2u64,
                )
                    .to_bytes(),
            ),
        ),
        (
            "request-on-hook",
            "request payload: hooks-guest.on-hook({call-id: 9, hook: \"claude\", args: [\"PermissionRequest\"], payload: \"{}\", pane: some(31), verified: true})",
            req(
                ON_HOOK,
                (HookCall {
                    call_id: 9,
                    hook: "claude".into(),
                    args: vec!["PermissionRequest".into()],
                    payload: b"{}".to_vec(),
                    pane: Some(31),
                    verified: true,
                },)
                    .to_bytes(),
            ),
        ),
        (
            "response-on-hook-done",
            "response payload: returned hook-reply.done(\"{}\")",
            ret(HookReply::Done(b"{}".to_vec()).to_bytes()),
        ),
        (
            "response-on-hook-pending",
            "response payload: returned hook-reply.pending",
            ret(HookReply::Pending.to_bytes()),
        ),
        (
            "response-on-hook-none",
            "response payload: returned hook-reply.none",
            ret(HookReply::None.to_bytes()),
        ),
        (
            "request-on-channel-opened",
            "request payload: channels-guest.on-channel(opened({chan: 5, client: 3, role: read-only, name: \"agents\"}))",
            req(
                ON_CHANNEL,
                (ChannelEvent::Opened(ChannelOpened {
                    chan: 5,
                    client: 3,
                    role: ClientRole::ReadOnly,
                    name: "agents".into(),
                }),)
                    .to_bytes(),
            ),
        ),
        (
            "request-on-channel-data",
            "request payload: channels-guest.on-channel(data((5, \"hi\")))",
            req(
                ON_CHANNEL,
                (ChannelEvent::Data(5, b"hi".to_vec()),).to_bytes(),
            ),
        ),
        (
            "request-on-channel-closed",
            "request payload: channels-guest.on-channel(closed((5, close-reason.detached)))",
            req(
                ON_CHANNEL,
                (ChannelEvent::Closed(5, CloseReason::Detached),).to_bytes(),
            ),
        ),
        (
            "request-on-channel-peer",
            "request payload: channels2-guest.on-channel-peer({chan: 5, admin: true})",
            req(
                ON_CHANNEL_PEER,
                (ChannelPeer {
                    chan: 5,
                    admin: true,
                },)
                    .to_bytes(),
            ),
        ),
        (
            "request-notify-validate",
            "request payload: notify-channel.validate(\"ntfy\", \"{\\\"topic\\\":\\\"ops\\\"}\")",
            req(
                NOTIFY_VALIDATE,
                ("ntfy".to_owned(), "{\"topic\":\"ops\"}".to_owned()).to_bytes(),
            ),
        ),
        (
            "response-notify-validate-err",
            "response payload: returned err(\"topic: required\") (result<_, string>)",
            ret(Err::<(), String>("topic: required".into()).to_bytes()),
        ),
        (
            "request-notify-deliver",
            "request payload: notify-channel.deliver({event-id, channel: \"ops\", kind: \"ntfy\", options-json, secret: some(\"s3\"), text, envelope-json: \"{}\", attempt: 1})",
            req(
                NOTIFY_DELIVER,
                (Delivery {
                    event_id: "01JD3K7Q8W2N5X0V6B9C4M1R7T".into(),
                    channel: "ops".into(),
                    kind: "ntfy".into(),
                    options_json: "{\"topic\":\"ops\"}".into(),
                    secret: Some("s3".into()),
                    text: "bell · deploy/make · prod1".into(),
                    envelope_json: "{}".into(),
                    attempt: 1,
                },)
                    .to_bytes(),
            ),
        ),
        (
            "response-notify-deliver-ok",
            "response payload: returned ok({receipt: some(\"m-1\")})",
            ret(Ok::<Delivered, DeliveryError>(Delivered {
                receipt: Some("m-1".into()),
            })
            .to_bytes()),
        ),
        (
            "response-notify-deliver-err",
            "response payload: returned err({retryable: true, message: \"HTTP 503\"})",
            ret(Err::<Delivered, DeliveryError>(DeliveryError {
                retryable: true,
                message: "HTTP 503".into(),
            })
            .to_bytes()),
        ),
        (
            "request-on-terminal-events",
            "request payload: terminal2-guest.on-terminal-events([command-started, recording-resized, lost, capability-summary])",
            req(
                ON_TERMINAL_EVENTS,
                (vec![
                    TerminalEvent::CommandStarted(CommandStart {
                        pane: 31,
                        tab: 12,
                        window: 7,
                        command_line: Some("make release".into()),
                        cwd: Some("/srv/app".into()),
                        started: 1_700_000_000_000,
                    }),
                    TerminalEvent::RecordingResized(RecordingResize {
                        pane: 31,
                        offset_ms: 1500,
                        rows: 40,
                        cols: 120,
                    }),
                    TerminalEvent::Lost(LostDetail {
                        kinds: Kinds(4),
                        kinds2: Kinds2(Kinds2::COMMAND_STARTED),
                        count: 3,
                        reason: LossReason::QueueFull,
                    }),
                    TerminalEvent::CapabilitySummary(vec![CapabilityUse {
                        plugin: "dev.example.x".into(),
                        capability: "scrollback.read".into(),
                        used: 4,
                        denied: 1,
                        first: 1_700_000_000_000,
                        last: 1_700_000_005_000,
                    }]),
                ],)
                    .to_bytes(),
            ),
        ),
    ];
    list.into_iter()
        .map(|(n, t, (bytes, back))| (n, t, bytes, back))
        .collect()
}

/// Every 1.1 fixture decodes back through `parse_request` and
/// `Response::parse` into the arguments and result it was made from, and
/// every 1.1 function has a request fixture.
#[test]
fn fixtures_1_1_decode() {
    let mut requested = std::collections::BTreeSet::new();
    for (name, _, bytes, back) in fixtures_1_1() {
        let on_disk =
            parse_hex(&std::fs::read_to_string(dir().join(format!("{name}.hex"))).unwrap());
        assert_eq!(on_disk, bytes, "{name}");
        match back {
            Back::Request(fname, args) => {
                let (n, a) = crabitty_plugin_rpc::call::parse_request(&on_disk).unwrap();
                assert_eq!((n.as_str(), a), (fname, args.as_slice()), "{name}");
                requested.insert(fname);
            }
            Back::Returned(result) if name.starts_with("frame-") => {
                let mut d = crabitty_plugin_rpc::FrameDecoder::new();
                d.push(&on_disk);
                let f = d.next_frame().unwrap().unwrap();
                assert_eq!(f.flags, flags::END | flags::HANDLE);
                let _ = result;
            }
            Back::Returned(result) => {
                assert_eq!(
                    Response::parse(&on_disk).unwrap(),
                    Response::Returned(result),
                    "{name}"
                );
            }
        }
    }
    for f in names::HOST_1_1.iter().chain(names::GUEST_1_1) {
        assert!(requested.contains(f), "no request fixture for {f}");
    }
    // Typed decoding of a few, beyond byte equality.
    let read =
        |n: &str| parse_hex(&std::fs::read_to_string(dir().join(format!("{n}.hex"))).unwrap());
    let hook = read("request-on-hook");
    let (_, a) = crabitty_plugin_rpc::call::parse_request(&hook).unwrap();
    assert_eq!(<(HookCall,)>::from_bytes(a).unwrap().0.hook, "claude");
    let Response::Returned(r) = Response::parse(&read("response-sessions-pane-info2")).unwrap()
    else {
        panic!("failed")
    };
    assert_eq!(
        <Result<PaneDetails, WitError>>::from_bytes(&r)
            .unwrap()
            .unwrap()
            .info,
        pane_info()
    );
    let events = read("request-on-terminal-events");
    let (_, a) = crabitty_plugin_rpc::call::parse_request(&events).unwrap();
    assert_eq!(<(Vec<TerminalEvent>,)>::from_bytes(a).unwrap().0.len(), 4);
}

/// The API 1.3 calls (WIRE.md 5.6): one request and one response of each
/// function, with how each decodes back.
#[allow(clippy::too_many_lines)]
fn fixtures_1_3() -> Vec<(&'static str, &'static str, Vec<u8>, Back)> {
    use capture::{
        CaptureEvent, CaptureOptions, CommandBegin, CommandEnd, Elevation, EndState,
        FullscreenMode, FullscreenSpan, HostKind, LostOutput, OutputCut, OutputData, PaneResize,
        RunDetails, SliceBegin, SliceFinish,
    };
    use views::{
        Block, BlockDetails, Body, Direction, FieldValue, Hit, Hits, Output, OutputTail, Page,
        Tone, ViewStart,
    };
    let unsupported = |why: &str| Err::<(), WitError>(WitError::Unsupported(why.into())).to_bytes();
    let list = vec![
        (
            "request-views-open-view",
            "request payload: views.open-view(\"history\", some(1), timeline((\"pane-7\", some(\"b-12\"))))",
            req(
                views::names::OPEN_VIEW,
                (
                    "history".to_owned(),
                    Some(1u64),
                    ViewStart::Timeline("pane-7".into(), Some("b-12".into())),
                )
                    .to_bytes(),
            ),
        ),
        (
            "response-views-open-view-unsupported",
            "response payload: returned err(error.unsupported(\"views are not available in this version yet\"))",
            ret(unsupported("views are not available in this version yet")),
        ),
        (
            "request-views-close-view",
            "request payload: views.close-view(\"history\")",
            req(views::names::CLOSE_VIEW, ("history".to_owned(),).to_bytes()),
        ),
        (
            "request-views-invalidate",
            "request payload: views.invalidate(\"history\", none)",
            req(
                views::names::INVALIDATE,
                ("history".to_owned(), None::<String>).to_bytes(),
            ),
        ),
        (
            "response-views-invalidate-denied",
            "response payload: returned err(error.denied(\"ui.view\"))",
            ret(Err::<(), WitError>(WitError::Denied("ui.view".into())).to_bytes()),
        ),
        (
            "request-views-search",
            "request payload: views-guest.search(\"history\", \"make\", none, 500)",
            req(
                views::names::SEARCH,
                (
                    "history".to_owned(),
                    "make".to_owned(),
                    None::<String>,
                    500u32,
                )
                    .to_bytes(),
            ),
        ),
        (
            "response-views-search",
            "response payload: returned ok({hits: [one hit], next: some(\"p2\"), note: none, pending: false})",
            ret(Ok::<Hits, String>(Hits {
                hits: vec![Hit {
                    source: "pane-7".into(),
                    block: Some("b-12".into()),
                    title: "make release".into(),
                    detail: Some("work · window 1 · pane 7".into()),
                    excerpt: Some("error: missing file".into()),
                    badges: vec!["root".into()],
                    tone: Tone::Error,
                    at: Some(1_700_000_000_000),
                }],
                next: Some("p2".into()),
                note: None,
                pending: false,
            })
            .to_bytes()),
        ),
        (
            "request-views-timeline",
            "request payload: views-guest.timeline(\"history\", \"pane-7\", some(\"b-12\"), around, 50)",
            req(
                views::names::TIMELINE,
                (
                    "history".to_owned(),
                    "pane-7".to_owned(),
                    Some("b-12".to_owned()),
                    Direction::Around,
                    50u32,
                )
                    .to_bytes(),
            ),
        ),
        (
            "response-views-timeline",
            "response payload: returned ok(page of three blocks: output with a tail, lines, missing)",
            ret(Ok::<Page, String>(Page {
                title: "work · pane 7".into(),
                blocks: vec![
                    Block {
                        id: "b-12".into(),
                        command: "make release".into(),
                        detail: Some("/srv/app".into()),
                        badges: vec![],
                        tone: Tone::Normal,
                        started: Some(1_700_000_000_000),
                        ended: Some(1_700_000_001_500),
                        exit: Some(2),
                        body: Body::Output(Output {
                            bytes: b"\x1b[31merror\x1b[0m\r\n".to_vec(),
                            cols: 120,
                            cut_before: 0,
                            tail: Some(OutputTail {
                                skipped: 1_048_576,
                                bytes: b"\x1b[31mdone\r\n".to_vec(),
                            }),
                        }),
                    },
                    Block {
                        id: "b-13".into(),
                        command: "ls".into(),
                        detail: None,
                        badges: vec![],
                        tone: Tone::Accent,
                        started: None,
                        ended: None,
                        exit: None,
                        body: Body::Lines(vec!["a".into(), "b".into()]),
                    },
                    Block {
                        id: "b-14".into(),
                        command: "vim".into(),
                        detail: None,
                        badges: vec!["full screen".into()],
                        tone: Tone::Warning,
                        started: None,
                        ended: None,
                        exit: Some(0),
                        body: Body::Missing("a full-screen program".into()),
                    },
                ],
                older: true,
                newer: false,
                note: None,
                pending: true,
            })
            .to_bytes()),
        ),
        (
            "request-views-details",
            "request payload: views-guest.details(\"history\", \"pane-7\", \"b-12\")",
            req(
                views::names::DETAILS,
                ("history".to_owned(), "pane-7".to_owned(), "b-12".to_owned()).to_bytes(),
            ),
        ),
        (
            "response-views-details",
            "response payload: returned ok({title, fields: text, time, duration-ms, exit; actions: [(\"copy\", \"Copy\")]})",
            ret(Ok::<BlockDetails, String>(BlockDetails {
                title: "make release".into(),
                fields: vec![
                    ("Folder".into(), FieldValue::Text("/srv/app".into())),
                    ("Started".into(), FieldValue::Time(1_700_000_000_000)),
                    ("Took".into(), FieldValue::DurationMs(1500)),
                    ("Exit".into(), FieldValue::Exit(-2)),
                ],
                actions: vec![("copy".into(), "Copy".into())],
            })
            .to_bytes()),
        ),
        (
            "request-views-on-view-action",
            "request payload: views-guest.on-view-action(\"history\", \"pane-7\", \"b-12\", \"copy\")",
            req(
                views::names::ON_VIEW_ACTION,
                (
                    "history".to_owned(),
                    "pane-7".to_owned(),
                    "b-12".to_owned(),
                    "copy".to_owned(),
                )
                    .to_bytes(),
            ),
        ),
        (
            "response-views-on-view-action-err",
            "response payload: returned err(\"the record is gone\") (result<_, string>)",
            ret(Err::<(), String>("the record is gone".into()).to_bytes()),
        ),
        (
            "request-views-on-view-closed",
            "request payload: views-guest.on-view-closed(\"history\")",
            req(
                views::names::ON_VIEW_CLOSED,
                ("history".to_owned(),).to_bytes(),
            ),
        ),
        (
            "request-capture-run-info",
            "request payload: capture.run-info()",
            req(capture::names::RUN_INFO, ().to_bytes()),
        ),
        (
            "response-capture-run-info",
            "response payload: returned ok({run: \"0123456789abcdef\", host: daemon, machine, user, uid: some(1000), pid: 4242, exe, dev-build: false})",
            ret(Ok::<RunDetails, WitError>(RunDetails {
                run: "0123456789abcdef".into(),
                host: HostKind::Daemon,
                machine: "prox1".into(),
                user: "ops".into(),
                uid: Some(1000),
                pid: 4242,
                exe: "/usr/bin/example-sessiond".into(),
                dev_build: false,
            })
            .to_bytes()),
        ),
        (
            "request-capture-set-capture",
            "request payload: capture.set-capture(true, {head-bytes: 524288, tail-bytes: 524288, fullscreen: marker, unmarked: true})",
            req(
                capture::names::SET_CAPTURE,
                (
                    true,
                    CaptureOptions {
                        head_bytes: 524_288,
                        tail_bytes: 524_288,
                        fullscreen: FullscreenMode::Marker,
                        unmarked: true,
                    },
                )
                    .to_bytes(),
            ),
        ),
        (
            "response-capture-set-capture-unsupported",
            "response payload: returned err(error.unsupported(\"capture of command output is not available in this version yet\"))",
            ret(unsupported(
                "capture of command output is not available in this version yet",
            )),
        ),
        (
            "request-channels3-open-host",
            "request payload: channels3.open-host(some(\"prox1\"), \"dev.example.audit\", \"audit\")",
            req(
                capture::names::OPEN_HOST,
                (
                    Some("prox1".to_owned()),
                    "dev.example.audit".to_owned(),
                    "audit".to_owned(),
                )
                    .to_bytes(),
            ),
        ),
        (
            "response-channels3-open-host",
            "response payload: returned ok(12)",
            ret(Ok::<u64, WitError>(12).to_bytes()),
        ),
        (
            "request-channels3-close-detail",
            "request payload: channels3.close-detail(12)",
            req(capture::names::CLOSE_DETAIL, (12u64,).to_bytes()),
        ),
        (
            "response-channels3-close-detail",
            "response payload: returned some(\"prox1 did not accept the connection: the plugin serves no such channel.\")",
            ret(Some(
                "prox1 did not accept the connection: the plugin serves no such channel."
                    .to_owned(),
            )
            .to_bytes()),
        ),
        (
            "request-on-capture-events",
            "request payload: capture-guest.on-capture-events([every case once])",
            req(
                capture::names::ON_CAPTURE_EVENTS,
                (vec![
                    CaptureEvent::Begin(Box::new(CommandBegin {
                        capture: 1,
                        run: "0123456789abcdef".into(),
                        pane: 7,
                        tab: 3,
                        window: 1,
                        cmd: 12,
                        session: Some(2),
                        session_name: Some("work".into()),
                        window_title: Some("main".into()),
                        tab_title: Some("build".into()),
                        command: Some("make release".into()),
                        cwd: Some("/srv/app".into()),
                        host: Some("prox1".into()),
                        profile: None,
                        user: Some("ops".into()),
                        started: 1_700_000_000_000,
                        cols: 120,
                        rows: 40,
                    })),
                    CaptureEvent::Data(OutputData {
                        capture: 1,
                        pane: 7,
                        ms: 15,
                        bytes: b"\x1b[31merror\r\n".to_vec(),
                    }),
                    CaptureEvent::Cut(OutputCut {
                        capture: 1,
                        pane: 7,
                        skipped: 4096,
                        sgr: b"\x1b[31m".to_vec(),
                    }),
                    CaptureEvent::Fullscreen(FullscreenSpan {
                        capture: 1,
                        pane: 7,
                        ms: 900,
                        bytes: 20_000,
                    }),
                    CaptureEvent::Resize(PaneResize {
                        capture: 1,
                        pane: 7,
                        cols: 100,
                        rows: 30,
                    }),
                    CaptureEvent::Elevated(Elevation {
                        capture: 1,
                        pane: 7,
                        how: "root".into(),
                        by: Some("sudo".into()),
                    }),
                    CaptureEvent::End(CommandEnd {
                        capture: 1,
                        pane: 7,
                        state: EndState::Finished,
                        exit: Some(2),
                        finished: 1_700_000_001_500,
                        total_bytes: 24_111,
                        typed_by: vec!["local".into()],
                    }),
                    CaptureEvent::Slice(SliceBegin {
                        capture: 2,
                        pane: 8,
                        run: "0123456789abcdef".into(),
                        started: 1_700_000_002_000,
                        cols: 80,
                        rows: 24,
                    }),
                    CaptureEvent::SliceEnd(SliceFinish {
                        capture: 2,
                        pane: 8,
                        finished: 1_700_000_003_000,
                        total_bytes: 10,
                    }),
                    CaptureEvent::Lost(LostOutput {
                        pane: 8,
                        capture: None,
                        bytes: 65_536,
                    }),
                ],)
                    .to_bytes(),
            ),
        ),
    ];
    list.into_iter()
        .map(|(n, t, (bytes, back))| (n, t, bytes, back))
        .collect()
}

/// Every 1.3 fixture decodes back into the arguments and result it was
/// made from, and every 1.3 function has a request fixture.
#[test]
fn fixtures_1_3_decode() {
    let mut requested = std::collections::BTreeSet::new();
    for (name, _, bytes, back) in fixtures_1_3() {
        let on_disk =
            parse_hex(&std::fs::read_to_string(dir().join(format!("{name}.hex"))).unwrap());
        assert_eq!(on_disk, bytes, "{name}");
        match back {
            Back::Request(fname, args) => {
                let (n, a) = crabitty_plugin_rpc::call::parse_request(&on_disk).unwrap();
                assert_eq!((n.as_str(), a), (fname, args.as_slice()), "{name}");
                requested.insert(fname);
            }
            Back::Returned(result) => {
                assert_eq!(
                    Response::parse(&on_disk).unwrap(),
                    Response::Returned(result),
                    "{name}"
                );
            }
        }
    }
    for f in views::names::HOST
        .iter()
        .chain(views::names::GUEST)
        .chain(capture::names::HOST)
        .chain(capture::names::GUEST)
    {
        assert!(requested.contains(f), "no request fixture for {f}");
    }
    // Typed decoding beyond byte equality.
    let read =
        |n: &str| parse_hex(&std::fs::read_to_string(dir().join(format!("{n}.hex"))).unwrap());
    let bytes = read("request-on-capture-events");
    let (_, a) = crabitty_plugin_rpc::call::parse_request(&bytes).unwrap();
    assert_eq!(
        <capture::OnCaptureEventsArgs>::from_bytes(a)
            .unwrap()
            .0
            .len(),
        10
    );
    let Response::Returned(r) = Response::parse(&read("response-views-timeline")).unwrap() else {
        panic!("failed")
    };
    let page = <views::TimelineResult>::from_bytes(&r).unwrap().unwrap();
    assert_eq!(page.blocks.len(), 3);
    let views::Body::Output(o) = &page.blocks[0].body else {
        panic!("not output")
    };
    assert_eq!(o.tail.as_ref().unwrap().skipped, 1_048_576);
    let bytes = read("request-channels3-open-host");
    let (_, a) = crabitty_plugin_rpc::call::parse_request(&bytes).unwrap();
    assert_eq!(
        <capture::OpenHostArgs>::from_bytes(a).unwrap().0.as_deref(),
        Some("prox1")
    );
    let bytes = read("request-channels3-close-detail");
    let (name, a) = crabitty_plugin_rpc::call::parse_request(&bytes).unwrap();
    assert_eq!(name, capture::names::CLOSE_DETAIL);
    assert_eq!(<capture::CloseDetailArgs>::from_bytes(a).unwrap(), (12,));
    let Response::Returned(r) = Response::parse(&read("response-channels3-close-detail")).unwrap()
    else {
        panic!("failed")
    };
    assert!(
        <capture::CloseDetailResult>::from_bytes(&r)
            .unwrap()
            .is_some_and(|s| s.starts_with("prox1 did not accept"))
    );
}

fn fixtures_1_4() -> Vec<(&'static str, &'static str, Vec<u8>, Back)> {
    use place::{Place, ServiceLink, ServicePane};
    let list = vec![
        (
            "request-sessions3-pane-place",
            "request payload: sessions3.pane-place(31)",
            req(place::names::PANE_PLACE, (31u64,).to_bytes()),
        ),
        (
            "response-sessions3-pane-place",
            "response payload: returned ok(session((5, 31, this-service, false, false)))",
            ret(Ok::<Place, WitError>(Place::Session(ServicePane {
                session: 5,
                pane: 31,
                link: ServiceLink::ThisService,
                read_only: false,
                tmux: false,
            }))
            .to_bytes()),
        ),
    ];
    list.into_iter()
        .map(|(n, t, (bytes, back))| (n, t, bytes, back))
        .collect()
}

/// Every 1.4 fixture decodes back into the arguments and result it was
/// made from, and the 1.4 function has a request fixture.
#[test]
fn fixtures_1_4_decode() {
    let mut requested = std::collections::BTreeSet::new();
    for (name, _, bytes, back) in fixtures_1_4() {
        let on_disk =
            parse_hex(&std::fs::read_to_string(dir().join(format!("{name}.hex"))).unwrap());
        assert_eq!(on_disk, bytes, "{name}");
        match back {
            Back::Request(fname, args) => {
                let (n, a) = crabitty_plugin_rpc::call::parse_request(&on_disk).unwrap();
                assert_eq!((n.as_str(), a), (fname, args.as_slice()), "{name}");
                requested.insert(fname);
            }
            Back::Returned(result) => {
                assert_eq!(
                    Response::parse(&on_disk).unwrap(),
                    Response::Returned(result.clone()),
                    "{name}"
                );
                let p = <place::PanePlaceResult>::from_bytes(&result).unwrap();
                assert!(matches!(p, Ok(place::Place::Session(s)) if s.pane == 31));
            }
        }
    }
    for f in place::names::HOST {
        assert!(requested.contains(f), "no request fixture for {f}");
    }
}

fn fixtures_1_0() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let open_args = ("~/.ssh/config".to_owned(), OpenMode::Read).to_bytes();
    vec![
        ("control-hello", "Control::Hello (tag 1)", hello().encode()),
        ("control-ready", "Control::Ready (tag 2)", ready().encode()),
        (
            "control-ping",
            "Control::Ping(7) (tag 3)",
            Control::Ping(7).encode(),
        ),
        (
            "control-pong",
            "Control::Pong(7) (tag 4)",
            Control::Pong(7).encode(),
        ),
        (
            "control-cancel",
            "Control::Cancel(5) (tag 5)",
            Control::Cancel(5).encode(),
        ),
        (
            "control-shutdown",
            "Control::Shutdown (tag 6)",
            Control::Shutdown.encode(),
        ),
        (
            "frame-hello",
            "frame on channel 0, flags 0, carrying control-hello",
            frame(0, 0, hello().encode()),
        ),
        (
            "frame-request-fs-open",
            "frame on channel 2 (plugin-initiated), flags OPEN|END, request fs.open(\"~/.ssh/config\", read)",
            frame(
                2,
                flags::OPEN | flags::END,
                request_payload("fs.open", &open_args),
            ),
        ),
        (
            "frame-response-fs-open",
            "frame on channel 2, flags END|HANDLE, response returned ok(0); the descriptor travels beside it",
            frame(
                2,
                flags::END | flags::HANDLE,
                Response::Returned(Ok::<u32, WitError>(0).to_bytes()).payload(),
            ),
        ),
        (
            "request-fs-open",
            "request payload: fs.open(\"~/.ssh/config\", open-mode.read)",
            request_payload("fs.open", &open_args),
        ),
        (
            "response-fs-open-denied",
            "response payload: returned err(error.denied(\"fs.read\"))",
            Response::Returned(Err::<u32, WitError>(WitError::Denied("fs.read".into())).to_bytes())
                .payload(),
        ),
        (
            "request-fs-stat",
            "request payload: fs.stat(\"/etc/ssh/ssh_config\")",
            request_payload("fs.stat", &("/etc/ssh/ssh_config".to_owned(),).to_bytes()),
        ),
        (
            "response-fs-stat",
            "response payload: returned ok((1234, 1700000000000, false))",
            Response::Returned(
                Ok::<(u64, u64, bool), WitError>((1234, 1_700_000_000_000, false)).to_bytes(),
            )
            .payload(),
        ),
        (
            "request-fs-replace",
            "request payload: fs.replace(\"~/.ssh/config.d/x.conf\", \"Host x\\n\")",
            request_payload(
                "fs.replace",
                &(
                    "~/.ssh/config.d/x.conf".to_owned(),
                    Bytes(b"Host x\n".to_vec()),
                )
                    .to_bytes(),
            ),
        ),
        (
            "request-process-run",
            "request payload: process.run({program: \"ssh\", args: [\"-G\", \"--\", \"web1\"], env: [{LANG, C}], stdin: [], timeout-ms: 5000})",
            request_payload("process.run", &(command(),).to_bytes()),
        ),
        (
            "response-process-run",
            "response payload: returned ok({code: some(-1), stdout: \"ok\\n\", stderr: \"\", timed-out: false})",
            Response::Returned(
                Ok::<Output, WitError>(Output {
                    code: Some(-1),
                    stdout: b"ok\n".to_vec(),
                    stderr: Vec::new(),
                    timed_out: false,
                })
                .to_bytes(),
            )
            .payload(),
        ),
        (
            "request-activate",
            "request payload: guest.activate({reason: \"onStartupFinished\", api-version: \"1.0.0-draft.1\", host-version: \"0.0.0\", granted: [\"agent.sock\"], restored-state: none})",
            request_payload(
                "guest.activate",
                &(Activation {
                    reason: "onStartupFinished".into(),
                    api_version: "1.0.0-draft.1".into(),
                    host_version: "0.0.0".into(),
                    granted: vec!["agent.sock".into()],
                    restored_state: None,
                },)
                    .to_bytes(),
            ),
        ),
        (
            "request-run-action",
            "request payload: guest.run-action(\"connect\", some(\"web1\"), {window: some(1), pane: none})",
            request_payload(
                "guest.run-action",
                &(
                    "connect".to_owned(),
                    Some("web1".to_owned()),
                    ActionContext {
                        window: Some(1),
                        pane: None,
                    },
                )
                    .to_bytes(),
            ),
        ),
        (
            "response-guest-err",
            "response payload: returned err(\"no such host\") (result<_, string>)",
            Response::Returned(Err::<(), String>("no such host".into()).to_bytes()).payload(),
        ),
        (
            "response-failed",
            "response payload: status 1 (failed), \"unknown function x.y\"",
            Response::Failed("unknown function x.y".into()).payload(),
        ),
        (
            "value-integers",
            "values: u32 300, s32 -129, s64 -1, u64 2^64-1, bool true",
            (300u32, -129i32, -1i64, u64::MAX)
                .to_bytes()
                .into_iter()
                .chain(true.to_bytes())
                .collect(),
        ),
    ]
}

#[test]
fn fixtures_match_the_encoder() {
    let bless = std::env::var_os("BLESS").is_some();
    let mut missing = Vec::new();
    for (name, title, bytes) in fixtures() {
        let path = dir().join(format!("{name}.hex"));
        if bless {
            std::fs::create_dir_all(dir()).unwrap();
            std::fs::write(&path, to_hex(title, &bytes)).unwrap();
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => assert_eq!(
                parse_hex(&text),
                bytes,
                "{name}: encoder and fixture differ"
            ),
            Err(_) => missing.push(name),
        }
    }
    assert!(missing.is_empty(), "missing fixtures {missing:?}");
}

#[test]
fn fixtures_decode() {
    let read =
        |n: &str| parse_hex(&std::fs::read_to_string(dir().join(format!("{n}.hex"))).unwrap());
    assert_eq!(Control::decode(&read("control-hello")).unwrap(), hello());
    assert_eq!(Control::decode(&read("control-ready")).unwrap(), ready());
    assert_eq!(
        Control::decode(&read("control-shutdown")).unwrap(),
        Control::Shutdown
    );
    let mut d = crabitty_plugin_rpc::FrameDecoder::new();
    d.push(&read("frame-request-fs-open"));
    let f = d.next_frame().unwrap().unwrap();
    assert_eq!((f.channel, f.flags), (2, flags::OPEN | flags::END));
    let (name, args) = crabitty_plugin_rpc::call::parse_request(&f.payload).unwrap();
    assert_eq!(name, "fs.open");
    assert_eq!(
        <(String, OpenMode)>::from_bytes(args).unwrap(),
        ("~/.ssh/config".to_owned(), OpenMode::Read)
    );
    let req = read("request-process-run");
    let (name, args) = crabitty_plugin_rpc::call::parse_request(&req).unwrap();
    assert_eq!(name, "process.run");
    assert_eq!(<(Command,)>::from_bytes(args).unwrap().0, command());
    assert_eq!(
        Response::parse(&read("response-failed")).unwrap(),
        Response::Failed("unknown function x.y".into())
    );
}
