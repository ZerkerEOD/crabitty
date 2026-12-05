//! MTERM's tests (mobile spec 20.1): the pieces without a daemon, then
//! attach, detach, resume, the background grace, roaming and the
//! read-only role against a `TestDaemon` with the software renderer
//! (Linux hosts only; the daemon is a dev-dependency and never in the
//! phone graph).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_device_agent::NoticeAction;
use crabitty_session_client::{DaemonNotice, Dialer, NoticeReply, NoticeSink};
use crabitty_session_transport::{ShutdownHandle, Transport, TransportError};

use super::dial::{Connector, DialState, Dialed, HostInfo, MobileDialer, key_id, sink};
use super::session::{hello, parse_session, session_hex};
use super::surface;
use crate::api::{CoreError, DeviceRole, RouteKind, RoutePref};

/// Waits until `f` holds (at most 20 s).
#[cfg(target_os = "linux")] // used by the test daemon tests
pub(super) fn until(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ------------------------------------------------------- without a daemon

#[test]
fn host_and_session_ids_cross_as_hex() {
    let k = key_id("00112233445566778899aabbccddeeff").unwrap();
    assert_eq!(k.hex(), "00112233445566778899aabbccddeeff");
    assert!(key_id("00112233445566778899AABBCCDDEEFF").is_err());
    assert!(key_id("0011").is_err());
    let id = crabitty_session_proto::ids::SessionId(0x1f2e);
    assert_eq!(session_hex(id), "1f2e");
    assert_eq!(parse_session("1f2e").unwrap(), id);
    assert!(parse_session("").is_err());
    assert!(parse_session("xyz").is_err());
    assert!(parse_session("11111111111111111").is_err());
}

/// What the term module writes is what `last-view.json` and `hosts.json`
/// accept, for odd and even lengths alike (session 3 is `"3"`).
#[test]
fn session_ids_round_trip_through_the_last_view_file() {
    use crate::hosts::model::{LastViewFile, is_session_id};
    use crabitty_session_proto::ids::SessionId;
    for n in [0, 1, 3, 0xf, 0x10, 0xabc, 0xff, 0x100, 0x1f2e, u64::MAX] {
        let hex = session_hex(SessionId(n));
        assert!(is_session_id(&hex), "{hex}");
        let file = LastViewFile {
            v: 1,
            host: "ab".repeat(16),
            session: hex.clone(),
            pane: Some(2),
            scroll: None,
        };
        let back = LastViewFile::from_json(&file.to_json().unwrap()).unwrap();
        assert_eq!(back, file);
        assert_eq!(parse_session(&back.session).unwrap(), SessionId(n));
    }
    // Not what the writer produces: refused.
    for bad in ["", "00ff", "0a", "FF", "x", "11111111111111111", " 1"] {
        assert!(!is_session_id(bad), "{bad:?}");
    }
}

#[test]
fn the_hello_is_a_phones_with_frames_by_route() {
    use crabitty_session_proto::features;
    let mut info = HostInfo {
        role: DeviceRole::ReadWrite,
        pref: RoutePref::Auto,
        hosted: false,
    };
    let h = hello(&info);
    assert_eq!(
        h.client_kind,
        crabitty_session_proto::msg::ClientKind::Mobile
    );
    assert_ne!(h.features & features::CHANNELS_UNATTACHED, 0);
    // A phone shows no list of programs, so it does not offer the calls.
    assert_eq!(h.features & features::CONTROL, 0);
    assert_eq!(h.max_frame, 256 * 1024);
    info.hosted = true;
    assert_eq!(hello(&info).max_frame, 64 * 1024);
    info.pref = RoutePref::DirectOnly;
    assert_eq!(hello(&info).max_frame, 256 * 1024);
}

#[test]
fn a_surface_records_the_view_until_a_session_draws() {
    assert!(surface::android(0, 10, 10, 1.0).is_err());
    assert!(surface::ios(1, 0, 10, 1.0).is_err());
    assert!(surface::ios(1, 10, 10, f32::NAN).is_err());
    let s = surface::android(0x1000, 1080, 1920, 2.75).unwrap();
    assert_eq!(s.target(), surface::Target::Android(0x1000));
    surface::resize(&s, 1920, 1080, 2.75);
    surface::resize(&s, 0, 1080, 2.75); // ignored
    surface::set_visible(&s, false);
    surface::vsync(&s, 1);
    let v = s.view();
    assert_eq!((v.width, v.height, v.visible), (1920, 1080, false));
    assert_eq!(v.font_pt, surface::DEFAULT_FONT_PT);
    s.set_font_size(100.0);
    assert_eq!(s.view().font_pt, 32.0);
    assert_eq!(surface::backend(&s), "");
    surface::release(&s);
    surface::release(&s);
}

/// A connector over a function, counting connects.
struct FnConnector {
    connects: AtomicU32,
    epochs: Mutex<Vec<u32>>,
    make: Box<dyn Fn() -> Result<Box<dyn Transport>, CoreError> + Send + Sync>,
}

impl Connector for FnConnector {
    fn host_info(&self, _: &str) -> Result<HostInfo, CoreError> {
        Ok(HostInfo {
            role: DeviceRole::ReadWrite,
            pref: RoutePref::Auto,
            hosted: false,
        })
    }
    fn connect(
        &self,
        _: &str,
        _: RoutePref,
        _: Option<&crabitty_device_agent::Route>,
        _: Instant,
    ) -> Result<Dialed, CoreError> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        Ok(Dialed {
            transport: (self.make)()?,
            route: None,
            kind: RouteKind::Hosted,
            notice: None,
        })
    }
    fn epoch(&self, _: &str, epoch: u32) {
        self.epochs.lock().unwrap().push(epoch);
    }
}

