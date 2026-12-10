//! The `audit` channel end to end: the bundled plugin, staged as bundled
//! plugins are, runs in a real test daemon (its headless plugin host, the
//! supervisor, the sandbox launcher) and serves its log; a window-side
//! instance of the plugin (in this process) opens the channel through the
//! daemon's own channel routing, as the window's connection to the local
//! service does, and searches and reads a timeline, also as the history
//! view asks (a command written with output into the service's folder by a
//! second instance: its output comes back over the channel). The open writes
//! `access` records into the service's log. A paired device and an account
//! the owner shares sessions with cannot open it.
//!
//! Needs the workspace binaries (`cargo build --workspace --all-features
//! --bins`: the plugin tool and the plugin's executable); without them, or
//! where the sandbox cannot start a service plugin (Linux only), it skips
//! with a `skipping:` message. Every folder is private to the test.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_plugin_audit_log::query::{At, Filter};
use crabitty_plugin_audit_log::remote::{Got, SourceState};
use crabitty_plugin_audit_log::service::{Host, Service};
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::remote::{ChannelEvent, ChannelOpened, ClientRole, CloseReason, names};
use crabitty_plugin_rpc::value::{Bytes, Value};
use crabitty_session_proto::ids::ClientId;
use crabitty_session_proto::msg::{ClientKind, Message, PluginMsg, Role};
use crabitty_sessiond::msg::{ChannelMsg, PluginsPort};
use crabitty_sessiond::testing::{
    TestConn, TestDaemon, TestEvent, TestOptions, built_binary, private_root,
};

const ID: &str = "io.zerkersec.audit-log";
const SLOW: Duration = Duration::from_secs(120);

fn plugin_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// `<dir>/<id>/plugin.toml` and the manifest's Linux entry.
fn stage(dir: &Path, exe: &Path) {
    let out = dir.join(ID);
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

fn sandbox_unavailable(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    ["namespace", "sandbox", "landlock", "seccomp"]
        .iter()
        .any(|w| m.contains(w))
}

/// The window-side host: `channels3.open-host(none, …)` becomes a channel
/// of the test connection through the daemon's routing; what the daemon
/// sends back is handed to the window-side plugin.
struct Bridge {
    port: Arc<dyn PluginsPort>,
    conn: TestConn,
    next: u32,
    detail: Option<String>,
}

impl Host for Bridge {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        let ok = || Ok::<(), WitError>(()).to_bytes();
        Ok(match name {
            "channels3.open-host" => {
                let (host, plugin, chan_name) =
                    <(Option<String>, String, String)>::from_bytes(args).unwrap();
                assert_eq!(host, None, "the local service");
                self.next += 1;
                self.port.channel(ChannelMsg::Open {
                    conn: self.conn.id,
                    client: ClientId(self.conn.id.0),
                    role: Role::ReadWrite,
                    chan: self.next,
                    plugin,
                    name: chan_name,
                });
                Ok::<u64, WitError>(u64::from(self.next)).to_bytes()
            }
            n if n == names::CHANNELS_SEND => {
                let (c, Bytes(b)) = <(u64, Bytes)>::from_bytes(args).unwrap();
                self.port.channel(ChannelMsg::Data {
                    conn: self.conn.id,
                    chan: c as u32,
                    bytes: b,
                });
                ok()
            }
            n if n == names::CHANNELS_CLOSE => {
                let (c,) = <(u64,)>::from_bytes(args).unwrap();
                self.port.channel(ChannelMsg::Close {
                    conn: self.conn.id,
                    chan: c as u32,
                });
                Vec::new()
            }
            "channels3.close-detail" => self.detail.take().to_bytes(),
            "timers.start" => Ok::<u64, WitError>(1).to_bytes(),
            _ => ok(),
        })
    }
}

