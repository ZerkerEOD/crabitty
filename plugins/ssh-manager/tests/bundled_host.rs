//! The SSH manager as a bundled service plugin in the real plugin host
//! (`docs/specs/plugins.md` 8.6, 12.1, 12.3): the test kit's
//! `load_service` installs the workspace's `ssh-manager` binary with the
//! shipped manifest at trust level Bundled, the host activates it in its
//! band through the real `sandbox-exec` launcher (Landlock and seccomp on
//! Linux, the system sandbox on macOS),
//! and every call goes through the host: UI, profiles, palette and settings
//! through the component host's implementations, `fs` and `process`
//! through the broker running the system's OpenSSH. No stand-in answers any
//! call.
//!
//! Everything lives in a fixture tree with its own `home/`; ssh is always
//! given the fixture's configuration with `-F` (the `ssh_config_file`
//! setting), and that configuration names a fixture `UserKnownHostsFile`
//! and identity, so nothing reads the user's `~/.ssh`. The second test
//! starts an unprivileged `sshd` on 127.0.0.1 with throwaway keys when the
//! system's `sshd` can run that way, else says so and returns.
//!
//! Needs the workspace binaries (`just test` builds them first).

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crabitty_core::plugins::{
    PanelContent, PanelModel, PluginBridge, PluginRequest, PluginState, UiEvent,
};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_testkit::Testkit;

