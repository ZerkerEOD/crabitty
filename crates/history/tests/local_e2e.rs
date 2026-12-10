//! This computer's history end to end: a real test daemon serves the
//! bundled audit plugin (staged as bundled plugins are, run by its
//! supervisor and sandbox), and a window's data folder beside it holds a
//! log written by the recorder. A reading session of this crate then:
//!
//! - finds rows of both, the daemon's over its `audit` channel (which
//!   writes an access record into the daemon's log) and the window's from
//!   its folder (where nothing is written: its files stay byte for byte);
//! - replays the window log's stored output as text only;
//! - with the daemon stopped, reads the daemon's log from its folder, the
//!   daemon's `index/` files unchanged (hashed before and after).
//!
//! Needs the workspace binaries (`cargo build --workspace --all-features
//! --bins`: the plugin tool and the plugin's executable); without them, or
//! where the sandbox cannot start a service plugin (Linux), it skips with
//! a `skipping:` message. The test daemon harness and the staging run on
//! Linux and macOS only. Every folder is private to the test.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crabitty_history::offline::Instance;
use crabitty_history::sources::{Choose, Reading, ReadingOptions, Remote, Service};
use crabitty_plugin_audit_log::chain::Signer;
use crabitty_plugin_audit_log::clock::SystemClock;
use crabitty_plugin_audit_log::folder;
use crabitty_plugin_audit_log::keys::KeyState;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::outstore::{self, OutStore};
use crabitty_plugin_audit_log::query::Filter;
use crabitty_plugin_audit_log::record::{self, body2};
use crabitty_plugin_audit_log::recorder::Recorder;
use crabitty_plugin_audit_log::remote::PLUGIN_ID;
use crabitty_plugin_audit_log::settings::Settings;
use crabitty_plugin_audit_log::store::{DirStore, MemStore};
use crabitty_plugin_rpc::capture::{CaptureEvent, CommandBegin, CommandEnd, EndState, OutputData};
use crabitty_sessiond::testing::{TestDaemon, TestOptions, built_binary, private_root, skip};

const SLOW: Duration = Duration::from_secs(120);
const WINDOW_RUN: &str = "00000000000000dd";
const DAEMON_RUN: &str = "00000000000000cc";

fn plugin_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/audit-log")
}

/// `<dir>/<id>/plugin.toml` and the manifest's entry.
fn stage(dir: &Path, exe: &Path) {
    let out = dir.join(PLUGIN_ID);
    std::fs::create_dir_all(out.join("bin")).unwrap();
    std::fs::copy(plugin_dir().join("plugin.toml"), out.join("plugin.toml")).unwrap();
    let entry = out.join("bin/audit-log");
    std::fs::copy(exe, &entry).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(d) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.push(p.clone());
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Every file under `d` with its bytes.
fn files(d: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    walk(d)
        .into_iter()
        .filter(|p| p.is_file())
        .map(|p| {
            let b = std::fs::read(&p).unwrap_or_default();
            (p, b)
        })
        .collect()
}

/// The files of every `index/` folder under `d`, hashed.
fn index_hashes(d: &Path) -> BTreeMap<PathBuf, String> {
    walk(d)
        .into_iter()
        .filter(|p| p.is_file() && p.components().any(|c| c.as_os_str() == "index"))
        .map(|p| {
            let h = crabitty_plugin_audit_log::chain::hex(&crabitty_plugin_audit_log::chain::hash(
                &std::fs::read(&p).unwrap_or_default(),
            ));
            (p, h)
        })
        .collect()
}

/// Records of kind `kind` in every chain of `data`.
fn records_of(data: &Path, kind: &str) -> usize {
    walk(data)
        .into_iter()
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("seg-"))
        })
        .map(|p| {
            std::fs::read(&p)
                .unwrap_or_default()
                .split(|&b| b == b'\n')
                .filter(|l| record::parse_line(l).is_ok_and(|r| r.kind == kind))
                .count()
        })
        .sum()
}

