//! Exit test E1, `exit7_vpn_attach` (mobile spec 20.4): the real phone
//! core (`MobileCore` with the fake platform objects of `exit7_common`)
//! against the real daemon (`TestDaemon` with its device registry and its
//! TLS listener on loopback, real TLS 1.3 pinned to the daemon key, the
//! "VPN or LAN" path of 7.1):
//! - the pairing URI the daemon made goes through a QR code (`crabitty_qr::encode`,
//!   then its reader, `crabitty_qr::read::data`), is read offline as the
//!   confirmation sheet does (`parse_pair_input`: name, fingerprint,
//!   endpoint) and the phone pairs with it through the device agent;
//! - the phone lists the host's sessions, attaches to one through its
//!   own dialler, sees the history, types (committed text and an Enter
//!   key) and the bytes reach the program, sees the program's echo in the
//!   pane's text and in a frame the software renderer draws
//!   (`testing::draw_soft`);
//! - a network change (Wi-Fi to cellular) drops the transport; the link
//!   resumes and output written while it was down is on screen, nothing
//!   lost;
//! - it detaches and the daemon counts no client any more.
//!
//! Not covered here: the camera reading the QR code and a GPU-backed
//! surface (`RenderSurface` takes an Android window or a `CAMetalLayer`;
//! the owner's device checklist).

// `testing`: the fakes of 11.5 (`cargo test --all-features`, as `just test` runs).
#![cfg(all(target_os = "linux", feature = "testing"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod exit7_common;

use std::time::Duration;

use crabitty_mobile_core::testing::TerminalEvent;
use crabitty_mobile_core::{
    AttachTarget, ConnState, DeviceRole, KeyCode, KeyEvent, Modifiers, NetworkKind, PairInputKind,
    RouteKind, fingerprint_of, parse_pair_input,
};
use exit7_common::{Phone, T, invite, last_pane, session, tls_daemon, until, wait};

fn enter() -> KeyEvent {
    KeyEvent {
        code: KeyCode::Enter,
        modifiers: Modifiers::default(),
        repeat: false,
        release: false,
        hardware: false,
    }
}

#[test]
fn pairs_over_tls_lists_attaches_types_survives_roaming_and_detaches() {
    let td = tls_daemon(|_| {});
    let admin = td.connect();
    session(&admin, "work");
    let pane = last_pane(&td);
    td.scripts().output(pane, b"history before the phone\r\n");
    let daemon = td.tls_key().expect("the listener's key");
    let addr = td.tls_addr().expect("the listener");

    // The confirmation sheet, offline (5.3 item 1).
    let inv = invite(&admin, DeviceRole::ReadWrite, true, false, false);
    // The QR code the host shows, read back as the phone's scanner does.
    let qr = crabitty_qr::encode(inv.uri.as_bytes()).expect("the URI fits a QR code");
    let scanned = String::from_utf8(crabitty_qr::read::data(&qr).expect("decoded")).expect("text");
    assert_eq!(scanned, inv.uri);
    let preview = parse_pair_input(scanned.clone());
    assert_eq!(preview.kind, PairInputKind::Invitation);
    assert_eq!(
        preview.fingerprint,
        Some(fingerprint_of(daemon.key_id().hex()).unwrap())
    );
    assert_eq!(preview.role, Some(DeviceRole::ReadWrite));
    assert_eq!(preview.direct, vec![addr.to_string()]);
    assert!(!preview.hosted);

    // Pairing over TLS.
    let phone = Phone::new("e1 phone");
    let host = phone.pair(&scanned);
    assert_eq!(host.id, daemon.key_id().hex());
    assert_eq!(host.role, DeviceRole::ReadWrite);
    assert!(!host.hosted);
    assert_eq!(host.endpoints, vec![addr.to_string()]);
    let reg = td.device_service().expect("registry").registry();
    let me = phone.signer.device().key_id();
    assert_eq!(reg.lookup(&me).expect("registered").name, "e1 phone");
    assert_eq!(phone.core.hosts().len(), 1);

    // The session list (5.4).
    let list = wait(phone.core.sessions(host.id.clone())).expect("sessions");
    let work = list
        .iter()
        .find(|s| s.name == "work")
        .expect("the session is listed")
        .clone();
    assert_eq!(work.clients, 0);

    // Attach (5.5) over the direct route.
    phone.core.on_network_changed(NetworkKind::Wifi);
    let (t, ev) = phone
        .attach(
            &host.id,
            AttachTarget::Existing {
                id: work.id.clone(),
            },
            false,
        )
        .expect("attached");
    until("live over the direct route", T, || {
        t.state()
            == ConnState::Live {
                route: RouteKind::Direct,
            }
    });
    // The name comes with the first layout, which arrives after the link
    // is live.
    until("the session's layout", T, || {
        t.layout().session_name == "work"
    });
    assert_eq!(t.layout().role, DeviceRole::ReadWrite);
    until("the history on screen", T, || {
        t.visible_text().contains("history before the phone")
    });
    let before = crabitty_mobile_core::testing::draw_soft(&t).expect("a frame");

    // Typing reaches the program; its echo comes back.
    t.text("echo phone".into());
    assert!(t.key(enter()));
    until("the typed bytes at the program", T, || {
        let w = td.scripts().written(pane);
        let s = String::from_utf8_lossy(&w);
        s.contains("echo phone") && (s.ends_with('\r') || s.ends_with('\n'))
    });
    td.scripts().output(pane, b"echoed: phone\r\n");
    until("the echo on screen", T, || {
        t.visible_text().contains("echoed: phone")
    });
    // The echo in a captured frame (20.4): drawn, and other pixels than
    // before it.
    let after = crabitty_mobile_core::testing::draw_soft(&t).expect("a frame");
    let mut colours: Vec<&[u8]> = after.pixels.chunks(4).collect();
    colours.sort_unstable();
    colours.dedup();
    assert!(colours.len() > 1, "text was drawn");
    assert_ne!(before.pixels, after.pixels, "the echo changed the frame");

    // Roaming (7.5): the transport is dropped at once and the link
    // resumes; output written meanwhile is not lost.
    phone.core.on_network_changed(NetworkKind::Cellular);
    td.scripts().output(pane, b"written while roaming\r\n");
    until("back live after the network change", T, || {
        matches!(t.state(), ConnState::Live { .. })
    });
    until("the output written while roaming", T, || {
        t.visible_text().contains("written while roaming")
    });
    let text = t.visible_text();
    assert!(
        text.contains("history before the phone") && text.contains("echoed: phone"),
        "{text}"
    );
    assert!(
        ev.0.snapshot()
            .iter()
            .any(|e| matches!(e, TerminalEvent::State(ConnState::Reconnecting { .. }))),
        "the network change dropped the transport: {:?}",
        ev.0.snapshot()
    );
    assert!(
        !ev.0
            .snapshot()
            .iter()
            .any(|e| matches!(e, TerminalEvent::Ended(_))),
        "the session did not end"
    );
    // Typing after the resume still works.
    t.text("after".into());
    until("typing after the resume", T, || {
        String::from_utf8_lossy(&td.scripts().written(pane)).contains("after")
    });

    // Detach: the session lives on, the daemon counts no client.
    t.detach();
    assert_eq!(t.state(), ConnState::Detached);
    until("the daemon saw the detach", T, || {
        wait(phone.core.sessions(host.id.clone()))
            .is_ok_and(|l| l.iter().any(|s| s.id == work.id && s.clients == 0))
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(!td.scripts().terminated(pane), "the program still runs");
}
