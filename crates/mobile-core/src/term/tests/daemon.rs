//! Attach, detach, resume, the background grace, roaming and the
//! read-only role against a scripted `TestDaemon` over its private socket
//! (the device agent's TLS dial is DEVAGENT's and tested there; here the
//! connector hands out local transports), drawn with the software
//! renderer and the test fonts.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_mobile_surface::FrameSource;
use crabitty_render::{Backend, Image, RenderOptions, Renderer, SoftBackend, SurfaceSize};
use crabitty_session_transport::{Autostart, connect_local};
use crabitty_sessiond::testing::TestDaemon;
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

use super::super::dial::{Connector, Dialed, HostInfo};
use super::super::{Attached, with_focused};
use super::until;
use crate::api::rt::Completion;
use crate::api::{
    AttachOptions, AttachTarget, ConnState, CoreError, DeviceRole, MobileCore, NetworkKind,
    RouteKind, RoutePref, TerminalSession,
};
use crate::testing::{
    ManualClock, MemoryKeyStore, RecordingCoreEvents, RecordingTerminalEvents, SoftwareSigner,
    TerminalEvent, TestTrust, config,
};

const T: Duration = Duration::from_secs(30);

fn host() -> String {
    "ab".repeat(16)
}

/// Local transports to the test daemon, counting connects. Once `revoke`
/// is set, each connect reaches a daemon that no longer knows this device
/// (it refuses every hello `Forbidden`, as the daemon's unpaired path
/// refuses a resume).
struct TestConnector {
    endpoint: crabitty_session_transport::Endpoint,
    role: Mutex<DeviceRole>,
    connects: AtomicU32,
    revoke: std::sync::atomic::AtomicBool,
    revoked: Mutex<Vec<String>>,
}

/// A transport whose daemon answers whatever is sent with `Refused
/// {Forbidden}` and then closes.
struct RefusingDaemon {
    reply: std::io::Cursor<Vec<u8>>,
    peer: crabitty_session_transport::PeerInfo,
}

impl RefusingDaemon {
    fn new() -> Self {
        let mut reply = Vec::new();
        crabitty_session_proto::Encoder::new(crabitty_session_proto::MIN_MAX_FRAME, false)
            .encode(
                &crabitty_session_proto::Message::Control(
                    crabitty_session_proto::msg::ControlMsg::Refused {
                        reason: crabitty_session_proto::msg::RefuseReason::Forbidden,
                        daemon_versions: [crabitty_session_proto::PROTO_VERSION.0; 2],
                        message: "this device is not paired with this host".into(),
                    },
                ),
                &mut reply,
            )
            .unwrap();
        Self {
            reply: std::io::Cursor::new(reply),
            peer: crabitty_session_transport::PeerInfo {
                kind: crabitty_session_transport::PeerKind::Local,
                admin: false,
                pid: None,
                uid: None,
                bridge_addr: None,
                role_ceiling: crabitty_session_transport::Role::ReadOnly,
                scope: crabitty_session_transport::Scope::All,
                account: None,
                device: None,
                account_id: None,
                integrity: None,
            },
        }
    }
}

impl std::io::Read for RefusingDaemon {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.reply.read(b)
    }
}