/// Hands what the daemon sent to the window-side plugin; `Err` with the
/// refusal when the channel was refused.
fn deliver(svc: &mut Service, b: &mut Bridge, wait: Duration) -> Result<bool, String> {
    let Some(ev) = b.conn.recv(wait) else {
        return Ok(false);
    };
    let e = match ev {
        TestEvent::Msg(Message::Plugin(PluginMsg::ChannelOpened { chan })) => {
            ChannelEvent::Opened(ChannelOpened {
                chan: u64::from(chan),
                client: 0,
                role: ClientRole::ReadWrite,
                name: "audit".into(),
            })
        }
        TestEvent::Msg(Message::Plugin(PluginMsg::ChannelData { chan, bytes })) => {
            ChannelEvent::Data(u64::from(chan), bytes)
        }
        TestEvent::Msg(Message::Plugin(PluginMsg::ChannelRefused { chan, message })) => {
            b.detail = Some(message.clone());
            svc.handle(
                b,
                names::ON_CHANNEL,
                &(ChannelEvent::Closed(u64::from(chan), CloseReason::Refused),).to_bytes(),
            );
            return Err(message);
        }
        TestEvent::Msg(Message::Plugin(PluginMsg::ChannelClose { chan, .. })) => {
            ChannelEvent::Closed(u64::from(chan), CloseReason::Normal)
        }
        _ => return Ok(true),
    };
    svc.handle(b, names::ON_CHANNEL, &(e,).to_bytes());
    Ok(true)
}

/// Opens a channel for `conn` and waits for the daemon's word: `Ok` when
/// opened, `Err` with the refusal.
fn try_open(port: &Arc<dyn PluginsPort>, conn: &TestConn, chan: u32) -> Result<(), String> {
    port.channel(ChannelMsg::Open {
        conn: conn.id,
        client: ClientId(conn.id.0),
        role: Role::ReadWrite,
        chan,
        plugin: ID.into(),
        name: "audit".into(),
    });
    let until = Instant::now() + SLOW;
    loop {
        match conn.recv(until.saturating_duration_since(Instant::now())) {
            Some(TestEvent::Msg(Message::Plugin(PluginMsg::ChannelOpened { chan: c })))
                if c == chan =>
            {
                return Ok(());
            }
            Some(TestEvent::Msg(Message::Plugin(PluginMsg::ChannelRefused {
                chan: c,
                message,
            }))) if c == chan => return Err(message),
            Some(TestEvent::Closed) | None => return Err("nothing came".into()),
            Some(_) => {}
        }
    }
}

