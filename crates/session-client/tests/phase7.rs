//! Phase 7 (`docs/specs/mobile.md` 18.1, 18.4) against the scripted fake
//! daemon: the notice sink on a connection, on its pump and on an attached
//! session (and the unchanged behaviour without one), `DeviceLeave`, and
//! plugin channels without an attachment (feature bit 13).

mod phase6_support;
mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabitty_core::session::{ConnectionState, SessionLink, SessionUpdate};
use crabitty_session_client::{
    ClientError, Connection, DaemonNotice, NoticeReply, NoticeSink, RequestError,
};
use crabitty_session_proto::Message;
use crabitty_session_proto::features;
use crabitty_session_proto::msg::{
    ChannelCloseReason, ControlMsg, DeviceRole, ErrorCode, KnownDaemonInfo, PluginMsg, Role,
};
use phase6_support::{ALL6, accept6, daemon_key, serving6, wire};
use support::{FakeDaemon, attach_with, doc, hello, pair, timing, wait_for};

const T: Duration = Duration::from_secs(5);

// ------------------------------------------------------------------ sinks

/// Records notices and answers with a fixed reply.
struct Recorder {
    seen: Mutex<Vec<DaemonNotice>>,
    reply: fn(&DaemonNotice) -> NoticeReply,
}

impl Recorder {
    fn new(reply: fn(&DaemonNotice) -> NoticeReply) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            reply,
        })
    }

    fn seen(&self) -> Vec<DaemonNotice> {
        self.seen.lock().unwrap().clone()
    }
}

impl NoticeSink for Recorder {
    fn notice(&self, n: DaemonNotice) -> NoticeReply {
        let r = (self.reply)(&n);
        self.seen.lock().unwrap().push(n);
        r
    }
}

/// `Ack` with the next key's id for a rotation, `Continue` otherwise.
fn ack_rotation(n: &DaemonNotice) -> NoticeReply {
    match n {
        DaemonNotice::Rotation { .. } => NoticeReply::Ack {
            next_key_id: [0xA5; 16],
        },
        DaemonNotice::NotifyEpoch(_) => NoticeReply::Continue,
    }
}

fn close_on_anything(_: &DaemonNotice) -> NoticeReply {
    NoticeReply::Close
}

fn rotation() -> ControlMsg {
    ControlMsg::DaemonRotation {
        next_public: daemon_key(),
        sig_old: vec![1; 64],
        sig_next: vec![2; 64],
    }
}

fn known() -> KnownDaemonInfo {
    KnownDaemonInfo {
        key_id: [9; 16],
        name: "box".into(),
        endpoints: vec!["100.64.0.7:7420".into()],
        broker_url: None,
        role: DeviceRole::ReadWrite,
        notify_epoch: 2,
        rotating: false,
        key_changed: false,
        ticket_exp_ms: None,
    }
}

/// Answers `KnownDaemons` with two notices, then the reply.
fn notices_then_reply(c: &ControlMsg) -> Option<Vec<u8>> {
    matches!(c, ControlMsg::KnownDaemons).then(|| {
        let mut b = wire(&rotation());
        b.extend(wire(&ControlMsg::NotifyEpoch { epoch: 4 }));
        b.extend(wire(&ControlMsg::KnownDaemonsReply {
            daemons: vec![known()],
        }));
        b
    })
}

fn acked(seen: &[ControlMsg]) -> bool {
    seen.iter().any(|c| {
        matches!(
            c,
            ControlMsg::RotationAck {
                next_key_id: [0xA5, ..]
            }
        )
    })
}

// ---------------------------------------------- notices on a connection

#[test]
fn without_a_sink_notices_are_kept_for_the_caller_as_before() {
    let (mut c, h) = serving6(ALL6, true, notices_then_reply);
    assert_eq!(c.known_daemons().unwrap().len(), 1);
    let n = c.take_notices();
    assert_eq!(n.len(), 2);
    assert!(matches!(n[0], DaemonNotice::Rotation { .. }));
    assert_eq!(n[1], DaemonNotice::NotifyEpoch(4));
    drop(c);
    assert!(!acked(&h.join().unwrap()), "nothing is answered");
}