#[test]
fn a_reconnect_waits_while_there_is_no_network_and_gives_up_on_detach() {
    let c = Arc::new(FnConnector {
        connects: AtomicU32::new(0),
        epochs: Mutex::new(Vec::new()),
        make: Box::new(|| {
            Err(CoreError::Unreachable {
                detail: "nobody".into(),
            })
        }),
    });
    let state = Arc::new(DialState::default());
    let d = Arc::new(MobileDialer {
        host: "00".repeat(16),
        pref: RoutePref::Auto,
        connector: c.clone(),
        state: Arc::clone(&state),
    });
    state.set_paused(true);
    let d2 = Arc::clone(&d);
    let t = std::thread::spawn(move || d2.dial().err().map(|e| e.to_string()));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        c.connects.load(Ordering::SeqCst),
        0,
        "no dial without a network"
    );
    state.set_paused(false);
    let e = t.join().unwrap().unwrap();
    assert!(e.contains("nobody"), "{e}");
    assert_eq!(c.connects.load(Ordering::SeqCst), 1);
    assert!(matches!(
        state.take_error(),
        Some(CoreError::Unreachable { .. })
    ));

    state.set_paused(true);
    let d3 = Arc::clone(&d);
    let t = std::thread::spawn(move || d3.dial().is_err());
    std::thread::sleep(Duration::from_millis(50));
    state.set_cancelled(true);
    assert!(t.join().unwrap());
    assert_eq!(c.connects.load(Ordering::SeqCst), 1);
}

/// A transport that only records its shutdown.
struct NullTransport(Arc<AtomicU32>, crabitty_session_transport::PeerInfo);

impl std::io::Read for NullTransport {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
}
impl std::io::Write for NullTransport {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Transport for NullTransport {
    fn split_writer(&self) -> std::io::Result<Box<dyn std::io::Write + Send>> {
        Ok(Box::new(std::io::sink()))
    }
    fn shutdown(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn shutdown_handle(&self) -> ShutdownHandle {
        let n = Arc::clone(&self.0);
        ShutdownHandle::new(move || {
            n.fetch_add(1, Ordering::SeqCst);
        })
    }
    fn peer(&self) -> &crabitty_session_transport::PeerInfo {
        &self.1
    }
}

fn null_connector(shut: Arc<AtomicU32>) -> Arc<FnConnector> {
    Arc::new(FnConnector {
        connects: AtomicU32::new(0),
        epochs: Mutex::new(Vec::new()),
        make: Box::new(move || {
            Ok(Box::new(NullTransport(
                Arc::clone(&shut),
                crabitty_session_transport::PeerInfo {
                    kind: crabitty_session_transport::PeerKind::Local,
                    admin: true,
                    pid: None,
                    uid: None,
                    bridge_addr: None,
                    device: None,
                    role_ceiling: crabitty_session_proto::msg::Role::ReadWrite,
                    scope: crabitty_session_transport::Scope::All,
                    account: None,
                    account_id: None,
                    integrity: None,
                },
            )) as Box<dyn Transport>)
        }),
    })
}

#[test]
fn a_network_change_drops_the_current_transport() -> Result<(), TransportError> {
    let shut = Arc::new(AtomicU32::new(0));
    let c = null_connector(Arc::clone(&shut));
    let state = Arc::new(DialState::default());
    let d = MobileDialer {
        host: "00".repeat(16),
        pref: RoutePref::Auto,
        connector: c,
        state: Arc::clone(&state),
    };
    let _t = d.dial()?;
    assert_eq!(state.kind(), RouteKind::Hosted);
    assert_eq!(state.dials(), 1);
    state.kick();
    assert_eq!(shut.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn the_notice_sink_maps_the_device_agents_answers() {
    let shut = Arc::new(AtomicU32::new(0));
    let c = null_connector(shut);
    let state = Arc::new(DialState::default());
    let closed = Arc::new(Mutex::new(None));
    let sink = sink(
        "ab".repeat(16),
        Arc::clone(&state),
        c.clone(),
        Arc::clone(&closed),
    );
    // No connection yet: nothing to verify against, nothing recorded.
    assert_eq!(
        sink.notice(DaemonNotice::NotifyEpoch(3)),
        NoticeReply::Continue
    );
    assert!(c.epochs.lock().unwrap().is_empty());
    let answers = Arc::new(Mutex::new(vec![
        NoticeAction::Close { key_changed: true },
        NoticeAction::Ack {
            next_key_id: [7; 16],
        },
        NoticeAction::AckEpoch { epoch: 3 },
    ]));
    state.set_notice_for_tests(Arc::new(move |_| answers.lock().unwrap().pop().unwrap()));
    // An epoch the device agent stored: announced and acknowledged.
    assert_eq!(
        sink.notice(DaemonNotice::NotifyEpoch(3)),
        NoticeReply::AckEpoch { epoch: 3 }
    );
    assert_eq!(*c.epochs.lock().unwrap(), vec![3]);
    let rotation = || DaemonNotice::Rotation {
        next_public: [0; 65],
        sig_old: [0; 64],
        sig_next: [0; 64],
    };
    assert_eq!(
        sink.notice(rotation()),
        NoticeReply::Ack {
            next_key_id: [7; 16]
        }
    );
    assert_eq!(sink.notice(rotation()), NoticeReply::Close);
    assert!(
        closed
            .lock()
            .unwrap()
            .as_deref()
            .unwrap()
            .contains("key changed")
    );
}

#[cfg(target_os = "linux")]
mod daemon;
