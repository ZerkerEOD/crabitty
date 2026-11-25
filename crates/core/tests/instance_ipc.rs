//! Single-instance requests end to end on Linux (`docs/specs/daily-driver.md`
//! sections 10 and 21): a real `crabitty_ipc::Listener` bound in a private
//! runtime directory, served on its accept thread, drained on the "UI
//! thread" of this test, and handed to `Instance::open_request`; the
//! requests come from a second process (this test binary re-run in a client
//! role, connecting with `crabitty_ipc::connect_at` as the launcher does).
//! Cases: a tab in the most recent window, a new-window request, an unknown
//! profile (`Failed`), and hostile working directories (refused by the ipc
//! crate before the UI thread, and again by `open_request`).

#![cfg(target_os = "linux")]

mod support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::instance::{Instance, OpenOutcome};
use crabitty_ipc::{InstanceRequest, Listener, OpenRequest, OsBytes, Request, Response};
use support::{Harness, TestWaker, record_spawns};

const ROLE: &str = "CORE_IPC_TEST_ROLE";
const ENDPOINT: &str = "CORE_IPC_TEST_ENDPOINT";
const PROFILE: &str = "CORE_IPC_TEST_PROFILE";
const TAB: &str = "CORE_IPC_TEST_TAB";
const CWD: &str = "CORE_IPC_TEST_CWD";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The client process's body (not a test of its own).
#[test]
fn ipc_client_process() {
    if std::env::var_os(ROLE).is_none() {
        return;
    }
    let endpoint = PathBuf::from(std::env::var_os(ENDPOINT).unwrap());
    let request = Request::Open(OpenRequest {
        command: vec![
            OsBytes::from_os_str("echo".as_ref()),
            OsBytes::from_os_str("a b; rm -rf ~".as_ref()),
        ],
        working_directory: std::env::var_os(CWD).map(|c| OsBytes::from_os_str(&c)),
        profile: std::env::var(PROFILE).ok(),
        as_tab: std::env::var(TAB).ok().map(|t| t == "1"),
        activation_token: Some("tok".into()),
    });
    match crabitty_ipc::connect_at(&endpoint, &request, VERSION) {
        Ok(Response::Done) => println!("ROLE:done"),
        Ok(Response::Failed(m)) => println!("ROLE:failed:{m}"),
        Ok(other) => println!("ROLE:error:{other:?}"),
        Err(e) => println!("ROLE:error:{e}"),
    }
}