#[test]
fn a_sink_receives_the_notices_and_its_ack_is_sent() {
    let (mut c, h) = serving6(ALL6, true, notices_then_reply);
    let sink = Recorder::new(ack_rotation);
    c.set_notice_sink(sink.clone());
    assert_eq!(c.known_daemons().unwrap().len(), 1);
    let seen = sink.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    match &seen[0] {
        DaemonNotice::Rotation { next_public, .. } => assert_eq!(&next_public[..], &daemon_key()),
        n => panic!("{n:?}"),
    }
    assert_eq!(seen[1], DaemonNotice::NotifyEpoch(4));
    assert!(c.take_notices().is_empty(), "the sink took them");
    drop(c);
    assert!(acked(&h.join().unwrap()));
}

#[test]
fn a_sink_set_later_gets_the_notices_kept_so_far() {
    let (mut c, h) = serving6(ALL6, true, notices_then_reply);
    c.known_daemons().unwrap();
    let sink = Recorder::new(ack_rotation);
    c.set_notice_sink(sink.clone());
    assert_eq!(sink.seen().len(), 2);
    assert!(c.take_notices().is_empty());
    drop(c);
    assert!(acked(&h.join().unwrap()));
}

/// `AckEpoch` for an epoch, `Continue` otherwise.
fn ack_epoch(n: &DaemonNotice) -> NoticeReply {
    match n {
        DaemonNotice::NotifyEpoch(epoch) => NoticeReply::AckEpoch { epoch: *epoch },
        DaemonNotice::Rotation { .. } => NoticeReply::Continue,
    }
}

fn epoch_acked(seen: &[ControlMsg]) -> bool {
    seen.iter()
        .any(|c| matches!(c, ControlMsg::NotifyEpochAck { epoch: 4 }))
}

/// Supporter-services 10.2 as amended: `AckEpoch` sends `NotifyEpochAck`
/// on a connection granted `EPOCH_ACK`, and nothing on one without it (a
/// daemon that would close on the unknown kind).
#[test]
fn an_epoch_ack_is_sent_only_when_the_daemon_granted_it() {
    for (granted, want) in [(ALL6 | features::EPOCH_ACK, true), (ALL6, false)] {
        let (mut c, h) = serving6(granted, true, notices_then_reply);
        let sink = Recorder::new(ack_epoch);
        c.set_notice_sink(sink.clone());
        assert_eq!(c.known_daemons().unwrap().len(), 1);
        assert!(sink.seen().contains(&DaemonNotice::NotifyEpoch(4)));
        drop(c);
        assert_eq!(
            epoch_acked(&h.join().unwrap()),
            want,
            "granted {granted:#x}"
        );
    }
}

#[test]
fn a_sink_that_closes_ends_the_connection() {
    let (t, mut d) = pair();
    let h = std::thread::spawn(move || {
        accept6(&mut d, ALL6, true);
        d.recv_control(T, |c| matches!(c, ControlMsg::KnownDaemons))
            .expect("the request");
        d.control(ControlMsg::NotifyEpoch { epoch: 9 });
        d.closed_by_client(T)
    });
    let mut c = Connection::open_with(t, hello(), timing()).unwrap();
    let sink = Recorder::new(close_on_anything);
    c.set_notice_sink(sink.clone());
    let r = c.known_daemons();
    assert!(
        matches!(r, Err(RequestError::Client(ClientError::Transport(_)))),
        "{r:?}"
    );
    assert_eq!(sink.seen(), vec![DaemonNotice::NotifyEpoch(9)]);
    assert!(h.join().unwrap(), "the client closed");
    // Nothing more is sent on it.
    assert!(c.known_daemons().is_err());
}

#[test]
fn next_event_hands_notices_to_the_sink() {
    let (t, mut d) = pair();
    let h = std::thread::spawn(move || {
        accept6(&mut d, ALL6 | features::EVENTS, true);
        d.control(rotation());
        d.control(ControlMsg::EventNotice {
            json: "{\"name\":\"x\"}".into(),
        });
        d.recv_control(T, |c| matches!(c, ControlMsg::RotationAck { .. }))
    });
    let mut c = Connection::open_with(t, hello(), timing()).unwrap();
    let sink = Recorder::new(ack_rotation);
    c.set_notice_sink(sink.clone());
    let e = c.next_event(T).unwrap();
    assert_eq!(e.as_deref(), Some("{\"name\":\"x\"}"));
    assert_eq!(sink.seen().len(), 1);
    assert!(h.join().unwrap().is_some());
}

// ---------------------------------------------- notices on a link

