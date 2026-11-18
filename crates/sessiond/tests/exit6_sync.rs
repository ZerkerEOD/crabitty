//! Exit test 9, `exit_sync` (supporter-services spec 23.5; EXIT6): two
//! desktops' local daemons (real `TestDaemon`s with their sync agents,
//! device registries, the TLS listener on the first) against the real Go
//! sync server (`cmd/sync serve --authorizer none`, built offline from the
//! services checkout, on loopback with a private data directory), reached
//! through the sync agents' own exchanges over a loopback HTTP client:
//! - the second desktop joins through the first's pairing QR with `join`
//!   (`InviteCreate { join: true }` on the first, `PairVia` with the URI
//!   on the second, which fetches the wrap and adopts `K_sync`);
//! - edits made on each desktop reach the other (`config` and a
//!   `theme:` file, 11.5);
//! - a simultaneous edit yields a conflict copy beside the file and a
//!   `sync.conflict` event on that daemon's `test` channel;
//! - rotation (`SyncRotate`: new key, epoch and namespace) and re-join
//!   through the server's mailbox (`SyncInvite` / `SyncJoin`);
//! - a rollback by the server (the test stops it, puts back an older copy
//!   of its data directory and starts it again) is refused: the device
//!   reports it and keeps its newer file;
//! - the server's files (database, blobs, log) hold no logical name and no
//!   canary from the synced files.
//!
//! Skipped, with a message, when the services checkout or a Go toolchain
//! is missing; in the gate both are present and it runs.

#![cfg(unix)]

mod exit6_common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use exit6_common::half_b::{
    GoProc, LoopbackExchanges, TempDir, go_binary, grant_key_file, hex, holding, of_type, skip,
    wait_channel,
};
use exit6_common::{fresh_device, relaxed};
use hermitty_crypto::KeySigner;
use hermitty_session_client::{Connection, HelloOptions, PairTarget, PairedVia, SecretText};
use hermitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, InviteVia, Platform, SyncStatusInfo,
};
use hermitty_session_transport::{Autostart, connect_local};
use hermitty_sessiond::testing::{TestConn, TestDaemon, TestOptions};

/// The Go sync server with a data directory that outlives its process, so
/// the test can stop it, rewrite its store and start it again on the same
/// port.
struct Server {
    bin: PathBuf,
    base: TempDir,
    key: PathBuf,
    port: u16,
    proc: Option<GoProc>,
}

impl Server {
    fn start(test: &str) -> Option<Self> {
        let bin = match go_binary("sync") {
            Ok(b) => b,
            Err(why) => {
                skip(test, &why);
                return None;
            }
        };
        let base = TempDir::new();
        let (_, key) = grant_key_file(&base.0);
        let mut s = Self {
            bin,
            base,
            key,
            port: 0,
            proc: None,
        };
        s.run();
        Some(s)
    }

    fn data(&self) -> PathBuf {
        self.base.0.join("data")
    }

    fn run(&mut self) {
        let dir = TempDir::new();
        let ready = dir.0.join("ready");
        let args: Vec<OsString> = vec![
            "serve".into(),
            "--listen".into(),
            format!("127.0.0.1:{}", self.port).into(),
            "--rate".into(),
            "0".into(),
            "--grant-key".into(),
            self.key.clone().into_os_string(),
            "--data".into(),
            self.data().into_os_string(),
            "--ready-file".into(),
            ready.clone().into_os_string(),
            "--authorizer".into(),
            "none".into(),
        ];
        let p = GoProc::start(&self.bin, args, dir, &ready);
        if self.port == 0 {
            self.port = p
                .addr
                .rsplit_once(':')
                .and_then(|(_, port)| port.parse().ok())
                .expect("port");
        }
        self.proc = Some(p);
    }

    fn stop(&mut self) {
        if let Some(mut p) = self.proc.take() {
            p.kill();
        }
    }

