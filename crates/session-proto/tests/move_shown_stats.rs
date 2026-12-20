//! Bring here (0xBA to 0xBD, feature `MOVE_IN`), who shows a session
//! (0xC2 to 0xC6, feature `SHOWN`) and the figures of the session's
//! machine (0xC7 to 0xC9, feature `HOST_STATS`): the numbers and the bits,
//! a peer without a bit never taking one of its kinds, every cap at its
//! edge and one over in the sender and in the receiver, the rule for the
//! views of peers from other accounts, the worst cases against the control
//! cap, the variant indices of the nested enums (pinned by
//! `tests/fixtures/nested-move-shown-stats.bin`) and the activation token
//! kept out of `Debug`. The golden bytes of one sample of each kind are in
//! `golden.rs` with every other kind.
#![cfg(feature = "codec")]

#[allow(dead_code)] // the golden test uses the rest
mod support;

use std::path::Path;

use crabitty_session_proto::host_stats::{
    Battery, BatteryState, COMMAND_NAME_MAX, COMMAND_OUTPUT_MAX, DiskStat, HostSample,
    STATS_COMMANDS_MAX, STATS_DISKS_MAX,
};
use crabitty_session_proto::ids::{ClientId, PaneId, SessionId, TabId};
use crabitty_session_proto::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{ClientKind, ControlMsg, ErrorCode, Role};
use crabitty_session_proto::sharing::RosterWho;
use crabitty_session_proto::shown::{
    ACTIVATION_TOKEN_MAX, PROCESS_TAG_LEN, SHOWN_SESSIONS_MAX, SHOWN_VIEWS_MAX,
    SHOWN_VIEWS_TOTAL_MAX, ShownSession, ShownView, strip_for_guest,
};
use crabitty_session_proto::text::{MESSAGE_MAX, NAME_MAX, PATH_MAX};
use crabitty_session_proto::{
    Decoder, Encoder, FrameHeader, Lane, Limits, MAX_MAX_FRAME, MIN_MAX_FRAME, Message, ProtoError,
    features, kind_of,
};

use support::samples;

/// The three bits together, what the receiving side of these tests
/// negotiated.
const BITS: u64 = features::MOVE_IN | features::SHOWN | features::HOST_STATS;

fn body(c: &ControlMsg) -> Vec<u8> {
    let b = postcard::to_stdvec(c).unwrap();
    let idx_len = b.iter().position(|x| x & 0x80 == 0).unwrap() + 1;
    b[idx_len..].to_vec()
}

fn raw(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut w = FrameHeader {
        len: u32::try_from(body.len()).unwrap(),
        lane: Lane::Control,
        kind,
        flags: 0,
    }
    .to_bytes()
    .to_vec();
    w.extend_from_slice(body);
    w
}

fn decode(wire: &[u8], features: u64) -> Result<Option<Message>, ProtoError> {
    let mut d = Decoder::new(Limits::default());
    d.set_features(features);
    d.set_max_frame(MAX_MAX_FRAME);
    d.push(wire)?;
    d.next()
}

/// The sender takes `c`, and the receiver gets it back from its frame.
fn passes(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let mut out = Vec::new();
    if Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut out)
        .is_err()
    {
        return false;
    }
    decode(&out, BITS) == Ok(Some(m))
}

/// The sender refuses `c`, and the receiver refuses its raw frame.
fn refused(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let sender = Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut Vec::new())
        .is_err();
    let k = kind_of(&m).1;
    let receiver = matches!(
        decode(&raw(k, &body(c)), BITS),
        Err(ProtoError::TooLarge { .. } | ProtoError::Malformed(_))
    );
    sender && receiver
}

fn all() -> Vec<ControlMsg> {
    samples::move_in()
        .into_iter()
        .chain(samples::shown())
        .chain(samples::host_stats())
        .collect()
}

// ------------------------------------------------------------------ kinds and bits

