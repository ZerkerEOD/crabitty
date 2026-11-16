//! A native service plugin driven like a component (spec 8, 14.4, 14.7):
//! the real host thread activates it on an action, the real supervisor
//! starts it through the real `sandbox-exec` launcher (Landlock and
//! seccomp), its host calls run through the component host's
//! implementation, its `fs` and `process` calls through the broker
//! against the same grants, and the crash policy, restart and live disable
//! are the host's. The plugin is `plugin-rpc-test-service`, which reports
//! each action's outcome as the action's error text (shown as a banner).
//!
//! Every directory is inside the harness root (`home/`, `bin/`, `run/`);
//! nothing touches the user's home, runtime directory or keychain.
//! Needs the workspace binaries (`just test` builds them first).

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hermitty_core::layout::PaneId;
use hermitty_core::plugins::{CoreEvent, Invocation, PluginRequest, PluginState, UiEvent};
use hermitty_plugin_api::TrustLevel;
use hermitty_plugin_rpc::value::Value;
use hermitty_plugin_testkit::{FakePanes, Testkit};

const ID: &str = "dev.example.svc";

fn bin(name: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let p = exe.parent().and_then(Path::parent).unwrap().join(name);
    assert!(
        p.is_file(),
        "{} is missing: build the workspace binaries first \
         (`cargo build --workspace --all-features --bins`, as `just test` does)",
        p.display()
    );
    p
}