    fn addr(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn log(&self) -> String {
        self.proc
            .as_ref()
            .map(|p| std::fs::read_to_string(&p.log).unwrap_or_default())
            .unwrap_or_default()
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let t = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&p, &t);
        } else {
            std::fs::copy(&p, &t).unwrap();
        }
    }
}

fn desktop(server: &Server, tls: bool, extra: &str) -> TestDaemon {
    let ex: Arc<dyn hermitty_sessiond::relay::Exchanges> =
        Arc::new(LoopbackExchanges(server.addr()));
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: tls.then(|| "127.0.0.1:0".parse().unwrap()),
        net_limits: Some(relaxed()),
        device_key: Some(fresh_device() as Arc<dyn KeySigner>),
        sync_exchanges: Some(ex),
        config_toml: format!(
            "sync.enabled = true\nservices.sync = \"http://{}\"\nnotify.default_rules = false\n{extra}\
             [[notify.channel]]\nname = \"sync\"\nkind = \"test\"\n\
             [[notify.rule]]\nname = \"sync\"\nevents = [\"sync.conflict\"]\nchannels = [\"sync\"]\n",
            server.addr()
        ),
        ..TestOptions::default()
    })
    .expect("desktop daemon")
}

#[track_caller]
fn sync_now(c: &TestConn) {
    c.send(ControlMsg::SyncNow);
    let m = c.expect("SyncNow answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(m, ControlMsg::Done);
}

fn status(c: &TestConn) -> SyncStatusInfo {
    c.send(ControlMsg::SyncStatus);
    match c.expect("SyncStatusReply", |m| {
        matches!(m, ControlMsg::SyncStatusReply(_))
    }) {
        ControlMsg::SyncStatusReply(s) => s,
        _ => unreachable!(),
    }
}

/// The status once `ok` holds: `SyncStatus` answers the last look's facts
/// while a round runs (6.4), so a check waits for the round to end.
fn wait_status(c: &TestConn, what: &str, ok: impl Fn(&SyncStatusInfo) -> bool) -> SyncStatusInfo {
    let end = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let s = status(c);
        if ok(&s) {
            return s;
        }
        assert!(std::time::Instant::now() < end, "{what}: {s:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn config(td: &TestDaemon) -> PathBuf {
    td.root.join("config.toml")
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

/// Replaces `from` by `to` in the daemon's synced config file.
fn edit(td: &TestDaemon, from: &str, to: &str) {
    let t = read(&config(td));
    assert!(t.contains(from), "{from} in {t}");
    std::fs::write(config(td), t.replacen(from, to, 1)).unwrap();
}

/// The `notify.long_command` value as a marker of which version a file is.
fn marker(t: &str) -> Option<String> {
    t.lines()
        .find(|l| l.trim_start().starts_with("notify.long_command") || l.contains("long_command"))
        .map(|l| l.split('"').nth(1).unwrap_or_default().to_owned())
}

fn conflict_copies(td: &TestDaemon) -> Vec<PathBuf> {
    std::fs::read_dir(&td.root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("config.toml.conflict-"))
        })
        .collect()
}

#[test]
fn two_desktops_join_sync_conflict_rotate_and_refuse_a_rollback() {
    let Some(mut server) = Server::start("exit_sync") else {
        return;
    };
    let canary = hex(&hermitty_crypto::random::<8>().unwrap());
    let config_canary = format!("exit6b-config-canary-{canary}");
    let theme_canary = format!("exit6b-theme-canary-{canary}");

    // Desktop A: enables sync first (its round makes K_sync and the
    // namespace) and offers the TLS listener for pairing.
    let a = desktop(
        &server,
        true,
        &format!("# {config_canary}\nnotify.long_command = \"17s\"\n"),
    );
    let ca = a.connect();
    let themes = hermitty_config::Sources {
        user: Some(config(&a)),
        ..hermitty_config::Sources::default()
    }
    .theme_dir()
    .expect("theme dir");
    std::fs::create_dir_all(&themes).unwrap();
    std::fs::write(
        themes.join("exit6b.toml"),
        format!("# {theme_canary}\n[colors]\nforeground = \"#c0c0c0\"\n"),
    )
    .unwrap();
    sync_now(&ca);
    let s = wait_status(&ca, "A's key and blobs", |s| {
        s.epoch.is_some() && s.blobs >= 2
    });
    let e1 = s.epoch.expect("A holds a key");

    // B joins through A's pairing QR with `join`.
    ca.send(ControlMsg::InviteCreate {
        role: DeviceRole::ReadWrite,
        ttl_s: 120,
        via: InviteVia {
            tls: true,
            broker: false,
        },
        join: true,
    });
    let uri = match ca.expect("Invitation", |m| {
        matches!(m, ControlMsg::Invitation { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Invitation { uri, .. } => uri,
        m => panic!("{m:?}"),
    };
    assert!(
        hermitty_pairing::PairUri::parse(&uri)
            .expect("pairing URI")
            .join
            .is_some(),
        "the QR carries the join secret"
    );
    let b = desktop(&server, false, "");
    let cb = b.connect();
    let mut gui = Connection::open(
        connect_local(&b.endpoint(), Autostart::Never).expect("B's socket"),
        HelloOptions::new(ClientKind::Gui, "exit6"),
    )
    .expect("B hello");
    let paired = gui
        .pair_via(
            &PairTarget::Uri(SecretText(uri)),
            "desk b",
            Platform::Linux,
            None,
        )
        .expect("B pairs with A");
    assert!(matches!(paired, PairedVia::Paired { .. }), "{paired:?}");
    wait_status(&cb, "B adopted A's key", |s| s.epoch == Some(e1));
    sync_now(&cb);
    let bt = read(&config(&b));
    assert!(bt.contains(&config_canary), "A's config reached B: {bt}");
    assert_eq!(marker(&bt).as_deref(), Some("17s"));
    let b_theme = hermitty_config::Sources {
        user: Some(config(&b)),
        ..hermitty_config::Sources::default()
    }
    .theme_dir()
    .unwrap()
    .join("exit6b.toml");
    assert!(
        read(&b_theme).contains(&theme_canary),
        "the theme reached B"
    );
    // Host-only tables stay each device's own (11.5).
    assert!(bt.contains(&format!("http://{}", server.addr())));
    // B's own first file met A's at the join: B may have kept a conflict
    // copy of it already (11.5); the counts below are relative.
    let base = (conflict_copies(&a), conflict_copies(&b));
    let base_ev = (
        of_type(&a.state_dir(), "sync", "sync.conflict").len(),
        of_type(&b.state_dir(), "sync", "sync.conflict").len(),
    );

    // Edits on each side reach the other.
    edit(&a, "\"17s\"", "\"18s\"");
    sync_now(&ca);
    sync_now(&cb);
    assert_eq!(marker(&read(&config(&b))).as_deref(), Some("18s"));
    edit(&b, "\"18s\"", "\"21s\"");
    sync_now(&cb);
    sync_now(&ca);
    assert_eq!(marker(&read(&config(&a))).as_deref(), Some("21s"));

    // A simultaneous edit: whichever side uploads second gets a conflict
    // copy of its own version and a `sync.conflict` event; both end with
    // the first upload's version.
    edit(&a, "\"21s\"", "\"31s\"");
    edit(&b, "\"21s\"", "\"32s\"");
    sync_now(&cb);
    sync_now(&ca);
    sync_now(&cb);
    let new = |all: Vec<PathBuf>, old: &[PathBuf]| -> Vec<PathBuf> {
        all.into_iter().filter(|p| !old.contains(p)).collect()
    };
    let (ka, kb) = (
        new(conflict_copies(&a), &base.0),
        new(conflict_copies(&b), &base.1),
    );
    assert_eq!(ka.len() + kb.len(), 1, "one conflict copy: {ka:?} {kb:?}");
    let (loser, copy, mine, theirs, before, other, other_before) = if ka.is_empty() {
        (&b, &kb[0], "32s", "31s", base_ev.1, &a, base_ev.0)
    } else {
        (&a, &ka[0], "31s", "32s", base_ev.0, &b, base_ev.1)
    };
    assert_eq!(
        marker(&read(copy)).as_deref(),
        Some(mine),
        "the copy keeps the local edit"
    );
    assert_eq!(marker(&read(&config(&a))).as_deref(), Some(theirs));
    assert_eq!(marker(&read(&config(&b))).as_deref(), Some(theirs));
    let ev = wait_channel(
        &loser.state_dir(),
        "sync",
        "sync.conflict",
        before + 1,
        Duration::from_secs(10),
    );
    assert!(ev[before].contains("config"), "{ev:?}");
    assert_eq!(
        of_type(&other.state_dir(), "sync", "sync.conflict").len(),
        other_before
    );

    // Rotation: a new key, epoch and namespace on A; B re-joins through
    // the server's mailbox.
    ca.send(ControlMsg::SyncRotate);
    let m = ca.expect("SyncRotate answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(m, ControlMsg::Done);
    let e2 = wait_status(&ca, "A's new key", |s| s.epoch.is_some_and(|e| e > e1))
        .epoch
        .expect("A's new key");
    ca.send(ControlMsg::SyncInvite);
    let join = match ca.expect("SyncInviteUri", |m| {
        matches!(
            m,
            ControlMsg::SyncInviteUri { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::SyncInviteUri { uri } => uri,
        m => panic!("{m:?}"),
    };
    cb.send(ControlMsg::SyncJoin { uri: join });
    let m = cb.expect("SyncJoin answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(m, ControlMsg::Done);
    wait_status(&cb, "B re-joined", |s| s.epoch == Some(e2));
    edit(&a, &format!("\"{theirs}\""), "\"41s\"");
    sync_now(&ca);
    sync_now(&cb);
    assert_eq!(marker(&read(&config(&b))).as_deref(), Some("41s"));

    // A rollback by the server: an older copy of its store comes back.
    server.stop();
    let old = TempDir::new();
    copy_dir(&server.data(), &old.0.join("data"));
    server.run();
    edit(&a, "\"41s\"", "\"42s\"");
    sync_now(&ca);
    sync_now(&cb);
    assert_eq!(marker(&read(&config(&b))).as_deref(), Some("42s"));
    server.stop();
    std::fs::remove_dir_all(server.data()).unwrap();
    copy_dir(&old.0.join("data"), &server.data());
    server.run();
    // The listing already offers the older version: the round stops and
    // says so (the status keeps the reason).
    cb.send(ControlMsg::SyncNow);
    match cb.expect("SyncNow answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    }) {
        ControlMsg::Error { message, .. } => {
            assert!(message.contains("refused"), "{message}");
        }
        m => panic!("a rollback was accepted: {m:?}"),
    }
    wait_status(&cb, "the rollback is reported", |s| {
        s.error.as_deref().is_some_and(|e| e.contains("refused"))
    });
    assert_eq!(
        marker(&read(&config(&b))).as_deref(),
        Some("42s"),
        "B keeps its newer file"
    );

    // The server's files and log hold no logical name and no canary.
    let log = server.log();
    let mut found = holding(
        &server.base.0,
        &[
            config_canary.as_bytes(),
            theme_canary.as_bytes(),
            b"theme:exit6b.toml",
            b"\x00\x06config",
            b"long_command",
        ],
    );
    for n in [&config_canary, &theme_canary, &"theme:".to_owned()] {
        if log.contains(n.as_str()) {
            found.push((PathBuf::from("<server log>"), n.clone()));
        }
    }
    assert!(found.is_empty(), "plaintext at the server: {found:?}");
    drop(gui);
}
