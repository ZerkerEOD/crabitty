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

/// A host with API 1.3 (`run-info`), settings it can change, and the
/// `set-capture` calls it was sent.
struct Host13 {
    inner: Fake,
    api_1_3: bool,
    settings: Vec<(String, String)>,
    capture: Vec<(bool, u32, u32, bool, bool)>,
}

impl Host for Host13 {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        use crabitty_plugin_rpc::capture::{
            FullscreenMode, HostKind, RunDetails, SetCaptureArgs, names,
        };
        match name {
            names::RUN_INFO if self.api_1_3 => {
                return Ok(Ok::<RunDetails, WitError>(RunDetails {
                    run: "00000000000000bb".into(),
                    host: HostKind::Gui,
                    machine: "m".into(),
                    user: "u".into(),
                    uid: None,
                    pid: 1,
                    exe: "x".into(),
                    dev_build: false,
                })
                .to_bytes());
            }
            names::RUN_INFO | names::SET_CAPTURE if !self.api_1_3 => {
                return Err(format!("unknown function {name}"));
            }
            names::SET_CAPTURE => {
                let (on, o) = SetCaptureArgs::from_bytes(args).map_err(|e| e.to_string())?;
                self.capture.push((
                    on,
                    o.head_bytes,
                    o.tail_bytes,
                    o.fullscreen == FullscreenMode::Keep,
                    o.unmarked,
                ));
            }
            "settings.get-all" => {
                let mut w = vec![0u8];
                wit::encode_key_values(&self.settings, &mut w);
                return Ok(w);
            }
            _ => {}
        }
        self.inner.call(name, args)
    }
}

fn host13(api_1_3: bool) -> Host13 {
    Host13 {
        inner: Fake::default(),
        api_1_3,
        settings: Vec::new(),
        capture: Vec::new(),
    }
}

fn settings_changed(svc: &mut Service, h: &mut Host13, kv: &[(&str, &str)]) {
    h.settings = kv
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    svc.handle(
        h,
        "guest.on-events",
        &wit::encode_batch(&[Event::SettingsChanged]),
    );
}

#[test]
fn set_capture_follows_the_settings() {
    let dir = std::env::temp_dir().join(format!("audit-inproc-capture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut h = host13(true);
    let mut svc = Service::new(&dir);
    returned(svc.handle(
        &mut h,
        "guest.activate",
        &(Activation::default(),).to_bytes(),
    ));
    // On at activation: half of 1024 KiB each, a marker for full-screen
    // programs, slices of unmarked panes.
    assert_eq!(h.capture, [(true, 512 * 1024, 512 * 1024, false, true)]);
    assert!(svc.recorder().unwrap().output_status().stored);
    // A change that matters asks again; one that does not, does not.
    settings_changed(
        &mut svc,
        &mut h,
        &[
            ("output_command_kb", "64"),
            ("output_fullscreen", "\"keep\""),
            ("output_unmarked", "false"),
        ],
    );
    assert_eq!(
        h.capture.last(),
        Some(&(true, 32 * 1024, 32 * 1024, true, false))
    );
    let n = h.capture.len();
    settings_changed(
        &mut svc,
        &mut h,
        &[
            ("output_command_kb", "64"),
            ("output_fullscreen", "\"keep\""),
            ("output_unmarked", "false"),
            ("retention_days", "30"),
        ],
    );
    assert_eq!(h.capture.len(), n);
    // Command text off switches capture off; storing output off too.
    settings_changed(&mut svc, &mut h, &[("log_command_text", "false")]);
    assert_eq!(h.capture.last().map(|c| c.0), Some(false));
    assert!(!svc.recorder().unwrap().output_status().stored);
    settings_changed(&mut svc, &mut h, &[]);
    assert_eq!(h.capture.last().map(|c| c.0), Some(true));
    settings_changed(&mut svc, &mut h, &[("output_capture", "false")]);
    assert_eq!(h.capture.last().map(|c| c.0), Some(false));
    returned(svc.handle(&mut h, "guest.deactivate", &[]));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_older_host_logs_commands_without_output() {
    let dir = std::env::temp_dir().join(format!("audit-inproc-older-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut h = host13(false);
    let mut svc = Service::new(&dir);
    returned(svc.handle(
        &mut h,
        "guest.activate",
        &(Activation::default(),).to_bytes(),
    ));
    assert!(h.capture.is_empty(), "never asked");
    let batch = wit::encode_batch(&[Event::CommandFinished(wit::Command {
        command_line: Some("make".into()),
        finished: 1,
        ..Default::default()
    })]);
    returned(svc.handle(&mut h, "guest.on-events", &batch));
    returned(svc.handle(&mut h, "guest.deactivate", &[]));
    let mut found = false;
    for e in std::fs::read_dir(dir.join("log2")).unwrap() {
        let data = std::fs::read(e.unwrap().path()).unwrap();
        for l in data.split(|&b| b == b'\n') {
            if let Ok(r) = crabitty_plugin_audit_log::record::parse_line(l)
                && r.kind == "command"
            {
                assert_eq!(r.str("out_state"), Some("off"));
                found = true;
            }
        }
    }
    assert!(found);
    assert!(
        !dir.join("out").exists(),
        "no output folder on an older host"
    );
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(rep.ok(), "{rep}");
    let _ = std::fs::remove_dir_all(&dir);
}