const MANIFEST: &str = include_str!("../plugin.toml");

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = canonical_temp_dir().join(format!("sshm-host-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["home/.ssh/config.d", "sshd", "kit"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Self { root }
    }

    fn path(&self, p: &str) -> PathBuf {
        self.root.join(p)
    }

    fn config_file(&self) -> String {
        self.path("home/.ssh/config").display().to_string()
    }

    /// The bundled plugin in the real host, every declared capability
    /// granted as the declaration grants a bundled plugin.
    fn start(&self) -> Testkit {
        if crabitty_plugin_testkit::default_tool().is_none() {
            panic!("the plugin tool is missing: build the workspace binaries first");
        }
        let mut kit = Testkit::load_service(env!("CARGO_BIN_EXE_ssh-manager"))
            .manifest(MANIFEST)
            .trust(TrustLevel::Bundled)
            .grant_all()
            .root(self.path("kit"))
            .home(self.path("home"))
            .program_dir("/usr/bin")
            .setting("ssh_config_file", &format!("\"{}\"", self.config_file()))
            .start()
            .expect("the host starts");
        kit.wait_for("activation in its band", |k| {
            k.state() == Some(PluginState::Active)
        });
        kit
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The newest model of `panel`.
fn panel(kit: &mut Testkit, panel: &str) -> PanelModel {
    let p = panel.to_owned();
    kit.wait_request(&format!("panel {panel}"), |r| match r {
        PluginRequest::ShowPanel(m) if m.panel == p => Some(()),
        _ => None,
    });
    kit.requests()
        .into_iter()
        .rev()
        .find_map(|r| match r {
            PluginRequest::ShowPanel(m) if m.panel == p => Some(m),
            _ => None,
        })
        .unwrap()
}

/// A profile id without the plugin's prefix.
fn short(id: &str) -> &str {
    id.rsplit(['/', ':']).next().unwrap_or(id)
}

fn text(m: &PanelModel) -> &str {
    match &m.content {
        PanelContent::Text(t) => t,
        other => panic!("not a text panel: {other:?}"),
    }
}

fn row(r: &str, action: &str) -> UiEvent {
    UiEvent::Row {
        panel: "hosts".into(),
        row: r.into(),
        action: action.into(),
    }
}

fn button(panel: &str, b: &str) -> UiEvent {
    UiEvent::Button {
        panel: panel.into(),
        button: b.into(),
    }
}

/// Runs an action and waits for a new model of `p` (dropping older ones).
fn act_then_panel(kit: &mut Testkit, f: impl FnOnce(&mut Testkit), p: &str) -> PanelModel {
    kit.take_requests();
    f(kit);
    panel(kit, p)
}

#[test]
fn bundled_ssh_manager_lists_edits_and_asks_ssh_through_the_host() {
    let f = Fixture::new("main");
    let original = "# fixture\nHost web\n  HostName 10.0.0.5\n  Port 2200\n\nHost db old-db\n  HostName db.internal\n";
    std::fs::write(f.path("home/.ssh/config"), original).unwrap();
    std::fs::write(f.path("home/.ssh/id_ed25519"), "PRIVATE KEY, never read").unwrap();
    let mut kit = f.start();

    // Sandboxed by the real launcher.
    let report = if cfg!(target_os = "macos") {
        "sandbox-exec: seatbelt applied"
    } else {
        "sandbox-exec: landlock"
    };
    kit.wait_for("the launcher's report", |k| {
        k.log().iter().any(|l| l.contains(report))
    });
    let line = kit.log().into_iter().find(|l| l.contains(report)).unwrap();
    assert!(
        cfg!(target_os = "macos") || (line.contains("enforced") && !line.contains("not enforced")),
        "{line}"
    );

    // Profiles and palette entries reach the host's contributions.
    kit.wait_for("profiles", |k| k.contributions().profiles.len() == 3);
    let c = kit.contributions();
    let names: Vec<&str> = c.profiles.iter().map(|p| short(&p.id)).collect();
    assert_eq!(names, ["web", "db", "old-db"], "{:#?}", c.profiles);
    assert_eq!(c.profiles[0].argv, ["ssh", "--", "web"]);
    assert!(
        c.palette
            .iter()
            .any(|e| e.action.to_string().contains("connect:web")),
        "{:#?}",
        c.palette
    );
    kit.wait_for("the status segment", |k| {
        k.contributions()
            .status
            .iter()
            .any(|s| s.item == "summary" && s.text.starts_with("SSH"))
    });

    // The host list from the fixture configuration.
    let hosts = act_then_panel(
        &mut kit,
        |k| {
            k.run_action("hosts", None);
        },
        "hosts",
    );
    let PanelContent::List { rows, .. } = &hosts.content else {
        panic!("a list: {hosts:?}")
    };
    assert!(
        rows.iter().any(|r| r.id == "web"
            && r.detail
                .as_deref()
                .unwrap_or("")
                .contains("10.0.0.5, port 2200")),
        "{rows:#?}"
    );

    // `ssh -G` through the broker.
    let eff = act_then_panel(
        &mut kit,
        |k| {
            k.ui_event(row("web", "effective"));
        },
        "report",
    );
    assert_eq!(eff.title, "web");
    assert!(text(&eff).contains("hostname 10.0.0.5"), "{}", text(&eff));
    assert!(text(&eff).contains("port 2200"), "{}", text(&eff));
    // The test kit gives brokered programs no agent socket: whatever agent
    // the test process has never reaches ssh.
    if let Some(sock) = std::env::var_os("SSH_AUTH_SOCK") {
        let sock = sock.to_string_lossy().into_owned();
        assert!(
            !sock.is_empty() && !text(&eff).contains(&sock),
            "{}",
            text(&eff)
        );
    }

    // Add a host: form, review, apply.
    let _form = act_then_panel(
        &mut kit,
        |k| {
            k.ui_event(button("hosts", "add"));
        },
        "edit",
    );
    let review = act_then_panel(
        &mut kit,
        |k| {
            k.ui_event(UiEvent::Submitted {
                panel: "edit".into(),
                button: "save".into(),
                values: [
                    ("alias", "added"),
                    ("hostname", "192.0.2.9"),
                    ("user", "me"),
                    ("identities_only", "true"),
                ]
                .map(|(a, b)| (a.to_owned(), b.to_owned()))
                .to_vec(),
            });
        },
        "diff",
    );
    assert!(text(&review).contains("+Host added"), "{}", text(&review));
    let saved = act_then_panel(
        &mut kit,
        |k| {
            k.ui_event(button("diff", "apply"));
        },
        "diff",
    );
    assert_eq!(saved.title, "Saved", "{}", text(&saved));
    assert!(
        text(&saved).contains("hostname: was added, now 192.0.2.9"),
        "{}",
        text(&saved)
    );
    let managed = std::fs::read_to_string(f.path(&format!(
        "home/.ssh/config.d/{}.conf",
        crabitty_brand::DIR_NAME
    )))
    .unwrap();
    assert!(
        managed.contains("Host added\n    HostName 192.0.2.9\n"),
        "{managed}"
    );
    let main = std::fs::read_to_string(f.path("home/.ssh/config")).unwrap();
    assert!(main.starts_with(&format!(
        "# fixture\nInclude ~/.ssh/config.d/{}.conf\n",
        crabitty_brand::DIR_NAME
    )));
    // Profiles follow the new host.
    kit.wait_for("the new profile", |k| {
        k.contributions()
            .profiles
            .iter()
            .any(|p| short(&p.id) == "added")
    });

    // A passphrase-protected key: the host tells the plugin askpass is
    // there (`process.has-askpass`), the real ssh-keygen asks through the
    // host's askpass helper (SSH_ASKPASS_REQUIRE=force, no terminal, no
    // DISPLAY), the test answers the host-drawn secret prompts, and the
    // passphrase never passes the plugin.
    let id = kit.id().to_owned();
    let form = act_then_panel(
        &mut kit,
        |k| {
            k.run_action("new-key", None);
        },
        "key",
    );
    assert!(format!("{form:?}").contains("passphrase"), "{form:?}");
    kit.take_requests();
    kit.host().ui_event(
        &id,
        UiEvent::Submitted {
            panel: "key".into(),
            button: "generate".into(),
            values: [
                ("type", "ed25519"),
                ("name", "fixture"),
                ("comment", "fixture key"),
                ("passphrase", "true"),
            ]
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .to_vec(),
        },
    );
    let pass = "fixture passphrase 1";
    let mut answered = std::collections::HashSet::new();
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let reqs = kit.requests();
        for r in &reqs {
            if let PluginRequest::TextPrompt {
                prompt,
                secret: true,
                ..
            } = r
                && answered.insert(*prompt)
            {
                kit.host()
                    .ui_event(&id, UiEvent::Text(*prompt, pass.into()));
            }
        }
        if reqs
            .iter()
            .any(|r| matches!(r, PluginRequest::ShowPanel(m) if m.panel == "report"))
        {
            break;
        }
        assert!(Instant::now() < end, "no key report; log: {:#?}", kit.log());
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("OBSERVED askpass prompts for a new key: {}", answered.len());
    assert!(!answered.is_empty(), "ssh-keygen asked through askpass");
    let key = f.path("home/.ssh/id_ed25519_fixture");
    assert!(key.is_file());
    let derive = |p: &str| {
        std::process::Command::new("/usr/bin/ssh-keygen")
            .args(["-y", "-P", p, "-f"])
            .arg(&key)
            .env_clear()
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(!derive(""), "the key is encrypted");
    assert!(derive(pass), "with the passphrase given through askpass");
    assert!(
        !kit.log().iter().any(|l| l.contains(pass)),
        "the passphrase is never logged"
    );

    // Every brokered operation is in the capability log; the private key
    // was never named.
    let uses = kit.capability_uses();
    assert!(
        uses.iter().any(|(c, t)| c == "process.spawn" && t == "ssh"),
        "{uses:#?}"
    );
    assert!(uses.iter().any(|(c, _)| c == "fs.write"), "{uses:#?}");
    assert!(
        !uses.iter().any(|(_, t)| t.ends_with("id_ed25519")),
        "{uses:#?}"
    );

    // Disabled live: its contributions go, its process ends.
    kit.set_enabled(false);
    kit.wait_for("disabled", |k| {
        k.state() == Some(PluginState::Disabled) && k.contributions().profiles.is_empty()
    });
    kit.set_enabled(true);
    kit.wait_for("active again", |k| k.state() == Some(PluginState::Active));
}

/// An unprivileged sshd on 127.0.0.1 with throwaway keys, if this system's
/// sshd runs that way.
struct Sshd {
    child: std::process::Child,
}

impl Sshd {
    fn start(dir: &Path, host_key: &str, port: u16) -> Result<Self, String> {
        let sshd = Path::new("/usr/bin/sshd");
        if !sshd.is_file() {
            return Err("/usr/bin/sshd is not installed".into());
        }
        let cfg = dir.join("sshd_config");
        std::fs::write(
            &cfg,
            format!(
                "ListenAddress 127.0.0.1:{port}\nHostKey {}\nAuthorizedKeysFile {}\nUsePAM no\nStrictModes no\nPidFile none\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nLogLevel ERROR\n",
                dir.join(host_key).display(),
                dir.join("authorized_keys").display()
            ),
        )
        .map_err(|e| e.to_string())?;
        let mut last = String::new();
        for _ in 0..5 {
            let child = std::process::Command::new(sshd)
                .arg("-f")
                .arg(&cfg)
                .args(["-D", "-e"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("sshd did not start: {e}"))?;
            let mut s = Self { child };
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) {
                if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                    return Ok(s);
                }
                if let Ok(Some(st)) = s.child.try_wait() {
                    last = format!("sshd exited: {st}");
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = s.child.kill();
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(last)
    }
}

impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn keygen(dir: &Path, name: &str) -> String {
    let st = std::process::Command::new("/usr/bin/ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", name, "-f"])
        .arg(dir.join(name))
        .env_clear()
        .stdin(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
    let out = std::process::Command::new("/usr/bin/ssh-keygen")
        .arg("-lf")
        .arg(dir.join(format!("{name}.pub")))
        .env_clear()
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_owned()
}

#[test]
fn bundled_ssh_manager_connects_and_handles_a_changed_host_key() {
    let f = Fixture::new("sshd");
    let dir = f.path("sshd");
    let fp_a = keygen(&dir, "host_a");
    let fp_b = keygen(&dir, "host_b");
    keygen(&dir, "user");
    std::fs::copy(dir.join("user.pub"), dir.join("authorized_keys")).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap()
        .port();
    let sshd = match Sshd::start(&dir, "host_a", port) {
        Ok(s) => s,
        Err(why) => {
            println!("SKIPPED (not verified here): an unprivileged sshd could not run: {why}");
            return;
        }
    };
    let user = String::from_utf8(
        std::process::Command::new("id")
            .arg("-un")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let known = f.path("home/.ssh/known_hosts");
    std::fs::write(
        f.path("home/.ssh/config"),
        format!(
            "Host local\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n",
            dir.join("user").display(),
            known.display()
        ),
    )
    .unwrap();
    let host_a_pub = std::fs::read_to_string(dir.join("host_a.pub")).unwrap();
    let key_a: Vec<&str> = host_a_pub.split_whitespace().take(2).collect();
    std::fs::write(
        &known,
        format!("# fixture\n[127.0.0.1]:{port} {} {}\n", key_a[0], key_a[1]),
    )
    .unwrap();
    let mut kit = f.start();

    // Connect: the plugin asks the host for an ssh pane
    // (`terminal3.open-ssh`) and the host builds its argv; without
    // command marks (none are switched on) the core spawns exactly that
    // program. The fixture's isolation options are added and a command
    // replaces the interactive shell.
    kit.take_requests();
    kit.run_action("connect", Some("local"));
    let argv = kit.wait_request("an open-pane request", |r| match r {
        PluginRequest::OpenSsh { launch, .. } => {
            assert_eq!(
                launch.marks,
                crabitty_core::remote_launch::RemoteMarks::Plain
            );
            Some(launch.plain_argv())
        }
        PluginRequest::OpenPane { argv: Some(a), .. } => Some(a.clone()),
        PluginRequest::OpenPane {
            profile: Some(p), ..
        } => Some(vec![format!("profile:{p}")]),
        _ => None,
    });
    let argv = if argv[0].starts_with("profile:") {
        kit.contributions()
            .profiles
            .iter()
            .find(|p| short(&argv[0]) == short(&p.id))
            .map(|p| p.argv.clone())
            .expect("the profile")
    } else {
        argv
    };
    assert_eq!(argv, ["ssh", "--", "local"]);
    let out = std::process::Command::new("/usr/bin/ssh")
        .args([
            "-F",
            &f.config_file(),
            "-o",
            "IdentityAgent=none",
            "-o",
            "BatchMode=yes",
        ])
        .args(&argv[1..])
        .arg("echo connected-through-the-host")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "connected-through-the-host",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The check through the broker: reachable.
    let r = act_then_panel(
        &mut kit,
        |k| {
            k.run_action("check", Some("local"));
        },
        "report",
    );
    assert_eq!(r.title, "local is reachable", "{}", text(&r));

    // The server's key changes.
    drop(sshd);
    let _sshd = match Sshd::start(&dir, "host_b", port) {
        Ok(s) => s,
        Err(why) => {
            println!("SKIPPED (not verified here): sshd could not restart on port {port}: {why}");
            return;
        }
    };
    let r = act_then_panel(
        &mut kit,
        |k| {
            k.run_action("check", Some("local"));
        },
        "report",
    );
    assert!(
        r.title.contains("key has changed"),
        "{}\n{}",
        r.title,
        text(&r)
    );
    assert!(
        text(&r).contains(&format!("Key the server sent: ED25519 {fp_b}")),
        "{}",
        text(&r)
    );
    assert!(
        text(&r).contains(&format!("Fingerprint recorded at line 2: {fp_a}")),
        "{}",
        text(&r)
    );
    assert_eq!(r.buttons[0].0, "forget");

    // Removal only after the confirmation, with ssh-keygen -R.
    kit.take_requests();
    kit.ui_event(button("report", "forget"));
    let (prompt, detail, destructive) = kit.wait_request("the confirmation", |r| match r {
        PluginRequest::Confirm {
            prompt, request, ..
        } => Some((*prompt, request.detail.clone(), request.destructive)),
        _ => None,
    });
    assert!(destructive && detail.contains(&fp_b), "{detail}");
    assert!(std::fs::read_to_string(&known).unwrap().contains(key_a[1]));
    let done = act_then_panel(
        &mut kit,
        |k| {
            k.ui_event(UiEvent::Confirmed(prompt, true));
        },
        "report",
    );
    assert_eq!(done.title, "Key removed", "{}", text(&done));
    let after = std::fs::read_to_string(&known).unwrap();
    assert!(!after.contains(key_a[1]), "{after}");
    assert!(after.contains("# fixture"));

    // Now the key is unknown: nothing is accepted.
    let r = act_then_panel(
        &mut kit,
        |k| {
            k.run_action("check", Some("local"));
        },
        "report",
    );
    assert!(r.title.contains("not known yet"), "{}", r.title);
    assert!(
        !std::fs::read_to_string(&known)
            .unwrap()
            .contains("[127.0.0.1]")
    );
}

/// The temporary folder as the system resolves it (the broker and the
/// sandbox compare resolved paths). macOS: `/tmp` (really `/private/tmp`),
/// not the per-user `TMPDIR` under `/var/folders`, whose length leaves no
/// room under macOS's 103-byte socket path limit for the sockets the
/// fixtures make (the askpass endpoint among them).
fn canonical_temp_dir() -> std::path::PathBuf {
    let t = if cfg!(target_os = "macos") {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    std::fs::canonicalize(&t).unwrap_or(t)
}