#[test]
fn an_attached_session_without_a_sink_still_drops_and_counts_notices() {
    let (link, mut d, _w) = attach_with(
        features::DEVICES,
        doc(1, 1),
        Role::ReadWrite,
        timing(),
        |_| {},
    );
    d.control(rotation());
    d.control(ControlMsg::NotifyEpoch { epoch: 2 });
    d.control(ControlMsg::LayoutUpdate { doc: doc(2, 1) });
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Layout(v) if v.rev == 2),
    );
    assert!(link.stats().unknown_dropped >= 2);
    assert!(matches!(
        link.info().state,
        ConnectionState::Connected { .. }
    ));
    // The link pings while it lives: end it so the drain ends.
    drop(link);
    let sent = d.drain(Duration::from_millis(300));
    assert!(
        !sent
            .iter()
            .any(|m| matches!(m, Message::Control(ControlMsg::RotationAck { .. }))),
        "{sent:?}"
    );
}

#[test]
fn an_attached_session_hands_notices_to_the_sink_and_acks() {
    let sink = Recorder::new(ack_rotation);
    let s = sink.clone();
    let (link, mut d, _w) = attach_with(
        features::DEVICES,
        doc(1, 1),
        Role::ReadWrite,
        timing(),
        move |c| c.set_notice_sink(s),
    );
    d.control(rotation());
    d.control(ControlMsg::NotifyEpoch { epoch: 2 });
    let ack = d.recv_control(T, |c| matches!(c, ControlMsg::RotationAck { .. }));
    assert_eq!(
        ack,
        Some(ControlMsg::RotationAck {
            next_key_id: [0xA5; 16]
        })
    );
    assert!(support::eventually(T, || sink.seen().len() == 2));
    assert_eq!(sink.seen()[1], DaemonNotice::NotifyEpoch(2));
    assert_eq!(link.stats().unknown_dropped, 0);
    assert!(matches!(
        link.info().state,
        ConnectionState::Connected { .. }
    ));
}

#[test]
fn an_attached_session_whose_sink_closes_ends_for_good() {
    let sink = Recorder::new(close_on_anything);
    let s = sink.clone();
    let dialer = Arc::new(support::QueueDialer::default());
    let dl = dialer.clone();
    let (link, mut d, _w) = attach_with(
        features::DEVICES,
        doc(1, 1),
        Role::ReadWrite,
        timing(),
        move |c| {
            c.set_dialer(dl);
            c.set_notice_sink(s);
        },
    );
    d.control(ControlMsg::NotifyEpoch { epoch: 3 });
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Connection(ConnectionState::Closed(t)) if t.contains("notice")),
    );
    assert!(d.closed_by_client(T));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        dialer.dials.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no reconnect"
    );
}

// ---------------------------------------------------------- DeviceLeave

#[test]
fn device_leave_is_answered_done() {
    let (mut c, h) = serving6(ALL6, false, |m| {
        matches!(m, ControlMsg::DeviceLeave).then(|| wire(&ControlMsg::Done))
    });
    c.device_leave().unwrap();
    drop(c);
    assert!(h.join().unwrap().contains(&ControlMsg::DeviceLeave));
}

#[test]
fn device_leave_needs_devices_and_sends_nothing_without() {
    let (mut c, h) = serving6(features::SERVICES, false, |_| None);
    assert!(matches!(
        c.device_leave(),
        Err(RequestError::Unsupported(_))
    ));
    drop(c);
    assert!(h.join().unwrap().is_empty());
}

#[test]
fn device_leave_refused_by_the_daemon_is_its_error() {
    let (mut c, _h) = serving6(ALL6, true, |m| {
        matches!(m, ControlMsg::DeviceLeave).then(|| {
            wire(&phase6_support::error(
                ErrorCode::Invalid,
                "not a paired device",
            ))
        })
    });
    let r = c.device_leave();
    assert!(
        matches!(
            &r,
            Err(RequestError::Client(ClientError::Daemon {
                code: ErrorCode::Invalid,
                ..
            }))
        ),
        "{r:?}"
    );
}

// ------------------------------------------------- unattached channels

const CHANS: u64 = features::PLUGIN_CHANNELS | features::CHANNELS_UNATTACHED;

/// A connection whose daemon granted `f`; the daemon end runs `script`
/// on its own thread after the hello.
fn channels<R: Send + 'static>(
    f: u64,
    script: impl FnOnce(&mut FakeDaemon) -> R + Send + 'static,
) -> (Connection, std::thread::JoinHandle<R>) {
    let (t, mut d) = pair();
    let h = std::thread::spawn(move || {
        accept6(&mut d, f, true);
        script(&mut d)
    });
    (Connection::open_with(t, hello(), timing()).unwrap(), h)
}

