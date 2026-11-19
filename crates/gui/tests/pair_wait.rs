//! The invitation dialog's executor waits for the daemon's `device.paired`
//! (supporter-services 15) instead of polling the registry: a real
//! `TestDaemon`, no display (the requests the dialog sends, run on one
//! connection as the executor runs them).
#![cfg(target_os = "linux")]

use std::time::{Duration, Instant};

use crabitty_gui::manage::{Context, run};
use crabitty_gui::models::pairing_ui::{Answer, Request, RequestKind};
use crabitty_session_client::{Connection, HelloOptions};
use crabitty_session_proto::msg::{ClientKind, DeviceRole, Platform};
use crabitty_sessiond::testing::{TestDaemon, TestDevice, TestOptions};

fn connect(td: &TestDaemon) -> Connection {
    let t = crabitty_session_transport::connect_local(
        &td.endpoint(),
        crabitty_session_transport::Autostart::Never,
    )
    .expect("local socket");
    Connection::open(t, HelloOptions::new(ClientKind::Gui, "test")).expect("hello")
}

#[test]
fn the_executor_answers_device_paired_from_the_daemons_event() {
    let td = match TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        ..TestOptions::default()
    }) {
        Ok(td) => td,
        Err(e) => {
            crabitty_sessiond::testing::skip("pair wait", &format!("{e:?}"));
            return;
        }
    };
    let ctx = Context::this_device();
    let mut conn = connect(&td);
    assert_eq!(
        run(&mut conn, &ctx, Request::WatchPaired),
        Answer::Done(RequestKind::WatchPaired)
    );
    // Nothing yet: the wait ends with `Done`.
    assert_eq!(
        run(&mut conn, &ctx, Request::NextPaired { wait_ms: 200 }),
        Answer::Done(RequestKind::NextPaired)
    );
    // Another admin client registers a device (it raises `device.paired`).
    let dev = TestDevice::new(ClientKind::Gui).expect("device key");
    let mut admin = connect(&td);
    admin
        .device_add(
            &dev.key.public().sec1(),
            "phone",
            Platform::Android,
            DeviceRole::ReadWrite,
        )
        .expect("device add");
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match run(&mut conn, &ctx, Request::NextPaired { wait_ms: 1000 }) {
            Answer::DevicePaired { name } => {
                assert_eq!(name, "phone");
                break;
            }
            Answer::Done(RequestKind::NextPaired) if Instant::now() < end => {}
            a => panic!("{a:?}"),
        }
    }
    let _ = td.stop();
}