/// Writes `commands` (pane, line, output) into the data folder `data` as
/// an instance of run `run` does: the main chain when the folder's lock is
/// free, a chain of its own beside it when its writer holds it.
fn write_log(data: &Path, run: &str, commands: &[(u64, &str, &[u8])]) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let opened = folder::open(data, run, now).unwrap();
    let signer = Signer::from_seed(&[7; 32]);
    let cfg = LogConfig {
        version: record::V2,
        ..LogConfig::default()
    };
    let (log, recovery) = AuditLog::open_with(
        Box::new(opened.store),
        Box::new(SystemClock::default()),
        cfg,
        Some(signer.clone()),
        &opened.link,
    )
    .unwrap();
    let mut r = Recorder::new(
        log,
        Box::new(MemStore::new()),
        Box::new(SystemClock::default()),
        Settings::default(),
    );
    r.set_identity(body2::Identity {
        run: run.into(),
        host_kind: "gui".into(),
        instance: opened.instance.as_str().into(),
        ..Default::default()
    });
    r.start("1.6.0", &recovery, &KeyState::Loaded(signer));
    let out_dir = data.join(outstore::folder_for(&opened.chain));
    let id = r.log.chain_id().unwrap().to_owned();
    let out = OutStore::open(
        Box::new(DirStore::new(&out_dir).unwrap()),
        Box::new(DirStore::new(out_dir.join(outstore::SPOOL)).unwrap()),
        &id,
    )
    .unwrap();
    r.attach_output(out, None, Some("test".into()));
    r.set_capture_active(true);
    for (i, (pane, line, bytes)) in commands.iter().enumerate() {
        let capture = i as u64 + 1;
        let batch = vec![
            CaptureEvent::Begin(Box::new(CommandBegin {
                capture,
                run: run.into(),
                pane: *pane,
                tab: 1,
                window: 1,
                cmd: capture,
                command: Some((*line).into()),
                cwd: Some("/srv".into()),
                started: now + capture,
                cols: 80,
                rows: 24,
                ..CommandBegin::default()
            })),
            CaptureEvent::Data(OutputData {
                capture,
                pane: *pane,
                ms: 1,
                bytes: bytes.to_vec(),
            }),
            CaptureEvent::End(CommandEnd {
                capture,
                pane: *pane,
                state: EndState::Finished,
                exit: Some(0),
                finished: now + capture + 1,
                total_bytes: bytes.len() as u64,
                typed_by: vec![],
            }),
        ];
        let _ = r.on_capture(&batch);
    }
    r.end("1.6.0", false).unwrap();
    drop(opened.lock);
}

fn sandbox_unavailable(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    ["namespace", "sandbox", "landlock", "seccomp"]
        .iter()
        .any(|w| m.contains(w))
}

fn options(data_root: Option<PathBuf>, socket: &Path) -> ReadingOptions {
    ReadingOptions {
        data_root,
        service: Service::Local {
            endpoint: Some(socket.to_path_buf()),
        },
        window_log: true,
        ..ReadingOptions::default()
    }
}

fn marker_rows(found: &crabitty_history::sources::Found, marker: &str) -> Vec<String> {
    found
        .rows
        .iter()
        .filter(|(_, r)| r.command.as_deref() == Some(marker))
        .map(|(s, _)| s.clone())
        .collect()
}

