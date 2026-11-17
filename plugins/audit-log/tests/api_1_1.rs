//! API 1.1 in the audit log (plugins spec 12.2.1, remote-sessions spec
//! 16.5): the "record this pane" action asks the host to record the pane
//! (`terminal2.set-recording`), losses arrive with their reason, and on a
//! 1.0 host (no `terminal2`) the plugin keeps working and stops asking.

use hermitty_plugin_audit_log::service::{Host, Service};
use hermitty_plugin_rpc::api::{ActionContext, Activation, WitError};
use hermitty_plugin_rpc::call::Response;
use hermitty_plugin_rpc::remote::{Kinds, Kinds2, LossReason, LostDetail, TerminalEvent};
use hermitty_plugin_rpc::value::Value;

#[derive(Default)]
struct Fake {
    old_host: bool,
    recording: Vec<(u64, bool)>,
    subscribed2: Option<u8>,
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
    let log = std::fs::read_dir(dir.join("log"))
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