#[test]
fn the_window_reads_the_service_log_over_the_channel() {
    let tool = built_binary(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
    let exe = built_binary("audit-log");
    let (Some(tool), Some(exe)) = (tool, exe) else {
        crabitty_sessiond::testing::skip(
            "remote_audit_e2e",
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
    let port = td.ports().plugins.clone().expect("the plugin port");

    // The window-side instance (its own data folder).
    let window_data = common::temp_dir("e2e-window");
    let mut svc = Service::new(&window_data);
    let mut b = Bridge {
        port: Arc::clone(&port),
        conn: td.connect(),
        next: 0,
        detail: None,
    };
    let sources = vec!["service".to_owned()];
    let until = Instant::now() + SLOW;
    // Ask until the service answers: the first ask starts its plugin.
    let page = loop {
        assert!(Instant::now() < until, "no answer within {SLOW:?}");
        let p = svc
            .query_api()
            .search(&mut b, &sources, &Filter::default(), None, 50);
        if !p.pending {
            break p;
        }
        match deliver(&mut svc, &mut b, Duration::from_millis(100)) {
            Ok(_) => {}
            // Linux containers may lack Landlock or namespaces; macOS
            // always has its sandbox, so there a refusal is a failure.
            Err(m) if cfg!(target_os = "linux") && sandbox_unavailable(&m) => {
                crabitty_sessiond::testing::skip(
                    "remote_audit_e2e",
                    &format!("the service plugin cannot start here: {m}"),
                );
                return;
            }
            // The host publishes its plugins a moment after it starts:
            // ask again.
            Err(m) if m.contains("no such plugin") => {
                drop(svc);
                svc = Service::new(&window_data);
            }
            Err(m) => panic!("refused: {m}"),
        }
    };
    let src = svc
        .query_api()
        .sources()
        .into_iter()
        .find(|s| s.id == "service")
        .unwrap();
    assert_eq!(src.state, SourceState::Ready, "{page:?}");
    assert!(
        page.parts
            .iter()
            .all(|(_, s)| *s == crabitty_plugin_audit_log::remote::PartState::Done),
        "{page:?}"
    );
    // A timeline comes back (of a pane the log may or may not have).
    let (run, pane) = page
        .rows
        .first()
        .map_or((String::new(), 1), |(_, r)| (r.run.clone(), r.pane));
    let until = Instant::now() + SLOW;
    loop {
        assert!(Instant::now() < until, "no timeline");
        match svc
            .query_api()
            .timeline(&mut b, "service", &run, pane, &At::Newest, 10, 0)
        {
            Got::Ready(r) => {
                r.expect("a timeline page");
                break;
            }
            Got::Loading => {
                let _ = deliver(&mut svc, &mut b, Duration::from_millis(100));
            }
        }
    }
    // Its verifier answers too.
    let until = Instant::now() + SLOW;
    loop {
        assert!(Instant::now() < until, "no verify answer");
        match svc.query_api().verify(&mut b, "service") {
            Got::Ready(r) => {
                r.expect("a verify summary");
                break;
            }
            Got::Loading => {
                let _ = deliver(&mut svc, &mut b, Duration::from_millis(100));
            }
        }
    }

    // The history view of the window: a command with output, written into
    // the service's folder by a second instance from capture events (the
    // daemon passes no output on yet), found by a search across the
    // window's sources and replayed from the service's stored output.
    let service_data = walk(&root)
        .into_iter()
        .find(|p| {
            p.ends_with("log2")
                && p.to_string_lossy().contains(ID)
                && p.to_string_lossy().contains("sessiond")
        })
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .expect("the service's data folder");
    common::second_writer(
        &service_data,
        "00000000000000cc",
        None,
        &[(5, "e2e-history-marker", b"\x1b[33mamber\x1b[0m\r\n")],
    );
    let ask = |svc: &mut Service, b: &mut Bridge, name: &str, args: Vec<u8>| -> Vec<u8> {
        match svc.handle(b, name, &args) {
            crabitty_plugin_rpc::call::Response::Returned(v) => v,
            other => panic!("{other:?}"),
        }
    };
    use crabitty_plugin_rpc::views::{self as vw, names as vn};
    let until = Instant::now() + SLOW;
    let hits = loop {
        assert!(Instant::now() < until, "no view search answer");
        let a = (
            "history".to_owned(),
            "e2e-history-marker".to_owned(),
            None::<String>,
            50u32,
        )
            .to_bytes();
        let mut h = vw::SearchResult::from_bytes(&ask(&mut svc, &mut b, vn::SEARCH, a))
            .unwrap()
            .expect("hits");
        // The first hit says what is searched.
        h.hits
            .retain(|x| x.source != crabitty_plugin_audit_log::history::SCOPE);
        if !h.pending && !h.hits.is_empty() {
            break h;
        }
        let _ = deliver(&mut svc, &mut b, Duration::from_millis(100));
    };
    assert_eq!(
        hits.hits[0].source, "service|00000000000000cc|5",
        "{hits:?}"
    );
    let until = Instant::now() + SLOW;
    let page = loop {
        assert!(Instant::now() < until, "no view timeline answer");
        let a = (
            "history".to_owned(),
            hits.hits[0].source.clone(),
            hits.hits[0].block.clone(),
            vw::Direction::Around,
            50u32,
        )
            .to_bytes();
        let p = vw::TimelineResult::from_bytes(&ask(&mut svc, &mut b, vn::TIMELINE, a))
            .unwrap()
            .expect("a page");
        if !p.pending {
            break p;
        }
        let _ = deliver(&mut svc, &mut b, Duration::from_millis(100));
    };
    // The record list's request: the service's list rows, the command
    // among them, named by its position in the service's log.
    let until = Instant::now() + SLOW;
    let list = loop {
        assert!(Instant::now() < until, "no records answer");
        match svc.query_api().records(
            &mut b,
            "service",
            &crabitty_plugin_audit_log::service::Filter::default(),
            None,
            500,
        ) {
            Got::Ready(r) => break r.expect("a page of the record list"),
            Got::Loading => {
                let _ = deliver(&mut svc, &mut b, Duration::from_millis(100));
            }
        }
    };
    assert!(
        list.rows
            .iter()
            .any(|r| r.row.title == "e2e-history-marker" && r.row.id.starts_with("local|log2@")),
        "{list:?}"
    );
    // `SearchIn`: the daemon narrows by names itself (no note that the
    // rows were narrowed here), and the names reach it.
    let scope_with = |names: Vec<String>| crabitty_plugin_audit_log::scope::Scope {
        local: vec![crabitty_plugin_audit_log::scope::LocalSource::Service],
        hosts_filter: names,
        ..Default::default()
    };
    let marker = Filter::text("e2e-history-marker");
    for (names, found) in [
        (Vec::new(), true),
        (vec!["no-such-name.example".to_owned()], false),
    ] {
        let scope = scope_with(names);
        let until = Instant::now() + SLOW;
        let p = loop {
            assert!(Instant::now() < until, "no answer to SearchIn");
            let p = svc
                .query_api()
                .search_scope(&mut b, &scope, &marker, None, 50);
            if !p.pending {
                break p;
            }
            let _ = deliver(&mut svc, &mut b, Duration::from_millis(100));
        };
        assert_eq!(!p.rows.is_empty(), found, "{p:?}");
        assert_ne!(
            p.note.as_deref(),
            Some(crabitty_plugin_audit_log::remote::NOTE_FILTERED_HERE),
            "the daemon was asked without the names"
        );
    }
    let block = page
        .blocks
        .iter()
        .find(|x| x.command == "e2e-history-marker")
        .expect("the command");
    let vw::Body::Output(o) = &block.body else {
        panic!("{:?}", block.body)
    };
    assert!(
        o.bytes.windows(5).any(|w| w == b"amber"),
        "{:?}",
        String::from_utf8_lossy(&o.bytes)
    );

    // A paired device (TLS) and an account the owner shares sessions
    // with: refused before the plugin hears of them.
    let device = td.connect_with(
        ClientKind::Mobile,
        crabitty_session_proto::features::OFFERED,
        crabitty_session_transport::PeerInfo {
            kind: crabitty_session_transport::PeerKind::Tls,
            admin: true,
            pid: None,
            uid: None,
            bridge_addr: None,
            device: None,
            role_ceiling: Role::ReadWrite,
            scope: crabitty_session_transport::Scope::All,
            account: None,
            account_id: None,
            integrity: None,
        },
    );
    let m = try_open(&port, &device, 1).unwrap_err();
    assert_eq!(
        m,
        "Only a connection from this machine or over ssh can open this."
    );
    let guest = td.connect_guest(ClientKind::Test, Role::ReadWrite, &["shared"]);
    assert!(try_open(&port, &guest, 1).is_err());

    // The service's log holds an `access` record for the window's open
    // (and none for the refused ones: they never reached the plugin).
    let logs: Vec<PathBuf> = walk(&root)
        .into_iter()
        .filter(|p| {
            p.ends_with("log2")
                && p.to_string_lossy().contains(ID)
                && p.to_string_lossy().contains("sessiond")
        })
        .collect();
    assert_eq!(logs.len(), 1, "{logs:?}");
    let records = common::chain_records(&logs[0]);
    let access: Vec<_> = records.iter().filter(|r| r.kind == "access").collect();
    assert_eq!(access.len(), 1, "{access:?}");
    assert_eq!(access[0].str("event"), Some("opened"));
    assert_eq!(access[0].str("peer"), Some("admin"));
    // Nothing of the window's reading reached its own folder but nothing:
    // no pin for the local service, no answers on disk.
    assert!(!window_data.join("remotes").exists());
    drop(td);
    let _ = std::fs::remove_dir_all(&root);
}

/// A command of a pane of the session daemon, with its
/// output, reaches the bundled audit log running in that service (in its
/// box) and comes back through the history view over the channel. The
/// pane is the test service's scripted pane: it prints what a shell with
/// shell integration prints (OSC 133 prompt, command, output and end
/// marks).
#[test]
fn a_service_panes_command_and_its_output_reach_the_services_log() {
    let tool = built_binary(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
    let exe = built_binary("audit-log");
    let (Some(tool), Some(exe)) = (tool, exe) else {
        crabitty_sessiond::testing::skip(
            "remote_audit_e2e",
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
        scripted: true,
        services: true,
        root: Some(root.clone()),
        plugin_tool: Some(tool),
        plugin_service_home: Some(home),
        plugin_bundled: Some(bundled),
        ..TestOptions::default()
    })
    .unwrap();
    let port = td.ports().plugins.clone().expect("the plugin port");
    let window_data = common::temp_dir("e2e-pane-window");
    let mut svc = Service::new(&window_data);
    let mut b = Bridge {
        port: Arc::clone(&port),
        conn: td.connect(),
        next: 0,
        detail: None,
    };
    // The first ask starts the service's plugin host and the audit log.
    let sources = vec!["service".to_owned()];
    let until = Instant::now() + SLOW;
    loop {
        assert!(Instant::now() < until, "no answer within {SLOW:?}");
        let p = svc
            .query_api()
            .search(&mut b, &sources, &Filter::default(), None, 50);
        if !p.pending {
            break;
        }
        match deliver(&mut svc, &mut b, Duration::from_millis(100)) {
            Ok(_) => {}
            Err(m) if cfg!(target_os = "linux") && sandbox_unavailable(&m) => {
                crabitty_sessiond::testing::skip(
                    "remote_audit_e2e",
                    &format!("the service plugin cannot start here: {m}"),
                );
                return;
            }
            Err(m) if m.contains("no such plugin") => {
                drop(svc);
                svc = Service::new(&window_data);
            }
            Err(m) => panic!("refused: {m}"),
        }
    }

    // A session of the service, and one command in its pane.
    let user = td.connect();
    user.send(crabitty_session_proto::msg::ControlMsg::NewSession {
        name: Some("audited".into()),
        launch: crabitty_session_proto::intent::Launch::default(),
        size: None,
        attach: None,
    });
    user.expect("Created", |m| {
        matches!(m, crabitty_session_proto::msg::ControlMsg::Created { .. })
    });
    let pane = *td.scripts().started().last().expect("the session's pane");
    let s = td.scripts();
    let ask = |svc: &mut Service, b: &mut Bridge, name: &str, args: Vec<u8>| -> Vec<u8> {
        match svc.handle(b, name, &args) {
            crabitty_plugin_rpc::call::Response::Returned(v) => v,
            other => panic!("{other:?}"),
        }
    };
    use crabitty_plugin_rpc::views::{self as vw, names as vn};
    let search = |svc: &mut Service, b: &mut Bridge, query: &str| {
        let a = (
            "history".to_owned(),
            query.to_owned(),
            None::<String>,
            50u32,
        )
            .to_bytes();
        let mut h = vw::SearchResult::from_bytes(&ask(svc, b, vn::SEARCH, a))
            .unwrap()
            .expect("hits");
        // The first hit says what is searched.
        h.hits
            .retain(|x| x.source != crabitty_plugin_audit_log::history::SCOPE);
        h
    };
    // A first command: once the log has it, the service's plugin host
    // follows this pane's commands, and captures their output from then
    // on. Output a pane prints before that is not captured; a person's
    // shell types its first command long after the pane opens, this
    // script at once.
    s.output(
        pane,
        b"\x1b]133;A\x07$ \x1b]133;B\x07echo e2e-warm-up\r\n\x1b]133;C\x07\x1b]133;D;0\x07",
    );
    let until = Instant::now() + SLOW;
    loop {
        assert!(
            Instant::now() < until,
            "the first command never reached the log"
        );
        let h = search(&mut svc, &mut b, "e2e-warm-up");
        if !h.pending && !h.hits.is_empty() {
            break;
        }
        let _ = deliver(&mut svc, &mut b, Duration::from_millis(100));
    }
    s.output(pane, b"\x1b]133;A\x07$ \x1b]133;B\x07");
    s.output(pane, b"echo e2e-pane-marker\r\n\x1b]133;C\x07");
    s.output(pane, b"\x1b[35mpane-output-violet\x1b[0m\r\n");
    s.output(pane, b"\x1b]133;D;0\x07\x1b]133;A\x07$ ");

    let until = Instant::now() + SLOW;
    let hits = loop {
        assert!(
            Instant::now() < until,
            "the pane's command never reached the log"
        );
        let h = search(&mut svc, &mut b, "e2e-pane-marker");
        if !h.pending && !h.hits.is_empty() {
            break h;
        }
        let _ = deliver(&mut svc, &mut b, Duration::from_millis(100));
    };
    // The output is stored when the command ends, which may be after the
    // command is found: ask again until its block holds the output.
    let until = Instant::now() + SLOW;
    let mut last = String::new();
    loop {
        assert!(
            Instant::now() < until,
            "the pane's output never reached the log; last block: {last}"
        );
        let a = (
            "history".to_owned(),
            hits.hits[0].source.clone(),
            hits.hits[0].block.clone(),
            vw::Direction::Around,
            50u32,
        )
            .to_bytes();
        let p = vw::TimelineResult::from_bytes(&ask(&mut svc, &mut b, vn::TIMELINE, a))
            .unwrap()
            .expect("a page");
        let block = p
            .blocks
            .iter()
            .find(|x| x.command.contains("e2e-pane-marker"));
        if let Some(vw::Body::Output(o)) = block.map(|x| &x.body)
            && o.bytes
                .windows(b"pane-output-violet".len())
                .any(|w| w == b"pane-output-violet")
        {
            break;
        }
        last = format!("{block:?}");
        let _ = deliver(&mut svc, &mut b, Duration::from_millis(100));
    }
    drop(td);
}