fn manifest(capabilities: &[&str], activation: &[&str]) -> String {
    let caps: Vec<String> = capabilities.iter().map(|c| format!("{c:?}")).collect();
    let act: Vec<String> = activation.iter().map(|c| format!("{c:?}")).collect();
    let mut m = format!(
        r#"manifest = 1
id = "{ID}"
name = "Service Probe"
version = "1.0.0"
api = "1.0.0-draft.1"
kind = "service"
activation = [{}]
capabilities = [{}]

[entry]
linux = "bin/svc"
windows = "bin/svc.exe"
"#,
        act.join(", "),
        caps.join(", ")
    );
    for (name, arg) in [
        ("call", "required"),
        ("fs-open", "required"),
        ("process", "required"),
        ("probe", "required"),
        ("exit", "none"),
        ("pid", "none"),
    ] {
        m.push_str(&format!(
            "\n[[actions]]\nname = \"{name}\"\ntitle = \"{name}\"\nargument = \"{arg}\"\n"
        ));
    }
    m
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// Runs an action of the test service and returns its report (the
/// action's error text, which the host shows as a banner).
fn act(kit: &mut Testkit, name: &str, arg: Option<&str>) -> String {
    kit.take_requests();
    kit.run_action(name, arg);
    let prefix = format!("{name}: ");
    kit.take_requests()
        .into_iter()
        .rev()
        .find_map(|r| match r {
            PluginRequest::Problem { plugin, message } if plugin == ID => {
                message.strip_prefix(&prefix).map(str::to_owned)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no report from {name}; log: {:#?}", kit.log()))
}

/// A host call made by the plugin: `name` with encoded `args`; returns the
/// encoded response.
fn host_call(kit: &mut Testkit, name: &str, args: &[u8]) -> Vec<u8> {
    let out = act(kit, "call", Some(&format!("{name}|{}", hex(args))));
    let Some(h) = out.strip_prefix("ok:") else {
        panic!("{name}: {out}");
    };
    unhex(h)
}

/// Process ids of running processes whose executable is under `root`.
fn processes_under(root: &Path) -> Vec<u32> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Ok(exe) = std::fs::read_link(e.path().join("exe"))
            && exe.starts_with(root)
        {
            out.push(pid);
        }
    }
    out
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn fake_program(kit: &Testkit, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let p = kit.root().join("bin").join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn start(capabilities: &[&str], activation: &[&str]) -> Testkit {
    Testkit::load_service(bin("plugin-rpc-test-service"))
        .manifest(manifest(capabilities, activation))
        .trust(TrustLevel::Bundled)
        .grant_all()
        .pane(FakePanes::pane(1, "one"), &["a", "b"])
        .start()
        .unwrap()
}

#[test]
fn service_plugin_end_to_end() {
    let mut kit = start(
        &[
            "ui.notify",
            "terminal.info",
            "fs.read:~/notes/*",
            "process.spawn:ssh-keygen",
            "secrets",
        ],
        &[],
    );
    let root = kit.root().to_path_buf();
    std::fs::create_dir_all(root.join("home/notes")).unwrap();
    std::fs::write(root.join("home/notes/a.txt"), "hello").unwrap();
    std::fs::write(root.join("home/secret.txt"), "top secret").unwrap();
    fake_program(&kit, "ssh-keygen", "echo \"keygen $*\"");

    // Installed, published, and no process until an activation event.
    assert_eq!(kit.state(), Some(PluginState::Idle));
    assert!(processes_under(&root).is_empty());

    // An action activates it (launch, hello, `activate`) and runs.
    let pid: u32 = act(&mut kit, "pid", None)
        .strip_prefix("ok:")
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(kit.state(), Some(PluginState::Active));
    assert_eq!(processes_under(&root), vec![pid]);
    assert!(
        kit.log()
            .iter()
            .any(|l| l.contains("sandbox-exec: landlock")),
        "{:#?}",
        kit.log()
    );

    // A plugin-world host call through the component host's code:
    // `ui.notify` reaches the UI queue attributed to the plugin.
    let r = host_call(
        &mut kit,
        "ui.notify",
        &("Title".to_owned(), "Body".to_owned(), 1u32).to_bytes(),
    );
    assert_eq!(r, [0], "result ok");
    // Recorded before `act` took the requests: look in the log of uses.
    assert!(kit.capability_uses().iter().any(|(c, _)| c == "ui.notify"));
    // Without the capability: denied by the same check as a component.
    let r = host_call(
        &mut kit,
        "clipboard.write-text",
        &("x".to_owned(),).to_bytes(),
    );
    assert_eq!(r[0], 1, "an error");
    // Storage, its own directory.
    let r = host_call(
        &mut kit,
        "storage.set",
        &("k".to_owned(), b"v".to_vec()).to_bytes(),
    );
    assert_eq!(r, [0]);
    let r = host_call(&mut kit, "storage.get", &("k".to_owned(),).to_bytes());
    assert_eq!(
        Result::<Option<Vec<u8>>, hermitty_plugin_rpc::api::WitError>::from_bytes(&r),
        Ok(Ok(Some(b"v".to_vec())))
    );
    // Secrets go to the keychain under the plugin's namespace.
    let r = host_call(
        &mut kit,
        "secrets.set",
        &("token".to_owned(), "s3cret".to_owned()).to_bytes(),
    );
    assert_eq!(r, [0]);
    assert!(
        kit.fake
            .secrets
            .0
            .lock()
            .unwrap()
            .keys()
            .any(|(svc, name)| { svc.ends_with(&format!(".plugin.{ID}")) && name == "token" })
    );
    // Terminal: the panes the core publishes.
    let r = host_call(&mut kit, "terminal.list-panes", &[]);
    assert!(r.len() > 3 && r[0] == 0, "{r:?}");

    // Brokered file read inside the grant, refusal outside it.
    assert_eq!(
        act(&mut kit, "fs-open", Some("read:~/notes/a.txt")),
        "ok:hello"
    );
    assert_eq!(
        act(&mut kit, "fs-open", Some("read:~/secret.txt")),
        "wit:denied: needs fs.read"
    );
    // The plugin itself cannot read it (Landlock).
    let secret = root.join("home/secret.txt");
    assert_eq!(
        act(
            &mut kit,
            "probe",
            Some(&format!("read:{}", secret.display()))
        ),
        "err:PermissionDenied"
    );
    // `process.spawn` of an allowed program with its argument rules.
    assert_eq!(
        act(&mut kit, "process", Some("ssh-keygen|-l|-f|~/notes/a.txt")),
        "ok:Some(0):keygen -l -f ~/notes/a.txt"
    );
    assert!(act(&mut kit, "process", Some("ssh-keygen|-D|/x.so")).starts_with("wit:invalid"));
    assert_eq!(
        act(&mut kit, "process", Some("ssh|-V")),
        "wit:denied: needs process.spawn"
    );

    // Capability log: the same log the component calls write.
    let uses = kit.capability_uses();
    assert!(
        uses.iter()
            .any(|(c, t)| c == "fs.read" && t.ends_with("a.txt"))
    );
    assert!(
        uses.iter()
            .any(|(c, t)| c == "process.spawn" && t == "ssh-keygen")
    );
    assert!(uses.iter().any(|(c, t)| c == "secrets" && t == "token"));

    // Events: subscribed through the host call, delivered as `on-events`
    // batches with the same queue.
    let kinds_panes = 0b0000_0001u8;
    let mut args = vec![kinds_panes];
    args.extend(Option::<Vec<u64>>::None.to_bytes());
    assert_eq!(host_call(&mut kit, "events.subscribe", &args), [0]);
    kit.core_event(CoreEvent::PaneClosed(PaneId(1)));
    kit.wait_for("on-events", |k| {
        k.log().iter().any(|l| l.contains("on-events 0101"))
    });
    // Timers fire into `on-timer`.
    let r = host_call(&mut kit, "timers.start", &(100u32, false).to_bytes());
    let timer = Result::<u64, hermitty_plugin_rpc::api::WitError>::from_bytes(&r)
        .unwrap()
        .unwrap();
    kit.wait_for("on-timer", |k| {
        k.log()
            .iter()
            .any(|l| l.contains(&format!("on-timer {timer}")))
    });

    // A crash: the banner, the process gone, the next action restarts it.
    kit.take_requests();
    kit.start_action("exit", None, Invocation::default());
    kit.wait_for("the failure", |k| {
        matches!(k.state(), Some(PluginState::Failed(_)))
    });
    let banner = kit.wait_request("the banner", |r| match r {
        PluginRequest::Problem { plugin, message } if plugin == ID => Some(message.clone()),
        _ => None,
    });
    assert!(banner.contains("helper process stopped"), "{banner}");
    wait_until("the old process to go", || {
        processes_under(&root).is_empty()
    });
    let pid2: u32 = act(&mut kit, "pid", None)
        .strip_prefix("ok:")
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(pid, pid2);
    assert_eq!(kit.state(), Some(PluginState::Active));

    // Disable live: the process stops, the stubs go.
    kit.set_enabled(false);
    assert_eq!(kit.state(), Some(PluginState::Disabled));
    wait_until("the process to stop", || processes_under(&root).is_empty());
    assert!(
        !kit.contributions()
            .palette
            .iter()
            .any(|e| e.action.id().starts_with(ID))
    );
    // Enable again: available, idle until the next activation event.
    kit.set_enabled(true);
    assert_eq!(kit.state(), Some(PluginState::Idle));
    assert!(processes_under(&root).is_empty());
}

#[test]
fn askpass_goes_to_the_program_not_the_plugin() {
    let mut kit = start(&["process.spawn:ssh-keygen", "fs.read:~/k"], &[]);
    std::fs::write(kit.root().join("home/k"), "key").unwrap();
    // A fake ssh-keygen asking for a passphrase through the forced askpass
    // helper, reporting only its length (the plugin sees stdout).
    fake_program(
        &kit,
        "ssh-keygen",
        r#"pw=$("$SSH_ASKPASS" "Enter passphrase for key:") || { echo cancelled; exit 1; }
echo "len=${#pw} force=$SSH_ASKPASS_REQUIRE""#,
    );
    kit.take_requests();
    kit.start_action(
        "process",
        Some("ssh-keygen|-l|-f|~/k"),
        Invocation::default(),
    );
    let (prompt, label) = kit.wait_request("the askpass prompt", |r| match r {
        PluginRequest::TextPrompt {
            plugin,
            prompt,
            label,
            secret: true,
            ..
        } if plugin == ID => Some((*prompt, label.clone())),
        _ => None,
    });
    assert!(label.starts_with("ssh-keygen: Enter passphrase"), "{label}");
    kit.ui_event(UiEvent::Text(prompt, "hunter2".into()));
    let report = kit
        .take_requests()
        .into_iter()
        .find_map(|r| match r {
            PluginRequest::Problem { plugin, message } if plugin == ID => Some(message),
            _ => None,
        })
        .unwrap();
    assert_eq!(report, "process: ok:Some(0):len=7 force=force");
    // The answer reached the program, not the plugin: not in its log, not
    // in anything the host sent.
    assert!(!kit.log().iter().any(|l| l.contains("hunter2")));
    assert!(
        kit.log()
            .iter()
            .any(|l| l.contains("askpass: ssh-keygen asked for text; answered"))
    );
    // The endpoint is gone after the run.
    let run = kit.root().join("run");
    let left: Vec<_> = std::fs::read_dir(&run)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");

    // Cancelling: the program gets no answer.
    kit.take_requests();
    kit.start_action(
        "process",
        Some("ssh-keygen|-l|-f|~/k"),
        Invocation::default(),
    );
    let second = kit.wait_request("the second prompt", |r| match r {
        PluginRequest::TextPrompt { plugin, prompt, .. } if plugin == ID => Some(*prompt),
        _ => None,
    });
    assert_ne!(second, prompt);
    kit.ui_event(UiEvent::Cancelled(second));
    let report = kit
        .take_requests()
        .into_iter()
        .find_map(|r| match r {
            PluginRequest::Problem { plugin, message } if plugin == ID => Some(message),
            _ => None,
        })
        .unwrap();
    assert_eq!(report, "process: ok:Some(1):cancelled");
}
