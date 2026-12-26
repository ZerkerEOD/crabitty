//! A native service plugin driven like a component (spec 8, 14.4, 14.7):
//! the real host thread activates it on an action, the real supervisor
//! starts it through the real `sandbox-exec` launcher (Landlock and
//! seccomp on Linux, the system sandbox on macOS), its host calls run
//! through the component host's
//! implementation, its `fs` and `process` calls through the broker
//! against the same grants, and the crash policy, restart and live disable
//! are the host's. The plugin is `plugin-rpc-test-service`, which reports
//! each action's outcome as the action's error text (shown as a banner).
//!
//! Every directory is inside the harness root (`home/`, `bin/`, `run/`);
//! nothing touches the user's home, runtime directory or keychain.
//! Needs the workspace binaries (`just test` builds them first).

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crabitty_core::layout::PaneId;
use crabitty_core::plugins::{CoreEvent, Invocation, PluginRequest, PluginState, UiEvent};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_rpc::value::Value;
use crabitty_plugin_testkit::{FakePanes, Testkit};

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
    manifest_of(ID, capabilities, activation)
}

fn manifest_of(id: &str, capabilities: &[&str], activation: &[&str]) -> String {
    let caps: Vec<String> = capabilities.iter().map(|c| format!("{c:?}")).collect();
    let act: Vec<String> = activation.iter().map(|c| format!("{c:?}")).collect();
    let mut m = format!(
        r#"manifest = 1
id = "{id}"
name = "Service Probe"
version = "1.0.0"
api = "1.0.0-draft.1"
kind = "service"
activation = [{}]
capabilities = [{}]

[entry]
linux = "bin/svc"
windows = "bin/svc.exe"
macos = "bin/svc"
"#,
        act.join(", "),
        caps.join(", ")
    );
    for (name, arg) in [
        ("call", "required"),
        ("fs-open", "required"),
        ("process", "required"),
        ("probe", "required"),
        ("busy", "required"),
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
    // The manifest's titles are the names.
    let prefix = format!("{name} did not run: ");
    let id = kit.id().to_owned();
    kit.take_requests()
        .into_iter()
        .rev()
        .find_map(|r| match r {
            PluginRequest::Refused { plugin, message } if plugin == id => {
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

/// Process ids of running processes whose executable is under `root`
/// (macOS: as `ps` names each process's program, with the full path).
#[cfg(target_os = "macos")]
fn processes_under(root: &Path) -> Vec<u32> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let out = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,comm="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (pid, comm) = l.trim().split_once(' ')?;
            Path::new(comm.trim())
                .starts_with(&root)
                .then(|| pid.parse().ok())?
        })
        .collect()
}

/// Process ids of running processes whose executable is under `root`.
#[cfg(target_os = "linux")]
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
    // The launcher's report comes through its standard error, which the
    // host reads on a thread of its own: it can reach the log after the
    // plugin's first answer.
    kit.wait_for("the launcher's sandbox report", |k| {
        k.log().iter().any(|l| {
            l.contains(if cfg!(target_os = "macos") {
                "sandbox-exec: seatbelt applied"
            } else {
                "sandbox-exec: landlock"
            })
        })
    });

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
        Result::<Option<Vec<u8>>, crabitty_plugin_rpc::api::WitError>::from_bytes(&r),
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
    // The plugin itself cannot read it (Landlock; the macOS sandbox).
    let secret = root.join("home/secret.txt");
    assert_eq!(
        act(
            &mut kit,
            "probe",
            Some(&format!("read:{}", secret.display()))
        ),
        "err:PermissionDenied"
    );
    // `process.spawn` of an allowed program with its argument rules; the
    // checked path argument reaches the program with `~` expanded.
    assert_eq!(
        act(&mut kit, "process", Some("ssh-keygen|-l|-f|~/notes/a.txt")),
        format!(
            "ok:Some(0):keygen -l -f {}",
            std::fs::canonicalize(root.join("home"))
                .unwrap()
                .join("notes/a.txt")
                .display()
        )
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
    let timer = Result::<u64, crabitty_plugin_rpc::api::WitError>::from_bytes(&r)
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
            PluginRequest::Refused { plugin, message } if plugin == ID => Some(message),
            _ => None,
        })
        .unwrap();
    assert_eq!(report, "process did not run: ok:Some(0):len=7 force=force");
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
            PluginRequest::Refused { plugin, message } if plugin == ID => Some(message),
            _ => None,
        })
        .unwrap();
    assert_eq!(report, "process did not run: ok:Some(1):cancelled");
}

