use super::*;
use crabitty_session_proto::msg::ErrorCode;
use crabitty_session_transport::SshFailure;
use std::sync::Mutex;

/// The window's own table of inputs (lane by lane the same rows as its
/// connector's test): every way a channel to a host fails or ends, and the
/// kind each must give.
#[test]
fn every_way_a_channel_fails_or_ends_has_the_windows_kind() {
    // Broken, the command would tell a person something else than the
    // History tab for the same host (offline read as needs sign-in, a
    // switched-off audit log read as refused, and so on).
    let ssh = |f: SshFailure| ClientError::Transport(TransportError::Ssh(f));
    for (f, k) in [
        (SshFailure::Refused, ReachKind::Offline),
        (SshFailure::TimedOut, ReachKind::Offline),
        (SshFailure::NameNotResolved, ReachKind::Offline),
        (SshFailure::PermissionDenied, ReachKind::NeedsSignIn),
        (SshFailure::HostKeyUnknown, ReachKind::HostKeyUnknown),
        (SshFailure::HostKeyChanged, ReachKind::HostKeyChanged),
        (SshFailure::CommandNotFound, ReachKind::NoProgram),
        (
            SshFailure::Other {
                message: "x".into(),
                exit: Some(1),
            },
            ReachKind::Other,
        ),
    ] {
        assert_eq!(dial_kind(&ssh(f.clone())), k, "{f:?}");
        assert_eq!(open_kind(&ssh(f.clone())), k, "{f:?}");
    }
    assert_eq!(
        dial_kind(&ClientError::Transport(TransportError::NotRunning)),
        ReachKind::Offline
    );
    assert_eq!(
        dial_kind(&ClientError::Transport(TransportError::Io(
            std::io::Error::other("broken pipe")
        ))),
        ReachKind::Offline
    );
    assert_eq!(dial_kind(&ClientError::Timeout), ReachKind::Offline);
    let refused = |reason| ClientError::Refused {
        reason,
        message: "m".into(),
    };
    assert_eq!(
        dial_kind(&refused(RefuseReason::Version)),
        ReachKind::TooOld
    );
    assert_eq!(
        dial_kind(&refused(RefuseReason::Forbidden)),
        ReachKind::Refused
    );
    assert_eq!(dial_kind(&refused(RefuseReason::Limit)), ReachKind::Other);
    assert_eq!(
        dial_kind(&ClientError::Transport(TransportError::Peer("uid".into()))),
        ReachKind::Refused
    );
    let daemon = |m: &str| ClientError::Daemon {
        code: ErrorCode::Failed,
        message: m.into(),
    };
    // The daemon's sentences, copied as the window has them.
    for m in [
        "the plugin is not running",
        "no such plugin",
        "the plugin serves no such channel",
        "plugins are not running",
        "plugin channels are not available",
    ] {
        assert!(NO_PLUGIN_WORDS.contains(&m), "{m}");
        assert_eq!(open_kind(&daemon(m)), ReachKind::NoPlugin, "{m}");
    }
    for m in [
        "read-only clients cannot open this channel",
        "not attached",
        "the plugin refused the channel",
        "No connection can open this.",
    ] {
        assert!(REFUSED_WORDS.contains(&m), "{m}");
        assert_eq!(open_kind(&daemon(m)), ReachKind::Refused, "{m}");
    }
    assert_eq!(
        open_kind(&daemon(
            "Only a connection from this machine or over ssh can open this."
        )),
        ReachKind::Refused
    );
    assert_eq!(open_kind(&daemon("too many channels")), ReachKind::Other);
    assert_eq!(open_kind(&ClientError::Timeout), ReachKind::Other);
    assert_eq!(close_kind(ChannelCloseCause::LinkEnded), ReachKind::Offline);
    assert_eq!(
        close_kind(ChannelCloseCause::PluginGone),
        ReachKind::NoPlugin
    );
    for c in [
        ChannelCloseCause::Normal,
        ChannelCloseCause::Limit,
        ChannelCloseCause::Detached,
    ] {
        assert_eq!(close_kind(c), ReachKind::Other, "{c:?}");
    }
}

/// A pipe of a test: answers each message it is sent with the same bytes,
/// then ends as `end` says once `left` messages were answered.
struct Echo {
    queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    left: usize,
    end: &'static str,
}

