//! GUI processes racing at start-up (spec 10.2, 21): several launches find
//! no instance at the same moment and all try to become it. Exactly one
//! binds; every other one hands its request to the winner, which starts
//! serving only after its "first frame", and exits 0.
//! (`crabitty_launch::bind_instance_at` is what the GTK host runs before
//! the toolkit starts.)

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::os::unix::fs::DirBuilderExt as _;
use std::process::ExitCode;
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::time::Duration;

use crabitty_core::LaunchOptions;
use crabitty_ipc::Response;
use crabitty_launch::ServerRole;

#[test]
fn racing_launches_end_with_one_server_and_the_rest_joined() {
    // Under /tmp itself: a socket address holds at most 107 bytes.
    let root = std::path::Path::new("/tmp").join(format!("launch-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let rt = root.as_os_str().to_owned();
    let endpoint = crabitty_ipc::endpoint_from(&move |k| match k {
        "XDG_RUNTIME_DIR" => Some(rt.clone()),
        "WAYLAND_DISPLAY" => Some("wayland-race".into()),
        _ => None,
    })
    .unwrap();

    const N: usize = 6;
    let barrier = Arc::new(Barrier::new(N));
    let (winner_tx, winner_rx) = mpsc::channel();
    let threads: Vec<_> = (0..N)
        .map(|i| {
            let (b, e, w) = (Arc::clone(&barrier), endpoint.clone(), winner_tx.clone());
            std::thread::spawn(move || {
                let options = LaunchOptions {
                    command: vec![format!("launch-{i}").into()],
                    working_directory: Some("/".into()),
                    ..LaunchOptions::default()
                };
                b.wait();
                match crabitty_launch::bind_instance_at(&e, &options) {
                    ServerRole::Listening(l) => {
                        w.send(l).unwrap();
                        None
                    }
                    ServerRole::Joined(code) => Some(code),
                    ServerRole::Standalone => Some(ExitCode::from(99)),
                }
            })
        })
        .collect();

    // The winner "starts its toolkit" for a while, then serves.
    let listener = winner_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("one launch bound the endpoint");
    std::thread::sleep(Duration::from_millis(150));
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let wake_tx = Mutex::new(wake_tx);
    let server = listener
        .serve(crabitty_launch::APP_VERSION, move || {
            let _ = wake_tx.lock().unwrap().send(());
        })
        .unwrap();
    let mut served = 0;
    while served < N - 1 {
        wake_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("requests from the other launches");
        while let Some(incoming) = server.try_next() {
            incoming.reply(Response::Done);
            served += 1;
        }
    }
    let codes: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(
        codes.iter().filter(|c| c.is_none()).count(),
        1,
        "one server"
    );
    assert!(
        codes.iter().flatten().all(|c| *c == ExitCode::SUCCESS),
        "{codes:?}"
    );
    assert!(winner_rx.try_recv().is_err(), "no second server");
    server.shutdown();
    assert!(!endpoint.exists());
    let _ = std::fs::remove_dir_all(&root);
}