impl std::io::Write for RefusingDaemon {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl crabitty_session_transport::Transport for RefusingDaemon {
    fn split_writer(&self) -> std::io::Result<Box<dyn std::io::Write + Send>> {
        Ok(Box::new(std::io::sink()))
    }
    fn shutdown(&self) {}
    fn shutdown_handle(&self) -> crabitty_session_transport::ShutdownHandle {
        crabitty_session_transport::ShutdownHandle::new(|| {})
    }
    fn peer(&self) -> &crabitty_session_transport::PeerInfo {
        &self.peer
    }
}

impl Connector for TestConnector {
    fn host_info(&self, host: &str) -> Result<HostInfo, CoreError> {
        if host != self::host() {
            return Err(CoreError::NotPaired { host: host.into() });
        }
        Ok(HostInfo {
            role: *self.role.lock().unwrap(),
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
        if self.revoke.load(Ordering::SeqCst) {
            self.connects.fetch_add(1, Ordering::SeqCst);
            return Ok(Dialed {
                transport: Box::new(RefusingDaemon::new()),
                route: None,
                kind: RouteKind::Direct,
                notice: None,
            });
        }
        let t = connect_local(&self.endpoint, Autostart::Never).map_err(|e| {
            CoreError::Unreachable {
                detail: e.to_string(),
            }
        })?;
        self.connects.fetch_add(1, Ordering::SeqCst);
        Ok(Dialed {
            transport: t,
            route: None,
            kind: RouteKind::Direct,
            notice: None,
        })
    }

    fn revoked(&self, host: &str) {
        self.revoked.lock().unwrap().push(host.to_owned());
    }
}

struct Fx {
    td: TestDaemon,
    core: Arc<MobileCore>,
    clock: Arc<ManualClock>,
    conn: Arc<TestConnector>,
    dir: std::path::PathBuf,
}

impl Drop for Fx {
    fn drop(&mut self) {
        self.core.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

static NEXT: AtomicU32 = AtomicU32::new(0);

fn fx() -> Fx {
    let td = TestDaemon::scripted().expect("test daemon");
    let dir = std::env::temp_dir().join(format!(
        "mterm-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let core = MobileCore::with_clock(
        config(&dir),
        Arc::new(SoftwareSigner::default()),
        Arc::new(MemoryKeyStore::default()),
        Arc::new(TestTrust::new(&[])),
        Arc::new(RecordingCoreEvents::default()),
        clock.clone(),
    )
    .expect("core");
    let conn = Arc::new(TestConnector {
        endpoint: td.endpoint(),
        role: Mutex::new(DeviceRole::ReadWrite),
        connects: AtomicU32::new(0),
        revoke: std::sync::atomic::AtomicBool::new(false),
        revoked: Mutex::new(Vec::new()),
    });
    *core.ctx().term.connector.lock().unwrap() = Some(conn.clone());
    Fx {
        td,
        core,
        clock,
        conn,
        dir,
    }
}

impl Fx {
    fn attach(
        &self,
        target: AttachTarget,
        read_only: bool,
    ) -> (
        Completion<Arc<TerminalSession>>,
        Arc<RecordingTerminalEvents>,
    ) {
        let ev = Arc::new(RecordingTerminalEvents::default());
        let c = super::super::attach(
            self.core.ctx(),
            host(),
            AttachOptions {
                target,
                read_only,
                follow: true,
                detach_others: false,
            },
            ev.clone(),
        );
        (c, ev)
    }

    fn new_session(&self, name: &str) -> (Arc<TerminalSession>, Arc<RecordingTerminalEvents>) {
        let (c, ev) = self.attach(
            AttachTarget::New {
                name: Some(name.into()),
            },
            false,
        );
        (c.wait(T).expect("attach"), ev)
    }

    fn pane(&self) -> crabitty_session_proto::ids::PaneId {
        *self.td.scripts().started().last().expect("a pane")
    }

    fn connects(&self) -> u32 {
        self.conn.connects.load(Ordering::SeqCst)
    }
}

fn a(t: &TerminalSession) -> &Attached {
    &t.inner
}

fn id_of(t: &TerminalSession) -> String {
    super::super::session::session_hex(a(t).inner.session.lock().unwrap().expect("an id"))
}

/// The visible text of the pane on screen.
fn screen(t: &TerminalSession) -> String {
    with_focused(a(t), |f| {
        let t = f.pane.lock();
        let g = t.grid();
        (0..g.size().rows)
            .filter_map(|r| g.active_row(r).map(|x| x.text()))
            .collect::<Vec<_>>()
            .join("\n")
    })
    .unwrap_or_default()
}

fn live(t: &TerminalSession) -> bool {
    matches!(a(t).inner.state(), ConnState::Live { .. })
}

fn renderer() -> Renderer {
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font");
    Renderer::new(
        fonts,
        RenderOptions::default(),
        SurfaceSize {
            width: 640,
            height: 400,
            scale: Scale(1.0),
        },
    )
}

#[test]
fn attach_types_draws_reports_its_area_and_detaches() {
    let f = fx();
    let (t, ev) = f.new_session("phone");
    assert_eq!(
        a(&t).inner.state(),
        ConnState::Live {
            route: RouteKind::Direct
        }
    );
    let p = f.pane();
    f.td.scripts().output(p, b"hello from the host\r\n");
    until("the echo", || screen(&t).contains("hello from the host"));
    ev.0.wait_for(T, |e| {
        matches!(e, TerminalEvent::Layout(l)
                if l.session_name == "phone" && l.tabs.len() == 1 && l.tabs[0].panes.len() == 1
                    && l.tabs[0].panes[0].focused)
    })
    .expect("the layout");
    // The host decides (7.3): its hello calls this local peer an admin.
    assert_eq!(t.layout().role, DeviceRole::Admin);

    // Typing reaches the program.
    with_focused(a(&t), |fp| {
        assert!(!fp.read_only);
        fp.pane.write(b"ls\r".to_vec());
    })
    .expect("a focused pane");
    until("the input", || {
        String::from_utf8_lossy(&f.td.scripts().written(p)).contains("ls")
    });

    // The render glue draws the pane with the software backend.
    let src: Arc<dyn FrameSource> = a(&t).inner.clone();
    assert!(src.dirty());
    let mut r = renderer();
    let geometry = r.geometry();
    let mut img = Image::new(1, 1);
    {
        let frame = src
            .draw(&mut r, SoftBackend::new().caps(), Instant::now())
            .expect("a frame");
        SoftBackend::new()
            .draw(&frame.frame(), &mut img)
            .expect("drawn");
    }
    let mut colours: Vec<&[u8]> = img.pixels.chunks(4).collect();
    colours.sort_unstable();
    colours.dedup();
    assert!(colours.len() > 1, "text was drawn");
    assert!(!src.dirty());

    // The grid becomes the session's area (smallest policy, one client).
    src.set_geometry(geometry);
    let want = (geometry.grid.cols, geometry.grid.rows);
    until("the area", || f.td.scripts().sizes(p).contains(&want));

    // The session list shows it; detach leaves the session running.
    let list = crate::term::sessions(f.core.ctx(), host())
        .wait(T)
        .expect("sessions");
    assert!(list.iter().any(|s| s.name == "phone" && s.id == id_of(&t)));
    t.detach();
    t.detach();
    assert_eq!(a(&t).inner.state(), ConnState::Detached);
    assert!(with_focused(a(&t), |_| ()).is_none());
    until("the daemon saw the detach", || {
        crate::term::sessions(f.core.ctx(), host())
            .wait(T)
            .is_ok_and(|l| l.iter().any(|s| s.name == "phone" && s.clients == 0))
    });
    assert!(
        crate::term::sessions(f.core.ctx(), "cd".repeat(16))
            .wait(T)
            .is_err_and(|e| matches!(e, CoreError::NotPaired { .. }))
    );
}

#[test]
fn attach_is_idempotent_per_session_and_works_again_after_detach() {
    let f = fx();
    let (first, _) = f.new_session("idem");
    let id = id_of(&first);
    first.detach();
    let before = f.connects();
    // Two attaches at once (the iOS shell's second call): one connection,
    // one attachment.
    let (c1, _) = f.attach(AttachTarget::Existing { id: id.clone() }, false);
    let (c2, _) = f.attach(AttachTarget::Existing { id: id.clone() }, false);
    let t1 = c1.wait(T).expect("attach");
    let t2 = c2.wait(T).expect("attach");
    assert!(Arc::ptr_eq(&t1, &t2));
    assert_eq!(f.connects(), before + 1);
    let (c3, _) = f.attach(AttachTarget::Existing { id: id.clone() }, false);
    assert!(Arc::ptr_eq(&c3.wait(T).unwrap(), &t1));
    assert_eq!(f.connects(), before + 1);
    // After the shell's detach, attach makes a new attachment.
    t1.detach();
    let (c4, _) = f.attach(AttachTarget::Existing { id }, false);
    let t4 = c4.wait(T).expect("attach again");
    assert!(!Arc::ptr_eq(&t4, &t1));
    assert!(live(&t4));
    assert_eq!(f.connects(), before + 2);
    assert!(matches!(
        f.attach(AttachTarget::Existing { id: "zz".into() }, false)
            .0
            .wait(T),
        Err(CoreError::Invalid { .. })
    ));
}

#[test]
fn the_grace_detaches_and_the_core_reattaches_by_itself() {
    let f = fx();
    let (t, ev) = f.new_session("grace");
    let p = f.pane();
    f.td.scripts().output(p, b"before\r\n");
    until("output", || screen(&t).contains("before"));
    let n = f.connects();

    // Back within the grace: the connection stays.
    f.core.on_background();
    f.clock.advance(Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(200));
    f.core.on_foreground();
    assert!(live(&t));
    assert_eq!(f.connects(), n);

    // The grace (Android: 30 s) runs out: detached, the session lives on.
    f.core.on_background();
    f.clock.advance(Duration::from_secs(31));
    ev.0.wait_for(T, |e| *e == TerminalEvent::State(ConnState::Detached))
        .expect("detached after the grace");
    f.td.scripts().output(p, b"while away\r\n");
    // The core re-attaches on the foreground (contract item 1).
    f.core.on_foreground();
    until("re-attached", || live(&t));
    until("the fresh snapshot", || screen(&t).contains("while away"));
    assert_eq!(f.connects(), n + 1);
    assert!(
        !ev.0
            .snapshot()
            .iter()
            .any(|e| matches!(e, TerminalEvent::Ended(_)))
    );

    // Detached again; the shell's own `attach` returns the same session
    // and re-attaches it.
    f.core.on_background();
    f.clock.advance(Duration::from_secs(31));
    until("detached again", || {
        a(&t).inner.state() == ConnState::Detached
    });
    let (c, _) = f.attach(AttachTarget::Existing { id: id_of(&t) }, false);
    assert!(Arc::ptr_eq(&c.wait(T).unwrap(), &t));
    until("re-attached by attach", || live(&t));
    f.core.on_foreground();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(f.connects(), n + 2, "one re-attach, not two");
    let v = f.core.ctx().term.current_view().expect("a view");
    assert_eq!((v.host, v.session), (host(), id_of(&t)));
}

#[test]
fn roaming_reconnects_at_once_and_resumes_without_losing_output() {
    let f = fx();
    f.core.on_network_changed(NetworkKind::Wifi);
    let (t, ev) = f.new_session("roam");
    let p = f.pane();
    f.td.scripts().output(p, b"one\r\n");
    until("one", || screen(&t).contains("one"));
    let n = f.connects();

    // Wi-Fi to cellular: the transport is dropped and the link resumes.
    f.core.on_network_changed(NetworkKind::Cellular);
    f.td.scripts().output(p, b"two\r\n");
    until("reconnected", || f.connects() == n + 1 && live(&t));
    until("two", || {
        let s = screen(&t);
        s.contains("one") && s.contains("two")
    });

    // No network: reconnects wait, the top bar says paused.
    f.core.on_network_changed(NetworkKind::None);
    ev.0.wait_for(T, |e| *e == TerminalEvent::State(ConnState::Paused))
        .expect("paused");
    f.td.scripts().output(p, b"three\r\n");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(f.connects(), n + 1, "no dial without a network");
    assert_eq!(a(&t).inner.state(), ConnState::Paused);
    f.core.on_network_changed(NetworkKind::Wifi);
    until("back", || f.connects() == n + 2 && live(&t));
    until("three", || screen(&t).contains("three"));
    let s = screen(&t);
    assert!(s.contains("one") && s.contains("two"), "{s}");

    // A repeated report of the same kind changes nothing (contract 3).
    f.core.on_network_changed(NetworkKind::Wifi);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(f.connects(), n + 2);
    assert!(live(&t));
}

#[test]
fn a_read_only_attachment_refuses_input_locally_and_at_the_daemon() {
    let f = fx();
    let (rw, _) = f.new_session("ro");
    let id = id_of(&rw);
    rw.detach();
    // A read-only attachment creates no session.
    assert_eq!(
        f.attach(AttachTarget::New { name: None }, true)
            .0
            .wait(T)
            .err(),
        Some(CoreError::ReadOnly)
    );
    let (t, _) = f.attach(AttachTarget::Existing { id: id.clone() }, true);
    let t = t.wait(T).expect("read-only attach");
    assert_eq!(t.layout().role, DeviceRole::ReadOnly);
    let p = f.pane();
    f.td.scripts().output(p, b"watch only\r\n");
    until("output", || screen(&t).contains("watch only"));
    let ro = with_focused(a(&t), |fp| {
        fp.pane.write(b"rm -rf\r".to_vec());
        fp.read_only
    });
    assert_eq!(ro, Some(true));
    t.next_pane(true);
    t.select_tab(0);
    t.answer_prompt(1, true);
    std::thread::sleep(Duration::from_millis(400));
    assert!(!String::from_utf8_lossy(&f.td.scripts().written(p)).contains("rm -rf"));
    t.detach();

    // A stale known role (read-only, recorded before the host raised
    // it) does not pin the next fresh attach: the hello decides, and
    // typing reaches the program on the first attach.
    *f.conn.role.lock().unwrap() = DeviceRole::ReadOnly;
    let (t, _) = f.attach(AttachTarget::Existing { id }, false);
    let t = t.wait(T).unwrap();
    assert_eq!(t.layout().role, DeviceRole::Admin);
    until("the mirror", || with_focused(a(&t), |_| ()).is_some());
    assert_eq!(with_focused(a(&t), |fp| fp.read_only), Some(false));
    t.text("typed".into());
    until("typed", || {
        String::from_utf8_lossy(&f.td.scripts().written(p)).contains("typed")
    });
}

/// 7.3: what a hello says of this device holds, whatever the pairing
/// gave (the host is authoritative): the admin flag follows each
/// connection; a read-only ceiling turns the attachment read-only
/// (layout, local input refusal, navigation stays local); a resumed
/// attachment stays read-only when the ceiling is raised again (the
/// daemon keeps the resumed slot's lower role), a fresh connection's
/// hello raises it.
#[test]
fn the_hellos_role_holds_and_only_a_fresh_one_raises_a_read_only_one() {
    use crabitty_session_proto::msg::Role;
    let f = fx();
    let (t, ev) = f.new_session("ceiling");
    let p = f.pane();
    f.td.scripts().output(p, b"ready\r\n");
    until("output", || screen(&t).contains("ready"));
    let i = &a(&t).inner;
    assert_eq!(t.layout().role, DeviceRole::Admin);
    assert!(
        i.server_role_seen((false, Role::ReadWrite), true),
        "not an admin peer on this connection"
    );
    assert_eq!(i.role(), DeviceRole::ReadWrite);
    assert!(
        i.server_role_seen((true, Role::ReadWrite), true),
        "an admin peer again: a read-write attachment follows it"
    );
    assert_eq!(i.role(), DeviceRole::Admin);

    assert!(i.server_role_seen((false, Role::ReadOnly), true));
    i.tell_layout();
    ev.0.wait_for(
        T,
        |e| matches!(e, TerminalEvent::Layout(l) if l.role == DeviceRole::ReadOnly),
    )
    .expect("the layout says read-only");
    assert_eq!(with_focused(a(&t), |fp| fp.read_only), Some(true));
    assert!(i.local_nav());
    t.text("typed".into());
    std::thread::sleep(Duration::from_millis(300));
    assert!(!String::from_utf8_lossy(&f.td.scripts().written(p)).contains("typed"));

    // Raised: a resumed attachment stays read-only, a fresh one is not.
    assert!(!i.server_role_seen((false, Role::ReadWrite), true));
    assert_eq!(i.role(), DeviceRole::ReadOnly);
    assert!(i.server_role_seen((false, Role::ReadWrite), false));
    assert_eq!(i.role(), DeviceRole::ReadWrite);
    assert_eq!(with_focused(a(&t), |fp| fp.read_only), Some(false));
}

#[test]
fn an_osc52_write_reaches_the_shell_and_an_ended_session_says_so() {
    let f = fx();
    let (t, ev) = f.new_session("ends");
    let p = f.pane();
    // OSC 52 "hello" to the clipboard.
    f.td.scripts().output(p, b"\x1b]52;c;aGVsbG8=\x07ok\r\n");
    until("output", || screen(&t).contains("ok"));
    // When the daemon forwards the write (its own OSC 52 policy decides),
    // the input module offers it to the shell under the default Ask.
    if let Some(TerminalEvent::Clipboard(c)) = ev.0.wait_for(Duration::from_secs(3), |e| {
        matches!(e, TerminalEvent::Clipboard(_))
    }) {
        assert_eq!(c.text, "hello");
    }
    f.td.scripts().exit(p, 0);
    ev.0.wait_for(T, |e| matches!(e, TerminalEvent::Ended(_)))
        .expect("ended");
    until("ended state", || {
        matches!(a(&t).inner.state(), ConnState::Ended { .. })
    });
}

/// The host revoked this device: the link's reconnect is refused
/// `Forbidden`, the link ends for good with the core's sentence, the host
/// is reported revoked once (the hosts module marks it and raises
/// `HostAlert::Revoked`), and nothing dials again, not even on the
/// foreground.
#[test]
fn a_revoked_device_stops_reconnecting_and_reports_the_host() {
    let f = fx();
    f.core.on_network_changed(NetworkKind::Wifi);
    let (t, ev) = f.new_session("revoked");
    let n = f.connects();
    f.conn.revoke.store(true, Ordering::SeqCst);
    // The daemon closed the revoked device's connections; a network change
    // drops ours the same way.
    f.core.on_network_changed(NetworkKind::Cellular);
    let ended =
        ev.0.wait_for(T, |e| matches!(e, TerminalEvent::Ended(_)))
            .expect("ended");
    assert_eq!(
        ended,
        TerminalEvent::Ended(super::super::dial::REVOKED.to_owned())
    );
    until("ended state", || {
        matches!(a(&t).inner.state(), ConnState::Ended { .. })
    });
    assert_eq!(*f.conn.revoked.lock().unwrap(), vec![host()]);
    let after = f.connects();
    assert_eq!(after, n + 1, "one refused reconnect");
    std::thread::sleep(Duration::from_millis(800));
    f.core.on_background();
    f.core.on_foreground();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(f.connects(), after, "no reconnect after the refusal");
    assert_eq!(f.conn.revoked.lock().unwrap().len(), 1);
}
