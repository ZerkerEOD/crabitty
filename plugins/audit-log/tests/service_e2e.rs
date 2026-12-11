//! The audit-log service end to end on Linux and macOS: the real
//! supervisor starts the real `sandbox-exec` launcher (Landlock and seccomp
//! on Linux, the system sandbox on macOS), which executes
//! the `audit-log` binary; the test plays the host's part the service-host
//! wiring will take over: it delivers command events over the RPC
//! (`guest.on-events`) and answers the plugin's host calls (`secrets`,
//! `settings`, `events.subscribe`, `ui`, `files`, `timers`, `log`) with a
//! fake implementation of `HostCalls`. The service writes its log in its
//! data directory (the one directory its sandbox may write); the test then
//! verifies that log from outside.
//!
//! Every file lives under a temporary directory; nothing touches the
//! user's home, keychain or session bus. Needs the workspace binaries
//! (`just test` builds them first).

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_plugin_audit_log::chain;
use crabitty_plugin_audit_log::keys::{ANCHOR_V2_NAME, KEY_NAME};
use crabitty_plugin_audit_log::record;
use crabitty_plugin_audit_log::verify::{self, Mode, Options};
use crabitty_plugin_audit_log::wit::{self, Event, PaneInfo, UiEvent};
use crabitty_plugin_host::service::{
    HostCalls, LaunchPlan, SERVICE_MEMORY, ServiceContext, ServiceHandle, Timing, launch_with,
};
use crabitty_plugin_rpc::api::{ActionContext, Activation, WitError};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::value::{Reader, Value};

const SECRET: &str = "ghp_E2Esecret0123456789abcdefghijklmnopqr";

/// The host side the test plays.
#[derive(Default)]
struct FakeHost {
    secrets: Mutex<BTreeMap<String, String>>,
    keychain_down: bool,
    calls: Mutex<Vec<(String, Vec<u8>)>>,
    subscribed: Mutex<Option<u8>>,
    written: Mutex<Vec<u8>>,
}

fn ok_unit() -> Response {
    Response::Returned(Ok::<(), WitError>(()).to_bytes())
}

impl HostCalls for FakeHost {
    fn call(&self, plugin: &str, name: &str, args: &[u8]) -> Option<Response> {
        assert_eq!(plugin, "io.zerkersec.audit-log");
        self.calls
            .lock()
            .unwrap()
            .push((name.to_owned(), args.to_vec()));
        let down = || {
            Response::Returned(
                Err::<(), WitError>(WitError::Unsupported("no keychain".into())).to_bytes(),
            )
        };
        Some(match name {
            "secrets.get" => {
                if self.keychain_down {
                    down()
                } else {
                    let n = String::from_bytes(args).unwrap();
                    let v = self.secrets.lock().unwrap().get(&n).cloned();
                    Response::Returned(Ok::<Option<String>, WitError>(v).to_bytes())
                }
            }
            "secrets.set" => {
                if self.keychain_down {
                    down()
                } else {
                    let (n, v) = <(String, String)>::from_bytes(args).unwrap();
                    self.secrets.lock().unwrap().insert(n, v);
                    ok_unit()
                }
            }
            "settings.get-all" => {
                let kv = vec![
                    ("log_command_text".to_owned(), "true".to_owned()),
                    ("retention_days".to_owned(), "90".to_owned()),
                    (
                        "redact_patterns".to_owned(),
                        r#"["internal-[0-9]{4}"]"#.to_owned(),
                    ),
                ];
                let mut w = vec![0u8];
                wit::encode_key_values(&kv, &mut w);
                Response::Returned(w)
            }
            "events.subscribe" => {
                *self.subscribed.lock().unwrap() = Some(args[0]);
                ok_unit()
            }
            "timers.start" => Response::Returned(Ok::<u64, WitError>(1).to_bytes()),
            "ui.choose-file" => Response::Returned(Ok::<u64, WitError>(7).to_bytes()),
            "files.write" => {
                let mut r = Reader::new(args);
                assert_eq!(r.u64().unwrap(), 99);
                *self.written.lock().unwrap() = r.bytes().unwrap();
                ok_unit()
            }
            "log.write" => Response::Returned(Vec::new()),
            n if n.starts_with("ui.") => ok_unit(),
            _ => return None,
        })
    }
}

