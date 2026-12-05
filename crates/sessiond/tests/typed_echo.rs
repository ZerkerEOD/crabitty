//! A password typed ahead through a daemon pane. The terminal echoes keys
//! when they arrive, so a password typed before its prompt turns echo off
//! is echoed as plain text. With a plugin recording the pane and
//! capturing its command output, neither the recording nor the captured
//! output holds it; the pane's screen does. Linux and macOS (a Windows
//! console shows typed keys only inside a read that echoes them).

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::sync::{Arc, Mutex};

use crabitty_core::capture::{Budget, CaptureHub, CaptureOptions};
use crabitty_core::layout::PaneId as CorePaneId;
use crabitty_core::plugins::{CaptureEvent, CaptureSink, PaneAccess as _, RecordSink};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::ControlMsg;
use crabitty_sessiond::testing::{TestDaemon, TestOptions, attach_params, eventually};

const SECRET: &str = "Zq7mWx3kPv9Lt";

/// Waits (echo off) for the test's go-ahead, so the recording and the
/// capture are on before anything is printed; prints a prompt, a command
/// line and the start of its output; then, like a slow password prompt,
/// waits with echo still on before it turns echo off and reads.
const SCRIPT: &str = r#"stty -echo; IFS= read -r go; stty echo
printf '\033]133;A\007$ \033]133;B\007login\n\033]133;C\007'
printf 'READY\n'
sleep 2
stty -echo; IFS= read -r pw; stty echo
printf 'LEN=%s\n' "${#pw}"
printf '\033]133;D;0\007'
IFS= read -r done
"#;

/// The bytes a plugin's recording receives.
#[derive(Default)]
struct Recorded(Mutex<Vec<u8>>);

impl RecordSink for Recorded {
    fn bytes(&self, _: CorePaneId, _: u64, data: &[u8]) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(data);
    }
}

struct NoReady;
impl CaptureSink for NoReady {}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Whether any four bytes in a row of the secret are in `hay`.
fn holds_secret(hay: &[u8]) -> bool {
    SECRET.as_bytes().windows(4).any(|w| contains(hay, w))
}

fn screen(td: &TestDaemon, p: PaneId) -> String {
    let h = td.handle().panes().get(p).expect("the pane");
    let pane = h.pane();
    let t = pane.lock();
    let g = t.grid();
    let mut text = String::new();
    let mut r = 0;
    while let Some(row) = g.active_row(r) {
        text.push_str(&row.text());
        text.push('\n');
        r += 1;
    }
    text
}

/// Broken (the echo not left out before the taps, or left out of the
/// screen too), this shows the password in the recording or the stored
/// output, or missing from the screen. The checks that the recording and
/// the capture got the program's own output, and that the program read
/// the whole password, keep it from passing on taps that received
/// nothing.
#[test]
fn a_password_typed_ahead_stays_out_of_recordings_and_stored_output() {
    let td = TestDaemon::start_with(TestOptions {
        services: true,
        ..TestOptions::default()
    })
    .expect("test daemon");
    let c = td.connect();
    c.send(ControlMsg::NewSession {
        name: Some("typed-ahead".into()),
        launch: Launch {
            argv: Some(vec!["/bin/sh".into(), "-c".into(), SCRIPT.into()]),
            ..Launch::default()
        },
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    let ControlMsg::Attached { panes, .. } =
        c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    let p = panes[0].pane;
    let cp = CorePaneId(p.0);
    let view = td.ports().panes_view.clone().expect("the daemon's panes");
    let rec = Arc::new(Recorded::default());
    assert!(view.record_output(cp, Some(rec.clone() as Arc<dyn RecordSink>)));
    let hub = CaptureHub::new(
        CaptureOptions {
            head_bytes: 64 * 1024,
            tail_bytes: 4096,
            keep_fullscreen: false,
            unmarked: false,
        },
        Arc::new(NoReady),
    );
    let pc = view
        .capture_output(cp, Some(&hub))
        .expect("a daemon pane is captured");
    let h = td.handle().panes().get(p).expect("the pane");
    h.write(b"go\n".to_vec());
    eventually("the prompt that waits with echo on", || {
        screen(&td, p).contains("READY")
    });
    h.write(format!("{SECRET}\n").into_bytes());

    let data = std::cell::RefCell::new(Vec::new());
    let finished = std::cell::RefCell::new(Vec::new());
    eventually("the command's stored output", || {
        let mut budget = Budget {
            bytes: usize::MAX,
            events: 1000,
        };
        let t = pc.take(&mut budget, &|_| true, &mut || 1);
        for ev in t.events {
            if let CaptureEvent::Data { bytes, .. } = ev {
                data.borrow_mut().extend(bytes);
            }
        }
        finished.borrow_mut().extend(t.finished);
        !finished.borrow().is_empty()
    });
    eventually("the program's answer on screen", || {
        screen(&td, p).contains("LEN=13")
    });
    let data = data.into_inner();
    let recorded = rec
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let shown = screen(&td, p);

    // The terminal did echo it: the screen shows it.
    assert!(shown.contains(SECRET), "{shown}");
    // The taps got the program's own output.
    assert!(contains(&recorded, b"READY"), "{recorded:?}");
    assert!(contains(&recorded, b"LEN=13"), "{recorded:?}");
    assert!(contains(&data, b"LEN=13"), "{data:?}");
    // And not the echo.
    assert!(!holds_secret(&recorded), "{recorded:?}");
    assert!(!holds_secret(&data), "{data:?}");
}