/// The next `ChannelOpen`, answered `ChannelOpened`; its channel number.
fn open_ok(d: &mut FakeDaemon) -> u32 {
    loop {
        if let Message::Plugin(PluginMsg::ChannelOpen { chan, plugin, name }) =
            d.recv(T).expect("a ChannelOpen")
        {
            assert_eq!((plugin.as_str(), name.as_str()), ("agents", "watch"));
            d.send(Message::Plugin(PluginMsg::ChannelOpened { chan }));
            return chan;
        }
    }
}

/// The next plugin message, skipping pings.
fn next_plugin(d: &mut FakeDaemon) -> Option<PluginMsg> {
    loop {
        if let Message::Plugin(p) = d.recv(T)? {
            return Some(p);
        }
    }
}

#[test]
fn open_channel_without_bit_13_is_refused_without_sending() {
    for granted in [features::PLUGIN_CHANNELS, features::CHANNELS_UNATTACHED] {
        let (mut c, h) = channels(granted | features::DEVICES, |d| {
            d.drain(Duration::from_millis(400))
        });
        let r = c.open_channel("agents", "watch");
        assert!(matches!(r, Err(ClientError::Unsupported(_))), "{r:?}");
        drop(c);
        let sent = h.join().unwrap();
        assert!(
            !sent.iter().any(|m| matches!(m, Message::Plugin(_))),
            "{sent:?}"
        );
    }
}

#[test]
fn open_channel_refuses_bad_names_without_sending() {
    let (mut c, h) = channels(CHANS, |d| d.drain(Duration::from_millis(400)));
    for (p, n) in [("", "x"), ("x", ""), (&*"p".repeat(256), "x")] {
        assert!(matches!(
            c.open_channel(p, n),
            Err(ClientError::Protocol(_))
        ));
    }
    drop(c);
    assert!(
        !h.join()
            .unwrap()
            .iter()
            .any(|m| matches!(m, Message::Plugin(_)))
    );
}

#[test]
fn an_unattached_channel_carries_data_both_ways_and_closes() {
    let (mut c, h) = channels(CHANS, |d| {
        let chan = open_ok(d);
        let got = next_plugin(d);
        d.send(Message::Plugin(PluginMsg::ChannelData {
            chan,
            bytes: b"world".to_vec(),
        }));
        (chan, got, next_plugin(d))
    });
    let mut ch = c.open_channel("agents", "watch").unwrap();
    ch.send(b"hello").unwrap();
    assert_eq!(ch.recv(T).unwrap().as_deref(), Some(&b"world"[..]));
    assert_eq!(ch.recv(Duration::from_millis(100)).unwrap(), None);
    ch.close();
    let (chan, got, closed) = h.join().unwrap();
    assert_eq!(
        got,
        Some(PluginMsg::ChannelData {
            chan,
            bytes: b"hello".to_vec()
        })
    );
    assert_eq!(
        closed,
        Some(PluginMsg::ChannelClose {
            chan,
            reason: ChannelCloseReason::Normal
        })
    );
}

#[test]
fn requests_keep_working_while_a_channel_is_open_but_attach_does_not() {
    let (mut c, h) = channels(CHANS | ALL6, |d| {
        let chan = open_ok(d);
        let r = d
            .recv_control(T, |c| matches!(c, ControlMsg::KnownDaemons))
            .is_some();
        // A notice and a pong-worthy ping in between, then the reply.
        d.control(ControlMsg::NotifyEpoch { epoch: 7 });
        d.control(ControlMsg::Ping { nonce: 77 });
        d.control(ControlMsg::KnownDaemonsReply {
            daemons: vec![known()],
        });
        d.send(Message::Plugin(PluginMsg::ChannelData {
            chan,
            bytes: vec![1],
        }));
        let pong = d.recv_control(T, |c| matches!(c, ControlMsg::Pong { nonce: 77 }));
        (r, pong.is_some(), d.drain(Duration::from_millis(300)))
    });
    let mut ch = c.open_channel("agents", "watch").unwrap();
    assert_eq!(c.known_daemons().unwrap()[0].name, "box");
    assert_eq!(c.take_notices(), vec![DaemonNotice::NotifyEpoch(7)]);
    assert_eq!(ch.recv(T).unwrap(), Some(vec![1]));
    let w = Arc::new(support::TestWaker::default());
    let r = c.attach(support::attach_request(Role::ReadWrite), w);
    assert!(matches!(r, Err(ClientError::Unsupported(_))), "attach");
    let (asked, ponged, rest) = h.join().unwrap();
    assert!(asked && ponged);
    assert!(
        !rest.iter().any(|m| matches!(
            m,
            Message::Control(ControlMsg::Attach { .. } | ControlMsg::NewSession { .. })
        )),
        "{rest:?}"
    );
}

