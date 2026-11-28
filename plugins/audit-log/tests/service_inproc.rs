//! The service logic in-process on every platform (the end-to-end test
//! through the sandbox runs on Linux only): exports, UI events and the
//! host calls it makes, against a fake host.

use std::collections::BTreeMap;

use crabitty_plugin_audit_log::service::{Host, Service};
use crabitty_plugin_audit_log::verify::{self, Options};
use crabitty_plugin_audit_log::wit::{self, Event, UiEvent};
use crabitty_plugin_rpc::api::{ActionContext, Activation, WitError};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::value::{Bytes, Value};

#[derive(Default)]
struct Fake {
    secrets: BTreeMap<String, String>,
    calls: Vec<String>,
    unknown: bool,
}

impl Host for Fake {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        self.calls.push(name.to_owned());
        let ok = || Ok::<(), WitError>(()).to_bytes();
        Ok(match name {
            "secrets.get" => {
                let n = String::from_bytes(args).unwrap();
                Ok::<Option<String>, WitError>(self.secrets.get(&n).cloned()).to_bytes()
            }
            "secrets.set" => {
                let (n, v) = <(String, String)>::from_bytes(args).unwrap();
                self.secrets.insert(n, v);
                ok()
            }
            // An older host without these: the plugin keeps working.
            "settings.get-all" | "timers.start" if self.unknown => {
                return Err(format!("unknown function {name}"));
            }
            "settings.get-all" => {
                let mut w = vec![0u8];
                wit::encode_key_values(&[], &mut w);
                w
            }
            "timers.start" => Ok::<u64, WitError>(3).to_bytes(),
            "ui.choose-file" => Ok::<u64, WitError>(5).to_bytes(),
            "log.write" => Vec::new(),
            _ => ok(),
        })
    }
}

fn returned(r: Response) -> Vec<u8> {
    match r {
        Response::Returned(b) => b,
        Response::Failed(m) => panic!("failed: {m}"),
    }
}

#[test]
fn service_handles_every_export() {
    let dir = std::env::temp_dir().join(format!("audit-inproc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for unknown in [false, true] {
        let mut host = Fake {
            unknown,
            ..Fake::default()
        };
        let mut svc = Service::new(&dir);
        let act = (Activation::default(),).to_bytes();
        assert_eq!(
            Result::<(), String>::from_bytes(&returned(svc.handle(
                &mut host,
                "guest.activate",
                &act
            ))),
            Ok(Ok(()))
        );
        let batch = wit::encode_batch(&[Event::CommandFinished(wit::Command {
            command_line: Some("echo hi".into()),
            finished: 1,
            ..Default::default()
        })]);
        assert!(returned(svc.handle(&mut host, "guest.on-events", &batch)).is_empty());
        returned(svc.handle(&mut host, "guest.on-timer", &7u64.to_bytes()));
        for action in ["show", "filter", "verify", "export", "pubkey"] {
            let args = (action.to_owned(), None::<String>, ActionContext::default()).to_bytes();
            let r = Result::<(), String>::from_bytes(&returned(svc.handle(
                &mut host,
                "guest.run-action",
                &args,
            )));
            assert_eq!(r, Ok(Ok(())), "{action}");
        }
        // `record` needs a pane.
        let args = (
            "record".to_owned(),
            None::<String>,
            ActionContext::default(),
        )
            .to_bytes();
        let r = Result::<(), String>::from_bytes(&returned(svc.handle(
            &mut host,
            "guest.run-action",
            &args,
        )));
        assert!(matches!(r, Ok(Err(_))));
        for e in [
            UiEvent::Button("log".into(), "refresh".into()),
            UiEvent::Row("log".into(), "local|log2|0|1".into(), "details".into()),
            UiEvent::Row("log".into(), "seq:1".into(), "details".into()),
            UiEvent::Submitted(
                "filter".into(),
                "apply".into(),
                vec![("from".into(), "bad".into())],
            ),
            UiEvent::Submitted("filter".into(), "reset".into(), vec![]),
            UiEvent::FileChosen(5, 1),
            UiEvent::Cancelled(5),
            UiEvent::PanelClosed("log".into()),
        ] {
            returned(svc.handle(&mut host, "guest.on-ui", &e.to_bytes()));
        }
        assert!(host.calls.iter().any(|c| c == "files.write"));
        assert!(host.calls.iter().any(|c| c == "ui.show-form-panel"));
        assert_eq!(
            Option::<Bytes>::from_bytes(&returned(svc.handle(&mut host, "guest.save-state", &[]))),
            Ok(None)
        );
        assert!(matches!(
            svc.handle(&mut host, "guest.nope", &[]),
            Response::Failed(_)
        ));
        assert!(matches!(
            svc.handle(&mut host, "guest.on-events", &[0xff]),
            Response::Failed(_)
        ));
        returned(svc.handle(&mut host, "guest.deactivate", &[]));
        let rep = verify::verify_path(&dir, &Options::default()).unwrap();
        assert!(rep.ok() && rep.primary().sealed, "{rep}");
    }
    // Two sessions with two keys (each fake host made its own): the second
    // logged a key record, so the log verifies as one.
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(rep.ok(), "{rep}");
    let _ = std::fs::remove_dir_all(&dir);
}