impl Pipe for Echo {
    fn send(&mut self, data: &[u8]) -> Result<(), ClientError> {
        self.queue.lock().unwrap().push_back(data.to_vec());
        Ok(())
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ClientError> {
        if self.left == 0 {
            return Err(ClientError::Transport(TransportError::Io(
                std::io::Error::other(format!("{CLOSED_PREFIX}{}", self.end)),
            )));
        }
        if let Some(b) = self.queue.lock().unwrap().pop_front() {
            self.left -= 1;
            return Ok(Some(b));
        }
        std::thread::sleep(timeout.min(Duration::from_millis(5)));
        Ok(None)
    }
}

fn events_until(h: &mut ClientHost, until: impl Fn(&[ChannelEvent]) -> bool) -> Vec<ChannelEvent> {
    let end = Instant::now() + Duration::from_secs(10);
    let mut all = Vec::new();
    while Instant::now() < end {
        all.extend(h.poll(Duration::from_millis(20)));
        if until(&all) {
            break;
        }
    }
    all
}

fn open_service(h: &mut ClientHost) -> u64 {
    let args = (
        None::<String>,
        PLUGIN_ID.to_owned(),
        proto::CHANNEL.to_owned(),
    )
        .to_bytes();
    let b = h.call(capture_names::OPEN_HOST, &args).unwrap();
    Result::<u64, WitError>::from_bytes(&b).unwrap().unwrap()
}

#[test]
fn a_channel_carries_messages_both_ways_and_says_how_it_ended() {
    // Broken, a message would be lost on the way through the channel's
    // thread, or its end would come without the kind the window gives
    // (the plugin stopping there is `no-plugin`).
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    let q = Arc::clone(&queue);
    let open: OpenPipe = Arc::new(move |_: Duration| -> Result<Box<dyn Pipe>, ClientError> {
        Ok(Box::new(Echo {
            queue: Arc::clone(&q),
            left: 1,
            end: "the plugin stopped",
        }) as Box<dyn Pipe>)
    });
    let mut h = ClientHost::new(HostOptions {
        service: Target::Custom(open),
        ..HostOptions::default()
    });
    let chan = open_service(&mut h);
    let ev = events_until(&mut h, |e| {
        e.iter().any(|x| matches!(x, ChannelEvent::Opened(_)))
    });
    assert!(
        ev.iter()
            .any(|x| matches!(x, ChannelEvent::Opened(o) if o.chan == chan))
    );
    let sent = h
        .call(
            channel_names::CHANNELS_SEND,
            &(chan, Bytes(b"hello".to_vec())).to_bytes(),
        )
        .unwrap();
    assert!(Result::<(), WitError>::from_bytes(&sent).unwrap().is_ok());
    let ev = events_until(&mut h, |e| {
        e.iter().any(|x| matches!(x, ChannelEvent::Closed(..)))
    });
    assert!(
        ev.iter()
            .any(|x| matches!(x, ChannelEvent::Data(c, b) if *c == chan && b == b"hello")),
        "{ev:?}"
    );
    assert!(
        ev.iter().any(|x| matches!(
            x,
            ChannelEvent::Closed(c, CloseReason::PluginGone) if *c == chan
        )),
        "{ev:?}"
    );
    let k = h.call(rh::names::CLOSE_KIND, &(chan,).to_bytes()).unwrap();
    assert_eq!(
        rh::CloseKindResult::from_bytes(&k).unwrap(),
        Some(ReachKind::NoPlugin)
    );
}

#[test]
fn a_channel_that_does_not_open_in_time_ends_as_offline() {
    // Broken, a daemon or host that never answers would hold the command
    // forever instead of ending at its deadline.
    let open: OpenPipe = Arc::new(|_: Duration| -> Result<Box<dyn Pipe>, ClientError> {
        std::thread::sleep(Duration::from_secs(5));
        Err(ClientError::Timeout)
    });
    let mut h = ClientHost::new(HostOptions {
        service: Target::Custom(open),
        deadline: Duration::from_millis(200),
        ..HostOptions::default()
    });
    let started = Instant::now();
    let chan = open_service(&mut h);
    let ev = events_until(&mut h, |e| {
        e.iter().any(|x| matches!(x, ChannelEvent::Closed(..)))
    });
    assert!(
        ev.iter()
            .any(|x| matches!(x, ChannelEvent::Closed(c, _) if *c == chan))
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    let k = h.call(rh::names::CLOSE_KIND, &(chan,).to_bytes()).unwrap();
    assert_eq!(
        rh::CloseKindResult::from_bytes(&k).unwrap(),
        Some(ReachKind::Offline)
    );
}

#[test]
fn no_daemon_reads_as_not_running_and_nothing_else_is_answered() {
    // Broken, a daemon that does not run would read as a failure (the
    // command would say "could not be read" for an ordinary state), or the
    // host would answer calls it does not know.
    let mut h = ClientHost::new(HostOptions::default());
    let chan = open_service(&mut h);
    let ev = h.poll(Duration::from_millis(10));
    assert!(
        ev.iter()
            .any(|x| matches!(x, ChannelEvent::Closed(c, _) if *c == chan))
    );
    let d = h
        .call(capture_names::CLOSE_DETAIL, &(chan,).to_bytes())
        .unwrap();
    let d = Option::<String>::from_bytes(&d).unwrap().unwrap();
    assert!(d.contains("is not running"), "{d}");
    assert!(h.call("timers.start", &[]).is_err());
    assert!(h.call(rh::names::SHARES_READ, &[]).is_err());
    // An alias the transport would refuse never starts anything.
    let bad = (
        "-oProxyCommand=x".to_owned(),
        PLUGIN_ID.to_owned(),
        proto::CHANNEL.to_owned(),
        8000u32,
    )
        .to_bytes();
    let r = h.call(rh::names::OPEN_HOST_QUIET, &bad).unwrap();
    assert!(Result::<u64, WitError>::from_bytes(&r).unwrap().is_err());
    assert!(h.dialled().is_empty());
}