#[test]
fn a_pumped_connection_hands_notices_to_its_sink() {
    let (mut c, h) = channels(CHANS | ALL6, |d| {
        open_ok(d);
        d.control(rotation());
        d.recv_control(T, |c| matches!(c, ControlMsg::RotationAck { .. }))
    });
    let sink = Recorder::new(ack_rotation);
    c.set_notice_sink(sink.clone());
    let _ch = c.open_channel("agents", "watch").unwrap();
    assert!(h.join().unwrap().is_some(), "acked through the pump");
    assert_eq!(sink.seen().len(), 1);
    assert!(c.take_notices().is_empty());
}

#[test]
fn a_refused_channel_is_the_daemons_error_and_the_next_one_opens() {
    let (mut c, h) = channels(CHANS, |d| {
        match next_plugin(d) {
            Some(PluginMsg::ChannelOpen { chan, .. }) => {
                d.send(Message::Plugin(PluginMsg::ChannelRefused {
                    chan,
                    message: "no such\u{1b} plugin".into(),
                }));
            }
            m => panic!("{m:?}"),
        }
        open_ok(d)
    });
    let r = c.open_channel("agents", "watch");
    match r {
        Err(ClientError::Daemon { code, message }) => {
            assert_eq!(code, ErrorCode::Failed);
            assert_eq!(message, "no such plugin");
        }
        r => panic!("{r:?}"),
    }
    let ch = c.open_channel("agents", "watch").unwrap();
    let chan = h.join().unwrap();
    assert!(format!("{ch:?}").contains(&chan.to_string()));
}

#[test]
fn a_channel_closed_by_the_daemon_hands_out_what_came_before_then_fails() {
    let (mut c, h) = channels(CHANS, |d| {
        let chan = open_ok(d);
        d.send(Message::Plugin(PluginMsg::ChannelData {
            chan,
            bytes: b"last".to_vec(),
        }));
        d.send(Message::Plugin(PluginMsg::ChannelClose {
            chan,
            reason: ChannelCloseReason::PluginGone,
        }));
        d.drain(Duration::from_millis(500))
    });
    let mut ch = c.open_channel("agents", "watch").unwrap();
    assert_eq!(ch.recv(T).unwrap().as_deref(), Some(&b"last"[..]));
    let e = ch.recv(T).unwrap_err();
    assert!(e.to_string().contains("plugin stopped"), "{e}");
    assert!(ch.send(b"x").is_err());
    drop(ch);
    // The pump pings while the connection lives: drop it so the drain ends.
    drop(c);
    let sent = h.join().unwrap();
    assert!(
        !sent.iter().any(|m| matches!(
            m,
            Message::Plugin(PluginMsg::ChannelData { .. } | PluginMsg::ChannelClose { .. })
        )),
        "nothing after the daemon's close: {sent:?}"
    );
}

#[test]
fn data_for_another_channel_is_dropped() {
    let (mut c, h) = channels(CHANS, |d| {
        let chan = open_ok(d);
        for other in [chan + 1, 0, u32::MAX] {
            d.send(Message::Plugin(PluginMsg::ChannelData {
                chan: other,
                bytes: b"stray".to_vec(),
            }));
        }
        d.send(Message::Plugin(PluginMsg::ChannelOpened { chan: chan + 5 }));
        d.send(Message::Plugin(PluginMsg::ChannelData {
            chan,
            bytes: b"mine".to_vec(),
        }));
        d.drain(Duration::from_millis(300))
    });
    let mut ch = c.open_channel("agents", "watch").unwrap();
    assert_eq!(ch.recv(T).unwrap().as_deref(), Some(&b"mine"[..]));
    drop(ch);
    drop(c);
    let sent = h.join().unwrap();
    assert!(
        !sent
            .iter()
            .any(|m| matches!(m, Message::Control(ControlMsg::Error { .. })))
    );
}