/// Broken, this shows a kind under another number or name than `WIRE.md`
/// gives it, a kind behind the wrong bit, a bit not offered by this build
/// (on Windows too: the views must not lean on the roster's bit), or a
/// kind given the 1 MiB cap.
#[test]
fn the_kinds_have_their_numbers_and_bits() {
    assert_eq!(
        (features::MOVE_IN, features::SHOWN, features::HOST_STATS),
        (1 << 29, 1 << 30, 1 << 31)
    );
    assert_eq!(features::OFFERED & BITS, BITS, "offered on every system");
    let want: &[(u8, &str, u64)] = &[
        (0xBA, "MoveIn", features::MOVE_IN),
        (0xBB, "MovedIn", features::MOVE_IN),
        (0xBC, "SessionMerged", features::MOVE_IN),
        (0xBD, "BreakPane", features::MOVE_IN),
        (0xC2, "ClientPlace", features::SHOWN),
        (0xC3, "SessionShown", features::SHOWN),
        (0xC4, "RaiseView", features::SHOWN),
        (0xC5, "RaiseDone", features::SHOWN),
        (0xC6, "RaiseAsked", features::SHOWN),
        (0xC7, "StatsSubscribe", features::HOST_STATS),
        (0xC8, "StatsUnsubscribe", features::HOST_STATS),
        (0xC9, "HostStats", features::HOST_STATS),
    ];
    let all = all();
    assert_eq!(all.len(), want.len());
    let l = Limits::default();
    for (c, (kind, name, bit)) in all.iter().zip(want) {
        let m = Message::Control(c.clone());
        assert_eq!(kind_of(&m), (Lane::Control, *kind, *name));
        assert_eq!(m.required_feature(), *bit, "{name}");
        assert_eq!(m.size_cap(&l), l.control_bytes, "{name}: its cap");
        assert!(passes(c), "{name}");
    }
}

/// Broken, this shows a peer that lacks one of the three bits (an older
/// daemon or client) taking a kind of that bit: a client of this build
/// would then send `MoveIn` to a daemon that cannot read it, or a daemon
/// would send `SessionShown` to a client that closes on it. Each bit
/// alone admits exactly its own kinds, and the stream goes on after a
/// refusal.
#[test]
fn a_peer_without_a_bit_never_takes_one_of_its_kinds() {
    for bit in [features::MOVE_IN, features::SHOWN, features::HOST_STATS] {
        for c in all() {
            let m = Message::Control(c.clone());
            let mine = m.required_feature() == bit;
            let wire = raw(kind_of(&m).1, &body(&c));
            // Every other bit of this build, this one left out.
            let without = features::OFFERED & !bit;
            if mine {
                assert!(!m.feature_negotiated(without), "{m:?}");
                let mut d = Decoder::new(Limits::default());
                d.set_features(without);
                d.set_max_frame(MAX_MAX_FRAME);
                d.push(&wire).unwrap();
                d.push(&raw(0x04, &[7])).unwrap();
                assert_eq!(d.next(), Err(ProtoError::Feature(bit)), "{m:?}");
                assert_eq!(
                    d.next(),
                    Ok(Some(Message::Control(ControlMsg::Ping { nonce: 7 }))),
                    "the stream goes on"
                );
                assert_eq!(decode(&wire, bit), Ok(Some(m)), "its own bit suffices");
            } else {
                assert!(m.feature_negotiated(without | m.required_feature()));
                assert_eq!(
                    decode(&wire, bit),
                    Err(ProtoError::Feature(m.required_feature())),
                    "{m:?} under another bit"
                );
            }
        }
    }
    // The answer to a pane that leaves is `MovedIn`, under the same bit:
    // a client that may send `BreakPane` can read its answer, whatever
    // else it negotiated.
    let answer = Message::Control(ControlMsg::MovedIn {
        call: 1,
        outcome: MoveOutcome::NeedsConfirm(String::new()),
    });
    assert!(answer.feature_negotiated(features::MOVE_IN));
    assert!(!answer.feature_negotiated(features::OFFERED & !features::MOVE_IN));
}

// ------------------------------------------------------------------ bring here

fn done(name: usize, tabs: usize, panes: usize) -> ControlMsg {
    ControlMsg::MovedIn {
        call: 1,
        outcome: MoveOutcome::Done {
            session: SessionId(1),
            name: "n".repeat(name),
            tabs: vec![TabId(1); tabs],
            panes: vec![PaneId(1); panes],
            source_ended: false,
        },
    }
}

