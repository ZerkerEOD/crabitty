//! API 1.1 in the audit log (plugins spec 12.2.1, remote-sessions spec
//! 16.5): the "record this pane" action asks the host to record the pane
//! (`terminal2.set-recording`), losses arrive with their reason, and on a
//! 1.0 host (no `terminal2`) the plugin keeps working and stops asking.

use crabitty_plugin_audit_log::service::{Host, Service};
use crabitty_plugin_audit_log::wit as audit_wit;
use crabitty_plugin_rpc::api::{ActionContext, Activation, WitError};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::remote::{Kinds, Kinds2, LossReason, LostDetail, TerminalEvent};
use crabitty_plugin_rpc::value::Value;

#[derive(Default)]
struct Fake {
    old_host: bool,
    recording: Vec<(u64, bool)>,
    subscribed2: Option<u8>,
    /// The session daemon's host: `ui` calls are unsupported.
    daemon: bool,
    /// Panes of a session window (GUI) or of a session (daemon).
    session_panes: Vec<u64>,
    /// `pane-info2` calls made.
    info2: Vec<u64>,
}

impl Host for Fake {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        let ok = || Ok::<(), WitError>(()).to_bytes();
        match name {
            "terminal2.set-recording" | "terminal2.subscribe" if self.old_host => {
                Err(format!("unknown function {name}"))
            }
            "terminal2.set-recording" => {
                self.recording
                    .push(<(u64, bool)>::from_bytes(args).unwrap());
                Ok(ok())
            }
            "terminal2.subscribe" => {
                let (k, _): (Kinds2, Option<Vec<u64>>) = Value::from_bytes(args).unwrap();
                self.subscribed2 = Some(k.0);
                Ok(ok())
            }
            n if n.starts_with("ui.") && self.daemon => Ok(Err::<(), WitError>(
                WitError::Unsupported("no UI in the session daemon".into()),
            )
            .to_bytes()),
            "sessions.pane-info2" => {
                let (pane,) = <(u64,)>::from_bytes(args).unwrap();
                self.info2.push(pane);
                let d = crabitty_plugin_rpc::remote::PaneDetails {
                    session: self.session_panes.contains(&pane).then_some(1),
                    ..Default::default()
                };
                Ok(Ok::<_, WitError>(d).to_bytes())
            }
            "secrets.get" => Ok(Ok::<Option<String>, WitError>(None).to_bytes()),
            "settings.get-all" => Err(format!("unknown function {name}")),
            "timers.start" => Ok(Ok::<u64, WitError>(3).to_bytes()),
            "log.write" => Ok(Vec::new()),
            _ => Ok(ok()),
        }
    }
}

fn returned(r: Response) -> Vec<u8> {
    match r {
        Response::Returned(b) => b,
        Response::Failed(m) => panic!("failed: {m}"),
    }
}

fn record_action(svc: &mut Service, host: &mut Fake, pane: u64) {
    let args = (
        "record".to_owned(),
        None::<String>,
        ActionContext {
            window: Some(1),
            pane: Some(pane),
        },
    )
        .to_bytes();
    let r = returned(svc.handle(host, "guest.run-action", &args));
    assert_eq!(Result::<(), String>::from_bytes(&r), Ok(Ok(())));
}