/// Runs a client process with `vars` and returns its `ROLE:` line.
fn client(endpoint: &Path, vars: &[(&str, &OsString)]) -> std::process::Child {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args([
        "--exact",
        "ipc_client_process",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(ROLE, "client")
    .env(ENDPOINT, endpoint)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    for (k, v) in vars {
        c.env(k, v);
    }
    c.spawn().unwrap()
}

fn role_line(child: std::process::Child) -> String {
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.lines()
        .find_map(|l| l.find("ROLE:").map(|at| l[at + 5..].to_owned()))
        .unwrap_or_else(|| panic!("no ROLE line: {text}"))
}

#[test]
fn open_requests_from_a_second_process() {
    use std::os::unix::fs::DirBuilderExt as _;
    // Under /tmp itself: a socket address holds at most 107 bytes.
    let root = Path::new("/tmp").join(format!("core-ipc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(root.join("run"))
        .unwrap();
    let run = root.join("run").into_os_string();
    let endpoint = crabitty_ipc::endpoint_from(&move |k| match k {
        "XDG_RUNTIME_DIR" => Some(run.clone()),
        "WAYLAND_DISPLAY" => Some("core-ipc-test".into()),
        _ => None,
    })
    .unwrap();

    // The serving process: one window attached to an instance.
    let mut config = support::config();
    config.profile.insert(
        "work".into(),
        crabitty_config::model::Profile {
            title: Some("Work".into()),
            ..Default::default()
        },
    );
    let mut h = Harness::with_config(40, 10, config.clone());
    let mut instance = Instance::new();
    let wid = instance.attach(&mut h.window);
    let spawned = record_spawns(&mut h.window, h.waker.clone());
    let ui = Arc::new(TestWaker::default());
    let wake = ui.clone();
    let server = Listener::bind_at(&endpoint)
        .expect("bind in the private runtime directory")
        .serve(VERSION, move || {
            use crabitty_core::Waker as _;
            wake.wake()
        })
        .expect("serve");

    // Serves until the client process exits; returns what the UI thread
    // decided for each request it saw.
    let serve = |child: std::process::Child,
                 h: &mut Harness,
                 instance: &mut Instance|
     -> (String, Vec<Result<OpenOutcome, String>>) {
        let mut seen = ui.count();
        let mut outcomes = Vec::new();
        let end = Instant::now() + Duration::from_secs(10);
        let mut child = Some(child);
        while Instant::now() < end {
            seen = ui.wait_past(seen, Duration::from_millis(20));
            while let Some(incoming) = server.try_next() {
                let InstanceRequest::Open(open) = &incoming.request else {
                    panic!("{:?}", incoming.request);
                };
                let mut windows = [&mut h.window];
                let r = instance.open_request(&mut h.host, &mut windows, open, &config);
                incoming.reply(match &r {
                    Ok(_) => Response::Done,
                    Err(m) => Response::Failed(m.clone()),
                });
                outcomes.push(r);
            }
            if let Some(c) = child.as_mut()
                && c.try_wait().unwrap().is_some()
            {
                return (role_line(child.take().unwrap()), outcomes);
            }
        }
        panic!("the client did not finish");
    };

    let dir = root.join("work dir");
    std::fs::create_dir_all(&dir).unwrap();
    let os = |s: &str| OsString::from(s);
    let dir_os = dir.clone().into_os_string();

    // 1. --tab --profile work: a tab in the most recent window.
    let tabs_before = h.window.tabs().len();
    let c = client(
        &endpoint,
        &[(PROFILE, &os("work")), (TAB, &os("1")), (CWD, &dir_os)],
    );
    let (line, out) = serve(c, &mut h, &mut instance);
    assert_eq!(line, "done");
    assert_eq!(out.len(), 1);
    match &out[0] {
        Ok(OpenOutcome::Tab { window, .. }) => assert_eq!(*window, wid),
        other => panic!("{other:?}"),
    }
    assert_eq!(h.window.tabs().len(), tabs_before + 1);
    let req = spawned.lock().unwrap().last().unwrap().request.clone();
    assert_eq!(req.profile.as_deref(), Some("work"));
    assert_eq!(req.working_directory.as_deref(), Some(dir.as_path()));
    assert_eq!(req.command, [os("echo"), os("a b; rm -rf ~")], "argv kept");

    // 2. No --tab, instance.open = "window": a request for a new window.
    let c = client(&endpoint, &[(CWD, &dir_os)]);
    let (line, out) = serve(c, &mut h, &mut instance);
    assert_eq!(line, "done");
    match &out[0] {
        Ok(OpenOutcome::NewWindow(w)) => {
            assert!(!w.as_tab);
            assert_eq!(w.profile, None);
            assert_eq!(w.working_directory.as_deref(), Some(dir.as_path()));
            assert_eq!(w.activation_token.as_deref(), Some("tok"));
            let launch = w.launch_options();
            assert_eq!(launch.command, w.command);
            assert_eq!(launch.working_directory, w.working_directory);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(h.window.tabs().len(), tabs_before + 1, "no tab");

    // 3. An unknown profile: Failed with a message, nothing opened.
    let c = client(&endpoint, &[(PROFILE, &os("nope")), (TAB, &os("1"))]);
    let (line, out) = serve(c, &mut h, &mut instance);
    assert_eq!(line, "failed:no profile named \"nope\"");
    assert!(out[0].is_err());
    assert_eq!(h.window.tabs().len(), tabs_before + 1);

    // 4. Hostile working directories never reach the UI thread.
    for bad in ["relative/dir", "/nonexistent/dir", "/etc/passwd"] {
        let c = client(&endpoint, &[(CWD, &os(bad)), (TAB, &os("1"))]);
        let (line, out) = serve(c, &mut h, &mut instance);
        assert!(line.starts_with("failed:"), "{bad}: {line}");
        assert!(out.is_empty(), "{bad}: refused before the UI thread");
    }
    assert_eq!(h.window.tabs().len(), tabs_before + 1);

    // ... and open_request checks again on its own.
    for bad in [
        PathBuf::from("relative"),
        PathBuf::from("/nonexistent"),
        PathBuf::from("/tmp/\u{1b}[2J"),
    ] {
        let open = crabitty_ipc::OpenWindow {
            working_directory: Some(bad.clone()),
            as_tab: Some(true),
            ..Default::default()
        };
        let mut windows = [&mut h.window];
        assert!(
            instance
                .open_request(&mut h.host, &mut windows, &open, &config)
                .is_err(),
            "{bad:?}"
        );
    }

    // `instance.open = "tab"` makes a request without --tab a tab.
    let mut tab_config = config.clone();
    tab_config.instance.open = crabitty_config::model::InstanceOpen::Tab;
    let open = crabitty_ipc::OpenWindow::default();
    let mut windows = [&mut h.window];
    let r = instance
        .open_request(&mut h.host, &mut windows, &open, &tab_config)
        .unwrap();
    assert!(matches!(r, OpenOutcome::Tab { .. }), "{r:?}");
    // Without a window, a tab request becomes a window request.
    let mut none: [&mut crabitty_core::TerminalWindow; 0] = [];
    let r = instance
        .open_request(&mut h.host, &mut none, &open, &tab_config)
        .unwrap();
    assert!(matches!(r, OpenOutcome::NewWindow(_)), "{r:?}");

    server.shutdown();
    h.window.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn note_focus_picks_the_window_for_tabs() {
    let mut a = Harness::new(20, 5);
    let mut b = Harness::new(20, 5);
    let mut instance = Instance::new();
    let ia = instance.attach(&mut a.window);
    let ib = instance.attach(&mut b.window);
    let _sa = record_spawns(&mut a.window, a.waker.clone());
    let _sb = record_spawns(&mut b.window, b.waker.clone());
    assert_eq!(instance.most_recent(), Some(ib));
    instance.note_focus(ia);
    assert_eq!(instance.most_recent(), Some(ia));
    let open = crabitty_ipc::OpenWindow {
        as_tab: Some(true),
        ..Default::default()
    };
    let config = support::config();
    let mut windows = [&mut a.window, &mut b.window];
    let r = instance
        .open_request(&mut a.host, &mut windows, &open, &config)
        .unwrap();
    assert!(matches!(r, OpenOutcome::Tab { window, .. } if window == ia));
    assert_eq!(a.window.tabs().len(), 2);
    assert_eq!(b.window.tabs().len(), 1);
}

/// `Instance::check_open` decides without opening or spawning anything:
/// an unknown profile and unusable directories fail with the message for
/// `Response::Failed`; a tab goes to the most recently focused window,
/// and without a window a tab request becomes a window request.
#[test]
fn check_open_validates_and_targets_without_spawning() {
    use crabitty_core::instance::{OpenTarget, WindowRequest};
    let mut config = support::config();
    config.profile.insert(
        "work".into(),
        crabitty_config::model::Profile {
            title: Some("Work".into()),
            ..Default::default()
        },
    );
    let mut a = Harness::with_config(20, 5, config.clone());
    let mut b = Harness::with_config(20, 5, config.clone());
    let mut instance = Instance::new();

    // No window yet: a tab request becomes a window request.
    let tab = crabitty_ipc::OpenWindow {
        as_tab: Some(true),
        profile: Some("work".into()),
        activation_token: Some("tok".into()),
        ..Default::default()
    };
    match instance.check_open(&tab, &config).unwrap() {
        OpenTarget::NewWindow(w) => {
            assert!(!w.as_tab);
            assert_eq!(w.profile.as_deref(), Some("work"));
            assert_eq!(w.activation_token.as_deref(), Some("tok"));
        }
        other => panic!("{other:?}"),
    }

    let ia = instance.attach(&mut a.window);
    let ib = instance.attach(&mut b.window);
    let sa = record_spawns(&mut a.window, a.waker.clone());
    let sb = record_spawns(&mut b.window, b.waker.clone());

    // A tab: the most recent window (the last attached, then the focused).
    assert_eq!(
        instance.check_open(&tab, &config).unwrap(),
        OpenTarget::Tab(
            ib,
            WindowRequest {
                profile: Some("work".into()),
                as_tab: true,
                activation_token: Some("tok".into()),
                ..Default::default()
            }
        )
    );
    instance.note_focus(ia);
    assert!(matches!(
        instance.check_open(&tab, &config).unwrap(),
        OpenTarget::Tab(w, _) if w == ia
    ));

    // `as_tab: None` follows `instance.open`.
    let plain = crabitty_ipc::OpenWindow::default();
    assert!(matches!(
        instance.check_open(&plain, &config).unwrap(),
        OpenTarget::NewWindow(_)
    ));
    let mut tab_config = config.clone();
    tab_config.instance.open = crabitty_config::model::InstanceOpen::Tab;
    assert!(matches!(
        instance.check_open(&plain, &tab_config).unwrap(),
        OpenTarget::Tab(w, _) if w == ia
    ));

    // An unknown profile (control characters left out of the message) and
    // unusable directories.
    let unknown = crabitty_ipc::OpenWindow {
        profile: Some("nope\u{1b}[2J".into()),
        ..Default::default()
    };
    assert_eq!(
        instance.check_open(&unknown, &config).unwrap_err(),
        "no profile named \"nope[2J\""
    );
    for bad in [
        PathBuf::from("relative"),
        PathBuf::from("/nonexistent/dir"),
        PathBuf::from("/etc/passwd"),
        PathBuf::from("/tmp/\u{1b}[2J"),
    ] {
        let open = crabitty_ipc::OpenWindow {
            working_directory: Some(bad.clone()),
            as_tab: Some(true),
            ..Default::default()
        };
        assert!(instance.check_open(&open, &config).is_err(), "{bad:?}");
    }

    // Nothing was spawned or opened by any of it.
    assert!(sa.lock().unwrap().is_empty());
    assert!(sb.lock().unwrap().is_empty());
    assert_eq!(a.window.tabs().len(), 1);
    assert_eq!(b.window.tabs().len(), 1);

    // The shell then opens the target through that window's own
    // `TerminalWindow::open_request`.
    let OpenTarget::Tab(_, req) = instance.check_open(&tab, &config).unwrap() else {
        panic!("a tab");
    };
    a.window.open_request(&mut a.host, &req).unwrap();
    assert_eq!(a.window.tabs().len(), 2);
    let spawned = sa.lock().unwrap();
    assert_eq!(spawned.len(), 1);
    assert_eq!(spawned[0].request.profile.as_deref(), Some("work"));
}

/// `Instance::startup_for`: the configuration in force with the profile
/// applied; an unknown profile fails, and so does a process where no
/// window recorded its configuration yet.
#[test]
fn startup_for_applies_the_profile_to_the_configuration_in_force() {
    use crabitty_core::instance::WindowRequest;
    assert!(
        Instance::new()
            .startup_for(&WindowRequest::default())
            .is_err()
    );

    let mut config = support::config();
    config.font.size = 11.0;
    config.profile.insert(
        "big".into(),
        crabitty_config::model::Profile {
            title: Some("Big".into()),
            font_size: Some(19.0),
            ..Default::default()
        },
    );
    let mut h = Harness::with_config(20, 5, config.clone());
    let mut instance = Instance::new();
    instance.attach(&mut h.window);

    let plain = instance.startup_for(&WindowRequest::default()).unwrap();
    assert_eq!(plain.config, config);
    assert!(plain.load_ok);
    assert!(plain.diagnostics.is_empty());

    let big = instance
        .startup_for(&WindowRequest {
            profile: Some("big".into()),
            ..Default::default()
        })
        .unwrap();
    assert!((big.config.font.size - 19.0).abs() < f32::EPSILON);

    let unknown = WindowRequest {
        profile: Some("nope".into()),
        ..Default::default()
    };
    assert!(instance.startup_for(&unknown).is_err());
}