/// Broken, this shows a name, a sentence or a list of a move's answer
/// taken over its cap (a hostile daemon could make a client hold a list
/// of any length), or one at its cap refused.
#[test]
fn a_moves_answer_holds_at_most_its_name_sentence_and_lists() {
    let l = Limits::default();
    let most = l.layout_panes + l.layout_tray;
    assert!(passes(&done(NAME_MAX, l.layout_tabs, most)));
    assert!(refused(&done(NAME_MAX + 1, 1, 1)));
    assert!(refused(&done(1, l.layout_tabs + 1, 1)));
    assert!(refused(&done(1, 1, most + 1)));
    let ask = |n: usize| ControlMsg::MovedIn {
        call: 1,
        outcome: MoveOutcome::NeedsConfirm("q".repeat(n)),
    };
    assert!(passes(&ask(MESSAGE_MAX)));
    assert!(refused(&ask(MESSAGE_MAX + 1)));
    let no = |n: usize| ControlMsg::MovedIn {
        call: 1,
        outcome: MoveOutcome::Refused {
            code: ErrorCode::Forbidden,
            text: "r".repeat(n),
        },
    };
    assert!(passes(&no(MESSAGE_MAX)));
    assert!(refused(&no(MESSAGE_MAX + 1)));
    let merged = |n: usize| ControlMsg::SessionMerged {
        session: SessionId(1),
        into: SessionId(2),
        into_name: "m".repeat(n),
    };
    assert!(passes(&merged(NAME_MAX)));
    assert!(refused(&merged(NAME_MAX + 1)));
    let brk = |name: Option<String>| ControlMsg::BreakPane {
        call: 1,
        pane: PaneId(2),
        name,
        free_name: true,
    };
    assert!(passes(&brk(None)));
    assert!(passes(&brk(Some("b".repeat(NAME_MAX)))));
    assert!(refused(&brk(Some("b".repeat(NAME_MAX + 1)))));
    // A request has no list: every value of it is the daemon's to answer.
    assert!(passes(&ControlMsg::MoveIn {
        call: u32::MAX,
        into: MoveInto::Session(SessionId(u64::MAX)),
        what: MoveWhat::Pane {
            session: SessionId(u64::MAX),
            pane: PaneId(u64::MAX),
            beside: Some(PaneId(u64::MAX)),
            axis: None,
        },
        select: true,
        confirmed: true,
    }));
    // A pane that arrives as a tab (feature `PANE_MOVES`) travels in the
    // same kind.
    assert!(passes(&ControlMsg::MoveIn {
        call: u32::MAX,
        into: MoveInto::Attached,
        what: MoveWhat::PaneAsTab {
            session: SessionId(u64::MAX),
            pane: PaneId(u64::MAX),
        },
        select: false,
        confirmed: false,
    }));
    // So does a tab with its place (the daemon clamps the place).
    assert!(passes(&ControlMsg::MoveIn {
        call: u32::MAX,
        into: MoveInto::Session(SessionId(u64::MAX)),
        what: MoveWhat::TabAt {
            session: SessionId(u64::MAX),
            tab: TabId(u64::MAX),
            index: u16::MAX,
        },
        select: true,
        confirmed: false,
    }));
}

/// Broken, this shows the pane moves' bit moved onto another bit, or not
/// offered by this build on some system (a window would grey the moves
/// against a daemon that makes them).
#[test]
fn pane_moves_have_their_bit_and_it_is_offered() {
    assert_eq!(features::PANE_MOVES, 1 << 23);
    assert_eq!(
        features::OFFERED & features::PANE_MOVES,
        features::PANE_MOVES
    );
    for other in [
        features::PRELUDE,
        features::SHARING,
        features::MOVE_IN,
        features::REMOTE_MARKS,
    ] {
        assert_eq!(features::PANE_MOVES & other, 0);
    }
}

// ------------------------------------------------------------------ who shows a session

fn view(who: RosterWho, placed: bool) -> ShownView {
    ShownView {
        client: ClientId(u64::MAX),
        kind: ClientKind::Mobile,
        who,
        role: Role::ReadOnly,
        connected: true,
        process: placed.then_some([0xFF; PROCESS_TAG_LEN]),
        window: placed.then_some(u64::MAX),
        raise: placed,
    }
}