impl FakeHost {
    fn last(&self, name: &str) -> Option<Vec<u8>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, a)| a.clone())
    }
}

fn bin_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().and_then(Path::parent).unwrap().to_path_buf()
}

fn launcher() -> PathBuf {
    let p = bin_dir().join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
    assert!(
        p.is_file(),
        "{} is missing: build the workspace binaries first (`cargo build --workspace --all-features --bins`, as `just test` does)",
        p.display()
    );
    p
}

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("audit-e2e-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("plugin/bin")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::copy(
            env!("CARGO_BIN_EXE_audit-log"),
            root.join("plugin/bin/audit-log"),
        )
        .unwrap();
        Self { root }
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    fn start(&self, host: Arc<FakeHost>) -> ServiceHandle {
        let plan = LaunchPlan {
            program: self.root.join("plugin/bin/audit-log"),
            read_exec: vec![self.root.join("plugin")],
            read_write: vec![self.data()],
            memory: SERVICE_MEMORY,
            deny_network: true,
            plugin_id: "io.zerkersec.audit-log".into(),
            launcher: launcher(),
            require_strong_sandbox: true,
            lpac: false,
        };
        let granted: Vec<String> = [
            "terminal.info",
            "terminal.commands",
            "terminal.record",
            "secrets",
            "ui.status",
            "ui.panel",
            "ui.file-dialog",
            "ui.notify",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let ctx = ServiceContext {
            host_calls: Some(host),
            timing: Timing::default(),
            ..ServiceContext::default()
        };
        let h = launch_with(&plan, &granted, ctx).unwrap_or_else(|e| panic!("launch: {e}"));
        let info = Activation {
            reason: "onStartupFinished".into(),
            api_version: crabitty_plugin_api::API_VERSION.into(),
            host_version: "0.0.0".into(),
            granted,
            restored_state: None,
        };
        assert_eq!(h.activate(&info), Ok(Ok(())), "log: {}", h.log().tail(20));
        h
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn send(h: &ServiceHandle, batch: &[Event]) {
    let r = h
        .call(
            "guest.on-events",
            &wit::encode_batch(batch),
            Duration::from_secs(30),
        )
        .unwrap_or_else(|e| panic!("on-events: {e}; log: {}", h.log().tail(20)));
    assert_eq!(r, Response::Returned(Vec::new()));
}

fn ui(h: &ServiceHandle, e: UiEvent) {
    h.call("guest.on-ui", &e.to_bytes(), Duration::from_secs(30))
        .unwrap();
}

fn command(i: u64, line: &str, exit: i32) -> Event {
    Event::CommandFinished(wit::Command {
        pane: 1,
        tab: 1,
        window: 1,
        command_line: Some(line.to_owned()),
        cwd: Some("file://web1/home/u".into()),
        exit_code: Some(exit),
        started: Some(1_763_251_200_000 + i),
        finished: 1_763_251_200_100 + i,
        duration_ms: Some(100),
    })
}

/// Text of the last `ui.show-text-panel`.
fn text_panel(host: &FakeHost) -> String {
    let a = host.last("ui.show-text-panel").expect("a text panel");
    let mut r = Reader::new(&a);
    let _panel = r.string().unwrap();
    let _window = Option::<u64>::decode(&mut r).unwrap();
    let _title = r.string().unwrap();
    r.string().unwrap()
}

fn all_bytes(dir: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(all_bytes(&p));
        } else {
            out.extend(std::fs::read(&p).unwrap());
        }
    }
    out
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[test]
fn service_logs_commands_over_rpc_and_the_log_verifies() {
    let f = Fixture::new("main");
    let host = Arc::new(FakeHost::default());
    let mut h = f.start(host.clone());
    let bits = host.subscribed.lock().unwrap().expect("subscribed");
    assert_ne!(bits & wit::kinds::COMMANDS, 0);
    assert_ne!(bits & wit::kinds::RECORDING, 0);
    let key_hex = {
        let s = host.secrets.lock().unwrap();
        s[KEY_NAME].strip_prefix("ed25519:").unwrap().to_owned()
    };
    let public = chain::Signer::from_seed(&chain::unhex::<32>(&key_hex).unwrap()).public();

    send(
        &h,
        &[
            Event::PaneOpened(PaneInfo {
                id: 1,
                tab: 1,
                window: 1,
                profile: Some("bash".into()),
                rows: 24,
                cols: 80,
                ..Default::default()
            }),
            command(1, &format!("export GITHUB_TOKEN={SECRET}"), 0),
            command(2, "deploy internal-4242 --force", 1),
            Event::Lost(wit::kinds::COMMANDS, 3),
            command(3, "ls -la", 0),
        ],
    );
    // Recording: switched on by the action for pane 1.
    assert_eq!(
        h.run_action(
            "record",
            None,
            ActionContext {
                window: Some(1),
                pane: Some(1)
            }
        ),
        Ok(Ok(()))
    );
    send(
        &h,
        &[
            Event::Recorded(1, 0, format!("$ echo {SECRET}\r\n").into_bytes()),
            Event::Recorded(1, 20, b"plain output\r\n".to_vec()),
        ],
    );
    // The status segment shows the recording.
    let st = host.last("ui.set-status").unwrap();
    assert!(
        contains(&st, "Recording 1 pane"),
        "{}",
        String::from_utf8_lossy(&st)
    );

    // Verify through the UI.
    assert_eq!(
        h.run_action("verify", None, ActionContext::default()),
        Ok(Ok(()))
    );
    let report = text_panel(&host);
    assert!(report.starts_with("The log is intact."), "{report}");
    assert!(report.contains(&chain::hex(&public)), "{report}");

    // The list panel.
    assert_eq!(
        h.run_action("show", None, ActionContext::default()),
        Ok(Ok(()))
    );
    let list = host.last("ui.show-list-panel").unwrap();
    assert!(contains(&list, "[REDACTED:"));
    assert!(!contains(&list, SECRET));
    // Filter: failed commands only.
    ui(
        &h,
        UiEvent::Submitted(
            "filter".into(),
            "apply".into(),
            vec![("exit".into(), "failed".into())],
        ),
    );
    let list = host.last("ui.show-list-panel").unwrap();
    assert!(contains(&list, "[REDACTED:user-1]"));
    assert!(!contains(&list, "ls -la"));

    // Export through the file dialog.
    assert_eq!(
        h.run_action("export", None, ActionContext::default()),
        Ok(Ok(()))
    );
    ui(&h, UiEvent::FileChosen(7, 99));
    let export = host.written.lock().unwrap().clone();
    assert!(!export.is_empty());
    let r = verify::verify_segments(
        &[("export".into(), export.clone())],
        Mode::Export,
        &Options {
            expected_key: Some(public),
            ..Options::default()
        },
    );
    assert!(r.ok() && r.sealed, "{r}");
    assert!(!contains(&export, SECRET));

    // Shut down: the session ends with a shutdown checkpoint.
    let exit = h.shutdown();
    println!("exit: {exit:?}");
    let anchor = host.secrets.lock().unwrap()[ANCHOR_V2_NAME].clone();
    let opts = Options {
        expected_key: Some(public),
        anchor: verify::parse_anchor(&anchor),
        require_signed: true,
    };
    let folder = verify::verify_path(&f.data(), &opts).unwrap();
    assert!(folder.ok(), "{folder}");
    let rep = folder.primary();
    assert!(rep.sealed, "{folder}");
    // The anchor kept in the keyring is the shutdown checkpoint itself:
    // the host still answers the plugin while it shuts it down.
    assert_eq!(
        verify::parse_anchor(&anchor).map(|a| a.0),
        rep.last_signed.as_ref().map(|l| l.0)
    );
    // A quit is not a gap.
    assert_eq!(rep.gaps.get("plugin-disabled"), None, "{rep}");
    assert_eq!(rep.gaps.get("events-lost"), Some(&1));
    // The secret is nowhere in the data directory: log or recording.
    let everything = all_bytes(&f.data());
    assert!(!contains(&everything, SECRET));
    assert!(
        !contains(&everything, &key_hex),
        "the signing key reached a file"
    );
    let recs: Vec<_> = std::fs::read_dir(f.data().join("recordings"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(recs.len(), 1);
    // The command records.
    // Every segment in order of name: a run that crosses midnight has two,
    // and the commands are in the older one.
    let mut segs: Vec<PathBuf> = std::fs::read_dir(f.data().join("log2"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    segs.sort();
    assert!(!segs.is_empty(), "no segment was written");
    let text: String = segs
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    let cmds: Vec<record::Record> = text
        .lines()
        .filter_map(|l| record::parse_line(l.as_bytes()).ok())
        .filter(|r| r.kind == "command")
        .collect();
    assert_eq!(cmds.len(), 3);
    assert_eq!(cmds[0].str("host"), Some("web1"));
    assert_eq!(cmds[0].str("profile"), Some("bash"));
    assert_eq!(cmds[1].i64("exit"), Some(1));
    // The offline verifier binary agrees.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_audit-log"))
        .args(["verify"])
        .arg(f.data())
        .args(["--pubkey", &chain::hex(&public), "--anchor", &anchor])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Linux: the peak resident size (`VmHWM`); `None` elsewhere.
fn vm_hwm_kib(pid: u32) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let l = s.lines().find(|l| l.starts_with("VmHWM:"))?;
    l.split_whitespace().nth(1)?.parse().ok()
}

#[test]
fn killed_mid_flood_the_next_start_recovers_and_the_log_verifies() {
    let f = Fixture::new("kill");
    let host = Arc::new(FakeHost::default());
    let h = f.start(host.clone());
    let pid = h.pid();
    let t = Instant::now();
    let mut sent = 0u64;
    for b in 0..200u64 {
        let batch: Vec<Event> = (0..256)
            .map(|i| command(b * 256 + i, &format!("make target-{b}-{i} TOKEN=abc{i}"), 0))
            .collect();
        send(&h, &batch);
        sent += 256;
    }
    let el = t.elapsed();
    let hwm = vm_hwm_kib(pid);
    println!(
        "{sent} command events in {el:?} ({:.0}/s); service peak RSS {hwm:?} KiB",
        sent as f64 / el.as_secs_f64()
    );
    // Kill without warning.
    let st = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(st.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.exit().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(h);
    // Restart on the same data directory.
    let mut h = f.start(host.clone());
    send(&h, &[command(1, "after the crash", 0)]);
    h.shutdown();
    let folder = verify::verify_path(&f.data(), &Options::default()).unwrap();
    let rep = folder.primary();
    assert!(folder.ok() && rep.sealed, "{folder}");
    assert_eq!(rep.gaps.get("unclean-shutdown"), Some(&1), "{folder}");
    // Everything the killed session handled before its last sync is there:
    // at most a second of records can be lost.
    let text: Vec<u8> = all_bytes(&f.data().join("log2"));
    let n = text
        .split(|&b| b == b'\n')
        .filter(|l| contains(l, "\"kind\":\"command\""))
        .count() as u64;
    println!("{n} of {} commands durable after the kill", sent + 1);
    assert!(n >= sent / 2, "{n}");
    assert!(!contains(&text, "TOKEN=abc"));
}

#[test]
fn without_a_keychain_the_log_continues_unsigned_and_says_so() {
    let f = Fixture::new("nokey");
    let host = Arc::new(FakeHost {
        keychain_down: true,
        ..FakeHost::default()
    });
    let mut h = f.start(host.clone());
    send(&h, &[command(1, "id", 0)]);
    let st = host.last("ui.set-status").unwrap();
    assert!(contains(&st, "Audit not signed"));
    h.shutdown();
    let folder = verify::verify_path(&f.data(), &Options::default()).unwrap();
    let rep = folder.primary();
    assert!(
        folder.ok() && rep.signed == 0 && rep.unsigned > 0,
        "{folder}"
    );
    assert_eq!(rep.gaps.get("signing-unavailable"), Some(&1), "{folder}");
    let everything = all_bytes(&f.data());
    assert!(!contains(&everything, "ed25519:"));
    assert!(host.secrets.lock().unwrap().is_empty());
}