#[test]
fn a_channel_opened_by_the_daemon_closes_the_connection() {
    let (mut c, h) = channels(CHANS, |d| {
        let chan = open_ok(d);
        d.send(Message::Plugin(PluginMsg::ChannelOpen {
            chan: chan + 1,
            plugin: "x".into(),
            name: "y".into(),
        }));
        let e = d.recv_control(T, |c| matches!(c, ControlMsg::Error { .. }));
        (e, d.closed_by_client(T))
    });
    let mut ch = c.open_channel("agents", "watch").unwrap();
    assert!(matches!(
        ch.recv(T),
        Err(ClientError::Protocol(_) | ClientError::Transport(_))
    ));
    let (e, closed) = h.join().unwrap();
    assert!(matches!(
        e,
        Some(ControlMsg::Error {
            code: ErrorCode::Protocol,
            ..
        })
    ));
    assert!(closed);
    assert!(c.known_daemons().is_err());
}

#[test]
fn a_reader_that_does_not_keep_up_is_closed_for_excess() {
    let (mut c, h) = channels(CHANS, |d| {
        let chan = open_ok(d);
        for _ in 0..1100 {
            d.send(Message::Plugin(PluginMsg::ChannelData {
                chan,
                bytes: vec![0; 16],
            }));
        }
        (chan, next_plugin(d))
    });
    let mut ch = c.open_channel("agents", "watch").unwrap();
    let (chan, closed) = h.join().unwrap();
    assert_eq!(
        closed,
        Some(PluginMsg::ChannelClose {
            chan,
            reason: ChannelCloseReason::Limit
        })
    );
    // What was kept is handed out, then the close.
    let mut n = 0;
    while let Ok(Some(_)) = ch.recv(Duration::from_millis(100)) {
        n += 1;
    }
    assert_eq!(n, 1024);
    assert!(ch.recv(Duration::from_millis(10)).is_err());
}

#[test]
fn the_pump_pings_and_a_gone_daemon_ends_the_channel() {
    let (mut c, h) = channels(CHANS, |d| {
        open_ok(d);
        let ping = d.recv_control(T, |c| matches!(c, ControlMsg::Ping { .. }));
        d.close();
        ping
    });
    let mut ch = c.open_channel("agents", "watch").unwrap();
    assert!(h.join().unwrap().is_some(), "a ping while idle");
    let r = ch.recv(T);
    assert!(matches!(r, Err(ClientError::Transport(_))), "{r:?}");
    assert!(ch.send(b"x").is_err());
    assert!(matches!(
        c.open_channel("agents", "watch"),
        Err(ClientError::Transport(_))
    ));
}

#[test]
fn a_daemon_that_never_answers_the_open_times_out() {
    let mut t = timing();
    t.request = Duration::from_millis(300);
    let (tr, mut d) = pair();
    let h = std::thread::spawn(move || {
        accept6(&mut d, CHANS, true);
        let open = next_plugin(&mut d);
        (open, next_plugin(&mut d))
    });
    let mut c = Connection::open_with(tr, hello(), t).unwrap();
    assert!(matches!(
        c.open_channel("agents", "watch"),
        Err(ClientError::Timeout)
    ));
    let (open, close) = h.join().unwrap();
    let Some(PluginMsg::ChannelOpen { chan, .. }) = open else {
        panic!("{open:?}");
    };
    assert_eq!(
        close,
        Some(PluginMsg::ChannelClose {
            chan,
            reason: ChannelCloseReason::Normal
        })
    );
}

#[test]
fn channels_are_capped_at_the_per_client_limit() {
    let (mut c, h) = channels(CHANS, |d| {
        for _ in 0..16 {
            open_ok(d);
        }
        d.drain(Duration::from_millis(300))
    });
    let open: Vec<_> = (0..16)
        .map(|_| c.open_channel("agents", "watch").unwrap())
        .collect();
    assert!(matches!(
        c.open_channel("agents", "watch"),
        Err(ClientError::Unsupported(_))
    ));
    drop(open);
    drop(c);
    let rest = h.join().unwrap();
    assert!(
        !rest
            .iter()
            .any(|m| matches!(m, Message::Plugin(PluginMsg::ChannelOpen { .. }))),
        "the 17th was not sent"
    );
}

#[test]
fn an_oversized_channel_message_is_refused_locally() {
    let (mut c, _h) = channels(CHANS, |d| {
        open_ok(d);
        d.drain(Duration::from_millis(300))
    });
    let mut ch = c.open_channel("agents", "watch").unwrap();
    assert!(matches!(
        ch.send(&vec![0; (64 << 10) + 1]),
        Err(ClientError::Protocol(_))
    ));
    ch.send(&vec![0; 64 << 10]).unwrap();
}