fn shown(sessions: usize, views: usize) -> ControlMsg {
    ControlMsg::SessionShown {
        sessions: (0..sessions)
            .map(|i| ShownSession {
                session: SessionId(u64::MAX - i as u64),
                views: (0..views).map(|_| view(RosterWho::Owner, true)).collect(),
            })
            .collect(),
    }
}

/// Broken, this shows a list of views over its caps taken, or the
/// largest list there can be (every session, every view, every number at
/// its widest) over the 64 KiB control cap, so that a daemon at its
/// largest settings could not send it.
#[test]
fn the_views_hold_at_most_their_sessions_and_views() {
    assert!(passes(&shown(SHOWN_SESSIONS_MAX, 0)));
    assert!(refused(&shown(SHOWN_SESSIONS_MAX + 1, 0)));
    assert!(passes(&shown(1, SHOWN_VIEWS_MAX)));
    assert!(refused(&shown(1, SHOWN_VIEWS_MAX + 1)));
    // Over every session together.
    let per = SHOWN_VIEWS_TOTAL_MAX / 5;
    assert!(passes(&shown(5, per)));
    let mut over = shown(5, per);
    if let ControlMsg::SessionShown { sessions } = &mut over {
        sessions[0].views.push(view(RosterWho::Owner, true));
    }
    assert!(refused(&over));
    // The worst case: every session and the most views, all at their
    // widest, fits the control cap.
    let mut worst = shown(SHOWN_SESSIONS_MAX, 0);
    if let ControlMsg::SessionShown { sessions } = &mut worst {
        let mut left = SHOWN_VIEWS_TOTAL_MAX;
        for s in sessions.iter_mut() {
            let n = left.min(SHOWN_VIEWS_MAX);
            s.views = (0..n).map(|_| view(RosterWho::Owner, true)).collect();
            left -= n;
        }
        assert_eq!(left, 0);
    }
    let l = Limits::default();
    assert!(
        body(&worst).len() < l.control_bytes,
        "{}",
        body(&worst).len()
    );
    assert!(passes(&worst));
}

/// Broken, this shows a view of a peer from another account carrying a
/// process, a window or a raise taken by a receiver (or sent by the
/// daemon): an owner's client would then try to raise a window of
/// another account, or learn which process of it shows the session.
#[test]
fn a_guests_view_never_carries_its_place() {
    let with = |v: ShownView| ControlMsg::SessionShown {
        sessions: vec![ShownSession {
            session: SessionId(1),
            views: vec![view(RosterWho::Owner, true), v],
        }],
    };
    assert!(passes(&with(view(RosterWho::Account, false))));
    assert!(refused(&with(view(RosterWho::Account, true))));
    for part in 0..3 {
        let mut v = view(RosterWho::Account, false);
        match part {
            0 => v.process = Some([1; PROCESS_TAG_LEN]),
            1 => v.window = Some(1),
            _ => v.raise = true,
        }
        assert!(refused(&with(v)), "{part}");
    }
    // A device and the owner may carry it.
    assert!(passes(&with(view(RosterWho::Device, true))));
}

/// Broken, this shows the list a peer from another account is sent still
/// carrying the owner's processes, windows or raises, or the list the
/// daemon strips refused by the codec.
#[test]
fn the_list_for_a_guest_reader_is_stripped_and_travels() {
    let mut c = shown(3, 4);
    if let ControlMsg::SessionShown { sessions } = &mut c {
        strip_for_guest(sessions);
        for v in sessions.iter().flat_map(|s| &s.views) {
            assert_eq!((v.process, v.window, v.raise), (None, None, false));
        }
    }
    assert!(passes(&c));
}

fn raise(token: Option<String>) -> ControlMsg {
    ControlMsg::RaiseView {
        call: 1,
        session: SessionId(1),
        client: ClientId(2),
        token,
        focus: Some((TabId(1), PaneId(2))),
    }
}

fn asked(token: Option<String>) -> ControlMsg {
    ControlMsg::RaiseAsked {
        session: SessionId(1),
        token,
        focus: None,
    }
}