#[test]
fn this_computers_windows_and_sessions_are_read_and_the_daemon_is_never_written_offline() {
    // Broken, the command would miss one of this computer's two logs,
    // write into the window's folder (an index, a lock, an access record),
    // start or need the daemon for its log, or rebuild the daemon's index
    // when it reads it from disk.
    let (Some(tool), Some(exe)) = (
        built_binary(crabitty_brand::PLUGIN_TOOL_BINARY_NAME),
        built_binary("audit-log"),
    ) else {
        skip(
            "local_e2e",
            "the plugin tool or the audit plugin's executable is not built beside the tests \
             (`cargo build --workspace --all-features --bins`)",
        );
        return;
    };
    let root = private_root().unwrap();
    let bundled = root.join("bundled");
    stage(&bundled, &exe);
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let td = TestDaemon::start_with(TestOptions {
        services: true,
        root: Some(root.clone()),
        plugin_tool: Some(tool),
        plugin_service_home: Some(home),
        plugin_bundled: Some(bundled),
        ..TestOptions::default()
    })
    .unwrap();
    let socket = td.socket.clone();
    let sessions = Choose {
        here: false,
        sessions: true,
        remote: Remote::No,
        skip: Vec::new(),
    };

    // The first channel starts the daemon's plugin, which makes its log.
    let until = Instant::now() + SLOW;
    loop {
        assert!(Instant::now() < until, "the daemon's log never answered");
        let mut r = Reading::open(options(None, &socket)).unwrap();
        let scope = r.scope(&sessions);
        let f = r.search(
            &scope,
            &Filter::default(),
            10,
            Instant::now() + Duration::from_secs(30),
        );
        let state = f
            .local
            .iter()
            .find(|(s, _)| s == "service")
            .and_then(|(_, w)| w.clone());
        let _ = r.finish();
        match state {
            None => break,
            Some(m) if cfg!(target_os = "linux") && sandbox_unavailable(&m) => {
                skip(
                    "local_e2e",
                    &format!("the service plugin cannot start here: {m}"),
                );
                return;
            }
            // The host publishes its plugins a moment after it starts.
            Some(m) if m.contains("switched off") || m.contains("did not answer") => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Some(m) => panic!("the daemon's log: {m}"),
        }
    }
    let service_data = walk(&root)
        .into_iter()
        .find(|p| {
            p.ends_with("log2")
                && p.to_string_lossy().contains(PLUGIN_ID)
                && p.to_string_lossy().contains("sessiond")
        })
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .expect("the daemon's data folder");
    // <data>/plugins/<id>/data@sessiond
    let data_root = service_data
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .unwrap()
        .to_path_buf();
    assert_eq!(Instance::Daemon.folder(&data_root), service_data);
    write_log(
        &service_data,
        DAEMON_RUN,
        &[(5, "e2e-daemon-marker", b"daemon out\r\n")],
    );
    let window_data = Instance::Window.folder(&data_root);
    std::fs::create_dir_all(&window_data).unwrap();
    write_log(
        &window_data,
        WINDOW_RUN,
        &[(
            3,
            "e2e-window-marker",
            b"\x1b]52;c;aGk=\x07\x1b]0;title\x07window \x1b[32mout\x1b[0m\r\n",
        )],
    );
    let window_before = files(&window_data);
    let access_before = records_of(&service_data, "access");

    // Both logs, the daemon running.
    let both = Choose::default();
    let until = Instant::now() + SLOW;
    let (found, window_id) = loop {
        assert!(Instant::now() < until, "both markers never came");
        let mut r = Reading::open(options(Some(data_root.clone()), &socket)).unwrap();
        assert!(r.has_window_log());
        let scope = r.scope(&both);
        let f = r.search(
            &scope,
            &Filter::text("e2e"),
            50,
            Instant::now() + Duration::from_secs(30),
        );
        let w = marker_rows(&f, "e2e-window-marker");
        let d = marker_rows(&f, "e2e-daemon-marker");
        if w == ["local"] && d == ["service"] {
            let id = f
                .rows
                .iter()
                .find(|(s, _)| s == "local")
                .map(|(_, r)| r.id.clone())
                .unwrap();
            // The window's stored output, as text only.
            let o = r.output("local", &id, Instant::now() + Duration::from_secs(30));
            let text =
                crabitty_history::print::output_text(o.output.as_ref().expect("output"), false);
            assert!(text.contains("window out"), "{text:?}");
            assert!(!text.contains('\x1b'));
            assert!(!text.contains("title"));
            assert!(!r.service_read_offline());
            let _ = r.finish();
            break (f, id);
        }
        let _ = r.finish();
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(found.read_any);
    assert!(!window_id.is_empty());
    assert!(
        records_of(&service_data, "access") > access_before,
        "the daemon wrote an access record"
    );
    assert_eq!(records_of(&window_data, "access"), 0);
    assert_eq!(
        files(&window_data),
        window_before,
        "nothing was written into the window's folder"
    );

    // The daemon stopped: its log is read from its folder, unchanged.
    drop(td);
    let index_before = index_hashes(&service_data);
    let mut r = Reading::open(options(Some(data_root.clone()), &socket)).unwrap();
    let scope = r.scope(&sessions);
    let f = r.search(
        &scope,
        &Filter::text("e2e-daemon-marker"),
        10,
        Instant::now() + SLOW,
    );
    assert!(r.service_read_offline(), "{f:?}");
    assert_eq!(marker_rows(&f, "e2e-daemon-marker"), ["service"], "{f:?}");
    let _ = r.finish();
    assert_eq!(
        index_hashes(&service_data),
        index_before,
        "the daemon's index files are unchanged"
    );
}