/// `secrets` in a real keychain (the Secret Service client against a fake
/// service on a private bus): each plugin's entries live under its own
/// service, so one plugin never reads another's. Linux: the Secret
/// Service is Linux's keychain.
#[cfg(target_os = "linux")]
#[test]
fn secrets_are_namespaced_per_plugin_in_the_keychain() {
    use crabitty_keychain::fake::{Fake, PrivateBus};
    use crabitty_keychain::secret_service::SecretService;
    use crabitty_plugin_host::seams::KeychainSecrets;
    use std::sync::Arc;
    type R<T> = Result<T, crabitty_plugin_rpc::api::WitError>;

    let dir = std::env::temp_dir().join(format!("svc-kc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let bus = PrivateBus::start(&dir).unwrap();
    let fake = Fake::start(&bus.address, Vec::new()).unwrap();
    let store = || -> Arc<dyn crabitty_plugin_host::seams::SecretStore> {
        Arc::new(KeychainSecrets(Box::new(SecretService::at(&bus.address))))
    };
    let kit = |id: &str| {
        Testkit::load_service(bin("plugin-rpc-test-service"))
            .manifest(manifest_of(id, &["secrets"], &[]))
            .trust(TrustLevel::Bundled)
            .grant_all()
            .secrets(store())
            .start()
            .unwrap()
    };
    let mut a = kit("dev.example.svc");
    let mut b = kit("dev.example.other");
    let set = |k: &mut Testkit, v: &str| {
        let r = host_call(
            k,
            "secrets.set",
            &("token".to_owned(), v.to_owned()).to_bytes(),
        );
        assert_eq!(R::<()>::from_bytes(&r), Ok(Ok(())));
    };
    let get = |k: &mut Testkit| {
        let r = host_call(k, "secrets.get", &("token".to_owned(),).to_bytes());
        R::<Option<String>>::from_bytes(&r).unwrap()
    };
    set(&mut a, "a-secret");
    assert_eq!(get(&mut b), Ok(None));
    set(&mut b, "b-secret");
    assert_eq!(get(&mut a), Ok(Some("a-secret".into())));
    assert_eq!(get(&mut b), Ok(Some("b-secret".into())));
    let services: Vec<String> = fake
        .items()
        .iter()
        .filter_map(|i| i.attributes.get("service").cloned())
        .collect();
    assert_eq!(services.len(), 2);
    assert!(
        services
            .iter()
            .any(|s| s.ends_with(".plugin.dev.example.svc"))
    );
    assert!(
        services
            .iter()
            .any(|s| s.ends_with(".plugin.dev.example.other"))
    );
    drop(a);
    drop(b);
    drop(fake);
    drop(bus);
    let _ = std::fs::remove_dir_all(&dir);
}

/// With no keychain running, `secrets` is a clear refusal and nothing is
/// written anywhere else (Linux's Secret Service).
#[cfg(target_os = "linux")]
#[test]
fn secrets_without_a_keychain_are_refused() {
    use crabitty_keychain::secret_service::SecretService;
    use crabitty_plugin_host::seams::KeychainSecrets;
    use std::sync::Arc;
    let mut kit = Testkit::load_service(bin("plugin-rpc-test-service"))
        .manifest(manifest(&["secrets"], &[]))
        .trust(TrustLevel::Bundled)
        .grant_all()
        .secrets(Arc::new(KeychainSecrets(Box::new(SecretService::at(
            "unix:path=/nonexistent/bus",
        )))))
        .start()
        .unwrap();
    let r = host_call(
        &mut kit,
        "secrets.set",
        &("token".to_owned(), "v".to_owned()).to_bytes(),
    );
    match Result::<(), crabitty_plugin_rpc::api::WitError>::from_bytes(&r).unwrap() {
        Err(crabitty_plugin_rpc::api::WitError::Unsupported(m)) => {
            assert!(m.contains("no keychain is available"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    // Nothing landed in the plugin's storage or anywhere under the root.
    let root = kit.root().to_path_buf();
    let found = walk(&root)
        .into_iter()
        .any(|p| std::fs::read(&p).is_ok_and(|b| b == b"v"));
    assert!(!found);
}

#[cfg(target_os = "linux")]
fn walk(p: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}

/// Broken, a service's `ui2.set-status-icon` would not reach the segment
/// the core receives (icon and short text), an icon index the host does
/// not know would be taken as some icon instead of refused, or `none`
/// would not take the icon away.
#[test]
fn a_service_names_an_icon_for_its_status_item() {
    use crabitty_core::plugins::StatusIcon;
    use crabitty_plugin_rpc::status as rs;
    let mut text = manifest(&["ui.status"], &[]);
    text.push_str("\n[[status]]\nid = \"state\"\ntitle = \"State\"\n");
    let mut kit = Testkit::load_service(bin("plugin-rpc-test-service"))
        .manifest(text)
        .trust(TrustLevel::Bundled)
        .grant_all()
        .start()
        .unwrap();
    // `ui.set-status("state", none, some({text "on", none, none, normal}))`.
    let mut status = ("state".to_owned(), None::<u64>).to_bytes();
    status.push(1);
    status.extend("on".to_owned().to_bytes());
    status.extend([0, 0, 0]);
    assert_eq!(host_call(&mut kit, "ui.set-status", &status), [0]);
    let icon: rs::SetStatusIconArgs = (
        "state".into(),
        None,
        Some(rs::StatusIcon::Robot),
        Some("15".into()),
    );
    assert_eq!(
        host_call(&mut kit, rs::names::SET_STATUS_ICON, &icon.to_bytes()),
        [0]
    );
    let look = |k: &Testkit| {
        k.contributions()
            .status
            .iter()
            .find(|s| s.plugin == ID)
            .map(|s| (s.text.clone(), s.icon, s.short.clone()))
    };
    kit.wait_for("the icon", |k| {
        look(&*k) == Some(("on".into(), Some(StatusIcon::Robot), Some("15".into())))
    });
    // Index 11 is past the list: the call is refused, the choice stays.
    let unknown = format!(
        "{}|{}",
        rs::names::SET_STATUS_ICON,
        hex(&[5, b's', b't', b'a', b't', b'e', 0, 1, 11, 0])
    );
    let out = act(&mut kit, "call", Some(&unknown));
    assert!(out.starts_with("failed:ui2.set-status-icon"), "{out}");
    assert_eq!(
        look(&kit),
        Some(("on".into(), Some(StatusIcon::Robot), Some("15".into())))
    );
    let none: rs::SetStatusIconArgs = ("state".into(), None, None, None);
    assert_eq!(
        host_call(&mut kit, rs::names::SET_STATUS_ICON, &none.to_bytes()),
        [0]
    );
    kit.wait_for("the icon to go", |k| {
        look(&*k) == Some(("on".into(), None, None))
    });
}

/// Broken, a service that comes with the terminal could not open its own
/// program in a pane (or would have to know its path), the same plugin
/// from elsewhere could, the icon `branch` would not reach the segment, or
/// a pane without a known folder would read as one in no repository.
#[test]
fn a_service_reaches_the_calls_of_api_1_8() {
    use crabitty_core::plugins::StatusIcon;
    use crabitty_plugin_rpc::api::WitError;
    use crabitty_plugin_rpc::hosts::Placement;
    use crabitty_plugin_rpc::own as ro;
    let caps = [
        "ui.status",
        "pane.open:svc",
        "process.spawn:git",
        "terminal.info",
    ];
    let mut text = manifest(&caps, &[]);
    text.push_str("\n[[status]]\nid = \"state\"\ntitle = \"State\"\n");
    let start = |trust: TrustLevel| {
        Testkit::load_service(bin("plugin-rpc-test-service"))
            .manifest(text.clone())
            .trust(trust)
            .grant_all()
            .pane(FakePanes::pane(1, "shell"), &[])
            .start()
            .unwrap()
    };
    let open: ro::OpenOwnProgramArgs = (vec!["screen".into()], None, Placement::NewTab, None);
    let call = format!("{}|{}", ro::names::OPEN_OWN_PROGRAM, hex(&open.to_bytes()));

    let mut kit = start(TrustLevel::Bundled);
    kit.start_action("call", Some(&call), Invocation::default());
    let (token, argv, own) = kit.wait_request("an open request", |r| match r {
        PluginRequest::OpenPane {
            token, argv, own, ..
        } => Some((*token, argv.clone().unwrap(), *own)),
        _ => None,
    });
    assert!(own);
    assert_eq!(argv[1..], ["screen"]);
    let program = Path::new(&argv[0]);
    assert!(program.is_absolute() && program.ends_with("bin/svc"));
    assert!(program.is_file(), "{}", program.display());
    crabitty_core::plugins::PluginBridge::pane_opened(kit.host(), ID, token, Ok(PaneId(7)));
    kit.wait_idle();

    // The pane's folder is not known to this window: no answer about a
    // repository, and not "in none".
    let r = host_call(&mut kit, ro::names::PANE_STATE, &(1u64,).to_bytes());
    assert!(matches!(
        ro::PaneStateResult::from_bytes(&r),
        Ok(Err(WitError::Unsupported(_)))
    ));
    let r = host_call(&mut kit, ro::names::PANE_STATE, &(99u64,).to_bytes());
    assert_eq!(ro::PaneStateResult::from_bytes(&r), Ok(Err(WitError::Gone)));

    let mut status = ("state".to_owned(), None::<u64>).to_bytes();
    status.push(1);
    status.extend("main".to_owned().to_bytes());
    status.extend([0, 0, 0]);
    assert_eq!(host_call(&mut kit, "ui.set-status", &status), [0]);
    let icon: ro::SetStatusIconArgs = (
        "state".into(),
        None,
        Some(ro::StatusIcon::Branch),
        Some("main".into()),
    );
    assert_eq!(
        host_call(&mut kit, ro::names::SET_STATUS_ICON, &icon.to_bytes()),
        [0]
    );
    kit.wait_for("the branch icon", |k| {
        k.contributions()
            .status
            .iter()
            .any(|s| s.plugin == ID && s.icon == Some(StatusIcon::Branch))
    });

    let mut kit = start(TrustLevel::Trusted);
    let r = host_call(&mut kit, ro::names::OPEN_OWN_PROGRAM, &open.to_bytes());
    assert!(matches!(
        ro::OpenOwnProgramResult::from_bytes(&r),
        Ok(Err(WitError::Denied(_)))
    ));
}

/// A link with a registered scheme reaches a service's `links.on-uri`.
#[test]
fn uri_links_reach_a_service() {
    let mut kit = start(&[], &["onUri:plugtest"]);
    assert_eq!(kit.contributions().uri_schemes, ["plugtest"]);
    assert!(processes_under(kit.root()).is_empty());
    kit.core_event(CoreEvent::UriOpened("plugtest://web1/x".into()));
    kit.wait_for("on-uri", |k| {
        k.log()
            .iter()
            .any(|l| l.contains("on-uri plugtest://web1/x"))
    });
}

/// A handler that runs for 5.5 s without touching the channel misses no
/// ping (WIRE.md 3.2): the RPC client's reader thread answers them, so the
/// host does not kill the service (pings every 5 s, 2 s deadline).
#[test]
fn a_long_handler_still_answers_pings() {
    let mut kit = start(&[], &[]);
    let pid = act(&mut kit, "pid", None);
    let t = Instant::now();
    kit.start_action("busy", Some("5500"), Invocation::default());
    kit.wait_for("the busy handler's result", |k| {
        k.log().iter().any(|l| l.contains("busy failed: busy done"))
    });
    assert!(t.elapsed() >= Duration::from_millis(5500));
    assert_eq!(kit.state(), Some(PluginState::Active));
    assert_eq!(act(&mut kit, "pid", None), pid, "the same process");
    assert!(
        !kit.log()
            .iter()
            .any(|l| l.contains("did not answer a ping")),
        "{:#?}",
        kit.log()
    );
}