/// Broken, this shows an activation token over 256 bytes, an empty one,
/// or one with a control character or a byte that is not ASCII passed
/// to a desktop (in a request or when it is passed on).
#[test]
fn an_activation_token_is_short_printable_ascii() {
    for make in [raise, asked] {
        assert!(passes(&make(None)));
        assert!(passes(&make(Some("t".repeat(ACTIVATION_TOKEN_MAX)))));
        assert!(passes(&make(Some(" ~".into()))));
        assert!(refused(&make(Some("t".repeat(ACTIVATION_TOKEN_MAX + 1)))));
        for bad in ["", "a\nb", "a\u{1b}b", "a\u{7f}", "é", "a\u{202E}"] {
            assert!(refused(&make(Some(bad.into()))), "{bad:?}");
        }
    }
}

/// Broken, this shows an activation token in a `{:?}` print (a log
/// line), where whoever reads the log could bring a window forward.
#[test]
fn an_activation_token_is_redacted_in_debug() {
    for c in [
        raise(Some("_TIME_SECRET_77".into())),
        asked(Some("_TIME_SECRET_77".into())),
    ] {
        let text = format!("{c:?}");
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains("token: <redacted>"), "{text}");
    }
}

// ------------------------------------------------------------------ figures of the machine

fn subscribe(disks: Vec<String>, commands: Vec<String>) -> ControlMsg {
    ControlMsg::StatsSubscribe {
        every_ms: 0,
        what: u32::MAX,
        disks,
        commands,
    }
}

/// Broken, this shows a subscription with more than four disks, a disk
/// path over the path limit, empty or with NUL, more than eight commands,
/// or a command named by anything but a short identifier (a command line)
/// taken; or the period and the figure bits refused instead of being the
/// daemon's to clamp and ignore.
#[test]
fn a_subscription_holds_at_most_its_disks_and_command_names() {
    let p = |n: usize| "p".repeat(n);
    assert!(passes(&subscribe(
        vec![p(PATH_MAX); STATS_DISKS_MAX],
        Vec::new()
    )));
    assert!(refused(&subscribe(
        vec!["/".into(); STATS_DISKS_MAX + 1],
        Vec::new()
    )));
    assert!(refused(&subscribe(vec![p(PATH_MAX + 1)], Vec::new())));
    assert!(refused(&subscribe(vec![String::new()], Vec::new())));
    assert!(refused(&subscribe(vec!["/a\0b".into()], Vec::new())));
    let name = |n: usize| "c".repeat(n);
    assert!(passes(&subscribe(
        Vec::new(),
        vec![name(COMMAND_NAME_MAX); STATS_COMMANDS_MAX]
    )));
    assert!(refused(&subscribe(
        Vec::new(),
        vec!["c".into(); STATS_COMMANDS_MAX + 1]
    )));
    assert!(refused(&subscribe(
        Vec::new(),
        vec![name(COMMAND_NAME_MAX + 1)]
    )));
    for bad in ["", "uptime -p", "a;b", "../x", "a.b", "wé"] {
        assert!(refused(&subscribe(Vec::new(), vec![bad.into()])), "{bad:?}");
    }
    assert!(passes(&ControlMsg::StatsUnsubscribe));
}

fn sample() -> HostSample {
    HostSample {
        at_ms: u64::MAX,
        cpu_permille: Some(1000),
        load_x100: Some([u32::MAX; 3]),
        mem_total: Some(u64::MAX),
        mem_avail: Some(u64::MAX),
        swap_total: Some(u64::MAX),
        swap_free: Some(u64::MAX),
        disks: (0..STATS_DISKS_MAX)
            .map(|i| DiskStat {
                index: u8::try_from(i).unwrap(),
                free: Some(u64::MAX),
                total: Some(u64::MAX),
            })
            .collect(),
        battery: Some(Battery {
            percent: 100,
            state: BatteryState::Full,
        }),
        uptime_s: Some(u64::MAX),
        commands: (0..STATS_COMMANDS_MAX)
            .map(|i| {
                (
                    format!("{i}{}", "c".repeat(COMMAND_NAME_MAX - 1)),
                    "o".repeat(COMMAND_OUTPUT_MAX),
                )
            })
            .collect(),
    }
}