#[test]
fn the_record_action_switches_the_hosts_recording() {
    let dir = std::env::temp_dir().join(format!("audit-api11-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut host = Fake::default();
    let mut svc = Service::new(&dir);
    returned(svc.handle(
        &mut host,
        "guest.activate",
        &(Activation::default(),).to_bytes(),
    ));
    assert_eq!(
        host.subscribed2,
        Some(Kinds2::RECORDING_RESIZED | Kinds2::DETAILED_LOSS)
    );
    record_action(&mut svc, &mut host, 7);
    record_action(&mut svc, &mut host, 7);
    assert_eq!(host.recording, vec![(7, true), (7, false)]);

    // A loss with its reason becomes a gap record naming it.
    let batch = (vec![TerminalEvent::Lost(LostDetail {
        kinds: Kinds(4),
        kinds2: Kinds2(0),
        count: 3,
        reason: LossReason::PluginInactive,
    })],)
        .to_bytes();
    returned(svc.handle(&mut host, "terminal2-guest.on-terminal-events", &batch));
    returned(svc.handle(&mut host, "guest.deactivate", &[]));
    let log = std::fs::read_dir(dir.join("log2"))
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect::<String>();
    assert!(log.contains("plugin-inactive"), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_api_1_0_host_is_asked_once() {
    let dir = std::env::temp_dir().join(format!("audit-api10-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut host = Fake {
        old_host: true,
        ..Fake::default()
    };
    let mut svc = Service::new(&dir);
    returned(svc.handle(
        &mut host,
        "guest.activate",
        &(Activation::default(),).to_bytes(),
    ));
    record_action(&mut svc, &mut host, 7);
    record_action(&mut svc, &mut host, 8);
    assert!(host.recording.is_empty());
    returned(svc.handle(&mut host, "guest.deactivate", &[]));
    let _ = std::fs::remove_dir_all(&dir);
}

fn pane_opened(id: u64) -> audit_wit::Event {
    audit_wit::Event::PaneOpened(audit_wit::PaneInfo {
        id,
        tab: 1,
        window: 1,
        ..Default::default()
    })
}

fn command(pane: u64, line: &str) -> audit_wit::Event {
    audit_wit::Event::CommandFinished(audit_wit::Command {
        pane,
        tab: 1,
        window: 1,
        command_line: Some(line.into()),
        ..Default::default()
    })
}

fn logged(dir: &std::path::Path) -> String {
    let mut out = String::new();
    if let Ok(rd) = std::fs::read_dir(dir.join("log2")) {
        for e in rd.flatten() {
            out.push_str(&String::from_utf8_lossy(
                &std::fs::read(e.path()).unwrap_or_default(),
            ));
        }
    }
    out
}

/// One activated instance over `host`, fed one batch, then deactivated
/// (so the log is written out): the log's text, the events the recorder
/// handled and the directory.
fn feed(
    name: &str,
    host: &mut Fake,
    batch: Vec<audit_wit::Event>,
) -> (String, u64, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("audit-api11-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut svc = Service::new(&dir);
    returned(svc.handle(host, "guest.activate", &(Activation::default(),).to_bytes()));
    returned(svc.handle(host, "guest.on-events", &batch.to_bytes()));
    let handled = svc.recorder().expect("activated").stats.events;
    returned(svc.handle(host, "guest.deactivate", &[]));
    (logged(&dir), handled, dir)
}

#[test]
fn the_gui_instance_skips_session_panes_completely() {
    // Pane 5 is local, pane 9 a session window's.
    let mut host = Fake {
        session_panes: vec![9],
        ..Fake::default()
    };
    let (log, handled, dir) = feed(
        "gui-skip",
        &mut host,
        vec![
            pane_opened(5),
            pane_opened(9),
            command(5, "echo local-marker"),
            command(9, "echo session-marker"),
            audit_wit::Event::PaneClosed(9),
            audit_wit::Event::PaneClosed(5),
        ],
    );
    assert!(log.contains("local-marker"), "{log}");
    assert!(!log.contains("session-marker"), "{log}");
    // Pane 9's events never reached the recorder (opened, command,
    // closed): only pane 5's three did.
    assert_eq!(handled, 3);
    // Each pane asked about when it opened, and a pane not known as a
    // session pane again at its command (its window may have been linked
    // to its session since).
    assert_eq!(host.info2, vec![5, 9, 5]);
    // A host that gives no place (`sessions3`, API 1.4) cannot name a
    // session pane to the service: recording one is refused here.
    let mut svc = Service::new(&dir);
    returned(svc.handle(
        &mut host,
        "guest.activate",
        &(Activation::default(),).to_bytes(),
    ));
    let args = (
        "record".to_owned(),
        None::<String>,
        ActionContext {
            window: Some(1),
            pane: Some(9),
        },
    )
        .to_bytes();
    let r = returned(svc.handle(&mut host, "guest.run-action", &args));
    let r = Result::<(), String>::from_bytes(&r).unwrap();
    assert!(r.is_err_and(|e| e.contains("cannot be recorded from a window yet")));
    assert!(host.recording.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_pane_linked_to_its_session_after_it_was_seen_is_left_to_the_service() {
    // Pane 9 is first described before its window is linked to its
    // session (no session), then linked: its next command is the
    // service's to log, not this window's.
    let dir = std::env::temp_dir().join(format!("audit-api11-late-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut host = Fake::default();
    let mut svc = Service::new(&dir);
    returned(svc.handle(
        &mut host,
        "guest.activate",
        &(Activation::default(),).to_bytes(),
    ));
    let batch = vec![pane_opened(9), command(9, "echo before-link")];
    returned(svc.handle(&mut host, "guest.on-events", &batch.to_bytes()));
    host.session_panes.push(9);
    let batch = vec![command(9, "echo after-link")];
    returned(svc.handle(&mut host, "guest.on-events", &batch.to_bytes()));
    returned(svc.handle(&mut host, "guest.deactivate", &[]));
    let log = logged(&dir);
    assert!(log.contains("before-link"), "{log}");
    assert!(!log.contains("after-link"), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_daemon_instance_records_session_panes() {
    // In the daemon every pane is a session pane, and is logged.
    let mut host = Fake {
        daemon: true,
        session_panes: vec![9],
        ..Fake::default()
    };
    let (log, handled, dir) = feed(
        "daemon-keep",
        &mut host,
        vec![pane_opened(9), command(9, "echo daemon-marker")],
    );
    assert!(log.contains("daemon-marker"), "{log}");
    assert_eq!(handled, 2);
    assert!(host.info2.is_empty(), "the daemon asks nothing");
    let _ = std::fs::remove_dir_all(&dir);
}