/// Broken, this shows a sample with a share over 1000, a charge over 100,
/// a disk's place outside the subscription, more than four disks or eight
/// commands, a bad command name or more than 256 bytes of a command's
/// output taken; or the widest sample there can be refused or over the
/// control cap.
#[test]
fn a_sample_holds_its_ranges_and_caps() {
    let s = sample();
    assert!(passes(&ControlMsg::HostStats(s.clone())));
    assert!(body(&ControlMsg::HostStats(s.clone())).len() < Limits::default().control_bytes);
    let bad = |f: &dyn Fn(&mut HostSample)| {
        let mut x = sample();
        f(&mut x);
        refused(&ControlMsg::HostStats(x))
    };
    assert!(bad(&|x| x.cpu_permille = Some(1001)));
    assert!(bad(&|x| {
        x.battery = Some(Battery {
            percent: 101,
            state: BatteryState::Charging,
        });
    }));
    assert!(bad(&|x| x.disks[0].index = 4));
    assert!(bad(&|x| x.disks.push(DiskStat {
        index: 0,
        free: None,
        total: None,
    })));
    assert!(bad(&|x| x.commands.push(("c".into(), String::new()))));
    assert!(bad(&|x| x.commands[0].0 = "c".repeat(COMMAND_NAME_MAX + 1)));
    assert!(bad(&|x| x.commands[0].0 = "rm -rf".into()));
    assert!(bad(
        &|x| x.commands[0].1 = "o".repeat(COMMAND_OUTPUT_MAX + 1)
    ));
    // The guest's sample travels.
    let mut g = sample();
    g.strip_for_guest();
    assert!(passes(&ControlMsg::HostStats(g)));
}

// ------------------------------------------------------------------ nested enums

/// Broken, this shows a variant of `MoveInto`, `MoveWhat`, `MoveOutcome`
/// or `BatteryState` moved, or a `None` written otherwise: a peer of
/// another build would read a tab as a session, a refusal as a question,
/// or a full battery as discharging.
#[test]
fn nested_enums_are_pinned_and_round_trip() {
    let mut bytes = Vec::new();
    let mut e = Encoder::new(MIN_MAX_FRAME, false);
    for c in samples::move_shown_stats_nested() {
        e.encode(&Message::Control(c), &mut bytes).unwrap();
    }
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nested-move-shown-stats.bin");
    if std::env::var_os("SESSION_PROTO_BLESS").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    let want = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(want == bytes, "{} differs", path.display());
    let mut d = Decoder::new(Limits::default());
    d.set_features(BITS);
    d.set_max_frame(MAX_MAX_FRAME);
    d.push(&want).unwrap();
    for c in samples::move_shown_stats_nested() {
        assert_eq!(d.next(), Ok(Some(Message::Control(c))));
    }
    assert_eq!(d.next(), Ok(None));
}

/// Broken, this shows a sample of these kinds that does not survive the
/// scheduler with compression at the smallest frame, or a strict prefix
/// or a lengthened body of one taken.
#[test]
fn every_sample_round_trips_and_cut_bodies_are_refused() {
    let all: Vec<ControlMsg> = all()
        .into_iter()
        .chain(samples::move_shown_stats_nested())
        .collect();
    for zstd in [false, true] {
        let mut e = Encoder::new(MIN_MAX_FRAME, zstd);
        for c in &all {
            e.queue(&Message::Control(c.clone())).unwrap();
        }
        let mut wire = Vec::new();
        while e.next_frame(&mut wire).is_some() {}
        let mut d = Decoder::new(Limits::default());
        d.set_features(BITS | features::ZSTD);
        d.set_max_frame(MIN_MAX_FRAME);
        let mut got = Vec::new();
        for chunk in wire.chunks(61) {
            d.push(chunk).unwrap();
            while let Some(m) = d.next().unwrap() {
                got.push(m);
            }
        }
        let want: Vec<Message> = all.iter().cloned().map(Message::Control).collect();
        assert_eq!(got, want, "zstd {zstd}");
    }
    for c in &all {
        let b = body(c);
        let k = kind_of(&Message::Control(c.clone())).1;
        for cut in 0..b.len() {
            assert!(decode(&raw(k, &b[..cut]), BITS).is_err(), "{c:?} at {cut}");
        }
        let mut more = b.clone();
        more.push(0);
        assert!(decode(&raw(k, &more), BITS).is_err(), "{c:?} lengthened");
    }
}
