//! The SSH manager end to end on Linux: the real supervisor starts the
//! real `sandbox-exec` launcher, which sandboxes and executes the plugin
//! binary, which speaks the protocol; its brokered calls go to the real
//! broker, which runs the system's `ssh` and `ssh-keygen` under the
//! broker's argument rules. The UI, profile and settings calls (not routed
//! to service plugins by the GUI yet) are answered by a recorder through
//! the supervisor's `HostCalls` seam, and `guest.on-ui` is sent the way
//! the host will send it.
//!
//! Everything lives in a fixture tree under the temporary directory with
//! its own `home/`. ssh reads its configuration from the passwd home
//! directory, not `$HOME`, so the plugin is configured with an absolute
//! `-F` file (the `ssh_config_file` setting) and the fixture's
//! configuration names every file ssh would otherwise take from the real
//! home (identity, known hosts); no agent is granted (the broker adds
//! `-o IdentityAgent=none`). The second test starts an unprivileged
//! `sshd` on 127.0.0.1 with throwaway keys, when the system's `sshd` can
//! run that way; otherwise it says so and returns.
//!
//! Needs the workspace binaries (`just test` builds them first).

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_plugin_api::{Capability, TrustLevel};
use crabitty_plugin_host::service::{
    HostCalls, LaunchPlan, SERVICE_MEMORY, ServiceContext, ServiceHandle, Timing, launch_with,
};
use crabitty_plugin_host::service_broker::{Broker, BrokerConfig, MemoryAudit};
use crabitty_plugin_rpc::api::{ActionContext, Activation, KeyValue, WitError};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::hosts::{Profile2, SshMarks, SshOpen};
use crabitty_plugin_rpc::value::{Reader, Value};
use crabitty_plugin_ssh_manager::ui::{Button, FormEvent, ListRow, Prompt, RowEvent, UiEvent};

const PLUGIN_ID: &str = "io.zerkersec.ssh-manager";

fn bin_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().and_then(Path::parent).unwrap().to_path_buf()
}

fn launcher() -> PathBuf {
    let p = bin_dir().join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
    assert!(
        p.is_file(),
        "{} is missing: build the workspace binaries first (`just test` does)",
        p.display()
    );
    p
}

fn managed_name() -> String {
    format!("{}.conf", crabitty_brand::DIR_NAME)
}

/// Records every call the plugin makes outside the broker and answers
/// it as the host will.
#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<(String, Vec<u8>)>>,
    next: Mutex<u64>,
    config_file: String,
}

impl HostCalls for Recorder {
    fn call(&self, _plugin: &str, name: &str, args: &[u8]) -> Option<Response> {
        self.calls
            .lock()
            .unwrap()
            .push((name.to_owned(), args.to_vec()));
        Some(Response::Returned(match name {
            "settings.get-all" => Ok::<Vec<KeyValue>, WitError>(vec![KeyValue {
                key: "ssh_config_file".into(),
                value: format!("\"{}\"", self.config_file),
            }])
            .to_bytes(),
            "ui.open-prompt" | "terminal.open" | "terminal3.open-ssh" => {
                let mut n = self.next.lock().unwrap();
                *n += 1;
                Ok::<u64, WitError>(*n).to_bytes()
            }
            "fs.list-dir" => return None,
            _ => Ok::<(), WitError>(()).to_bytes(),
        }))
    }
}

impl Recorder {
    fn last(&self, name: &str) -> Option<Vec<u8>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, a)| a.clone())
    }

    fn count(&self, name: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == name)
            .count()
    }

    /// The last text panel: (title, text, buttons).
    fn text(&self) -> (String, String, Vec<Button>) {
        let a = self.last("ui.show-text-panel").expect("a text panel");
        let mut r = Reader::new(&a);
        let _ = String::decode(&mut r).unwrap();
        let _ = Option::<u64>::decode(&mut r).unwrap();
        let title = String::decode(&mut r).unwrap();
        let text = String::decode(&mut r).unwrap();
        let buttons = Vec::<Button>::decode(&mut r).unwrap();
        (title, text, buttons)
    }

    fn rows(&self) -> Vec<ListRow> {
        let a = self.last("ui.show-list-panel").expect("a list panel");
        let mut r = Reader::new(&a);
        let _ = String::decode(&mut r).unwrap();
        let _ = Option::<u64>::decode(&mut r).unwrap();
        let _ = String::decode(&mut r).unwrap();
        Vec::<ListRow>::decode(&mut r).unwrap()
    }

    fn profiles(&self) -> Vec<Profile2> {
        let a = self.last("profiles2.set-profiles").expect("profiles");
        <(Vec<Profile2>,)>::from_bytes(&a).unwrap().0
    }

    fn prompt_id(&self) -> u64 {
        *self.next.lock().unwrap()
    }
}

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("sshm-e2e-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "home/.ssh/config.d",
            "plugin",
            "data",
            "app/data",
            "app/state",
            "app/cache",
            "app/config",
            "sshd",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let dst = root.join("plugin/ssh-manager");
        std::fs::copy(env!("CARGO_BIN_EXE_ssh-manager"), &dst).unwrap();
        Self { root }
    }

    fn path(&self, p: &str) -> PathBuf {
        self.root.join(p)
    }

    fn config_file(&self) -> String {
        self.path("home/.ssh/config").display().to_string()
    }

    fn granted() -> Vec<String> {
        [
            "fs.read:~/.ssh/config,~/.ssh/config.d/*,~/.ssh/known_hosts,~/.ssh/*.pub",
            "fs.write:~/.ssh/config.d/*,~/.ssh/config,~/.ssh/known_hosts,~/.ssh/known_hosts.old,~/.ssh/id_ed25519_*",
            "process.spawn:ssh,ssh-keygen,ssh-add",
            "pane.open:ssh",
            "profiles",
            "ui.panel",
            "ui.prompt",
            "ui.notify",
            "ui.status",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn start(&self, audit: Arc<MemoryAudit>) -> (ServiceHandle, Arc<Recorder>) {
        let granted = Self::granted();
        let caps = granted
            .iter()
            .map(|s| Capability::parse(s).unwrap())
            .collect();
        let layout = crabitty_plugin_package::store::Layout {
            data: self.path("app/data"),
            state: self.path("app/state"),
            cache: self.path("app/cache"),
            config: self.path("app/config"),
            bundled: None,
        };
        let mut cfg = BrokerConfig::new(PLUGIN_ID, TrustLevel::Bundled, caps, &layout, audit);
        cfg.home = self.path("home");
        cfg.program_dirs = vec![PathBuf::from("/usr/bin")];
        cfg.agent_socket = None;
        cfg.askpass = None;
        cfg.flatpak = false;
        let recorder = Arc::new(Recorder {
            config_file: self.config_file(),
            ..Recorder::default()
        });
        let ctx = ServiceContext {
            broker: Some(Arc::new(Broker::new(cfg))),
            host_calls: Some(recorder.clone()),
            timing: Timing {
                ping_interval: Duration::from_millis(500),
                ping_deadline: Duration::from_secs(2),
                shutdown_grace: Duration::from_secs(1),
                handshake: Duration::from_secs(5),
            },
            ..ServiceContext::default()
        };
        let plan = LaunchPlan {
            program: self.path("plugin/ssh-manager"),
            read_exec: vec![self.path("plugin")],
            read_write: vec![self.path("data")],
            memory: SERVICE_MEMORY,
            deny_network: true,
            plugin_id: PLUGIN_ID.into(),
            launcher: launcher(),
            require_strong_sandbox: true,
            lpac: false,
        };
        let h = launch_with(&plan, &granted, ctx).unwrap_or_else(|e| panic!("launch failed: {e}"));
        let info = Activation {
            reason: "onStartupFinished".into(),
            api_version: crabitty_plugin_api::API_VERSION.into(),
            host_version: "0.0.0".into(),
            granted,
            restored_state: None,
        };
        assert_eq!(h.activate(&info), Ok(Ok(())), "log: {}", h.log().tail(20));
        (h, recorder)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn on_ui(h: &ServiceHandle, ev: UiEvent) {
    match h.call("guest.on-ui", &(ev,).to_bytes(), Duration::from_secs(60)) {
        Ok(Response::Returned(_)) => {}
        other => panic!("on-ui: {other:?}; log: {}", h.log().tail(20)),
    }
}

fn action(h: &ServiceHandle, id: &str, arg: Option<&str>) -> Result<(), String> {
    match h.run_action(id, arg, ActionContext::default()) {
        Ok(r) => r,
        Err(e) => panic!("{id}: {e:?}; log: {}", h.log().tail(20)),
    }
}

fn row(action: &str, alias: &str) -> UiEvent {
    UiEvent::Row(RowEvent {
        panel: "hosts".into(),
        row: alias.into(),
        action: action.into(),
    })
}

#[test]
fn the_plugin_in_its_sandbox_reads_edits_and_asks_ssh() {
    let f = Fixture::new("main");
    let original = "# fixture\nHost web\n  HostName 10.0.0.5\n  Port 2200\n\nHost db old-db\n  HostName db.internal\n";
    std::fs::write(f.path("home/.ssh/config"), original).unwrap();
    std::fs::write(f.path("home/.ssh/id_ed25519"), "PRIVATE KEY, never read").unwrap();
    let audit = Arc::new(MemoryAudit::default());
    let (mut h, rec) = f.start(audit.clone());

    // The launcher sandboxed it (Landlock enforced, seccomp on).
    let t = Instant::now();
    let line = loop {
        if let Some(l) = h
            .log()
            .lines()
            .into_iter()
            .find(|l| l.contains("sandbox-exec: landlock"))
        {
            break l;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "no launcher report");
        std::thread::sleep(Duration::from_millis(10));
    };
    println!("OBSERVED {line}");
    assert!(
        line.contains("enforced") && !line.contains("not enforced"),
        "{line}"
    );
    assert!(line.contains("seccomp on"), "{line}");

    // Profiles: one per concrete alias, running the user's own ssh.
    let p = rec.profiles();
    let names: Vec<&str> = p.iter().map(|x| x.name.as_str()).collect();
    assert_eq!(names, ["web", "db", "old-db"]);
    assert_eq!(p[0].argv, ["ssh", "--", "web"]);

    // The host list.
    assert_eq!(action(&h, "hosts", None), Ok(()));
    let rows = rec.rows();
    assert!(
        rows.iter()
            .any(|r| r.id == "web" && r.detail.as_deref().unwrap().contains("10.0.0.5, port 2200"))
    );

    // ssh -G through the broker, inside the sandbox.
    on_ui(&h, row("effective", "web"));
    let (title, text, _) = rec.text();
    assert_eq!(title, "web");
    assert!(text.contains("hostname 10.0.0.5"), "{text}");
    assert!(text.contains("port 2200"), "{text}");
    // The broker withheld the agent: ssh was told to use none.
    assert!(text.contains("identityagent none"), "{text}");

    // Add a host: review, apply, written through the broker.
    on_ui(&h, UiEvent::Button("hosts".into(), "add".into()));
    on_ui(
        &h,
        UiEvent::Submitted(FormEvent {
            panel: "edit".into(),
            button: "save".into(),
            values: [
                ("alias", "added"),
                ("hostname", "192.0.2.9"),
                ("user", "me"),
                ("identities_only", "true"),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .to_vec(),
        }),
    );
    let (title, review, _) = rec.text();
    assert_eq!(title, "Review changes");
    assert!(review.contains("+Host added"), "{review}");
    on_ui(&h, UiEvent::Button("diff".into(), "apply".into()));
    let (title, report, buttons) = rec.text();
    assert_eq!(title, "Saved", "{report}");
    assert!(report.contains("settings ssh uses for added"), "{report}");
    // Before the write ssh's default for an unknown alias is the alias
    // itself; after it, the new block.
    assert!(
        report.contains("hostname: was added, now 192.0.2.9"),
        "{report}"
    );
    assert!(
        report.contains("identitiesonly: was no, now yes"),
        "{report}"
    );
    assert_eq!(buttons[0].id, "undo");
    let managed =
        std::fs::read_to_string(f.path(&format!("home/.ssh/config.d/{}", managed_name()))).unwrap();
    assert!(
        managed.contains("Host added\n    HostName 192.0.2.9\n    User me\n"),
        "{managed}"
    );
    let main = std::fs::read_to_string(f.path("home/.ssh/config")).unwrap();
    assert_eq!(
        main,
        format!(
            "# fixture\nInclude ~/.ssh/config.d/{}\n{}",
            managed_name(),
            &original["# fixture\n".len()..]
        )
    );
    // The backup is in the plugin's data directory (its sandbox cwd).
    let backups: Vec<_> = std::fs::read_dir(f.path("data/backups")).unwrap().collect();
    assert_eq!(backups.len(), 1);
    let b = backups[0].as_ref().unwrap().path();
    assert_eq!(std::fs::read_to_string(b).unwrap(), original);
    assert!(std::fs::read_to_string(f.path("data/hosts.meta")).is_ok());

    // A change underneath is refused.
    on_ui(&h, row("edit", "db"));
    on_ui(
        &h,
        UiEvent::Submitted(FormEvent {
            panel: "edit".into(),
            button: "save".into(),
            values: [("alias", "db"), ("hostname", "db2.internal")]
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .to_vec(),
        }),
    );
    let mut edited = std::fs::read_to_string(f.path("home/.ssh/config")).unwrap();
    edited.push_str("# hand edit while the review was open\n");
    std::fs::write(f.path("home/.ssh/config"), &edited).unwrap();
    on_ui(&h, UiEvent::Button("diff".into(), "apply".into()));
    let (title, text, _) = rec.text();
    assert_eq!(title, "Not saved", "{text}");
    assert_eq!(
        std::fs::read_to_string(f.path("home/.ssh/config")).unwrap(),
        edited
    );

    // The audit seam saw brokered reads, writes and spawns; nothing read
    // the private key.
    let entries = audit.entries();
    assert!(
        entries
            .iter()
            .any(|e| e.capability == "process.spawn" && e.target == "ssh" && e.allowed)
    );
    assert!(
        entries
            .iter()
            .any(|e| e.capability == "fs.write" && e.allowed)
    );
    assert!(!entries.iter().any(|e| e.target.ends_with("id_ed25519")));
    assert!(rec.count("ui.set-status") >= 1);

    let exit = h.shutdown().unwrap();
    assert_eq!(exit.code, Some(0), "{exit:?}; log: {}", h.log().tail(20));
}

/// An unprivileged sshd on 127.0.0.1 with throwaway keys, if this system's
/// sshd runs that way.
struct Sshd {
    child: std::process::Child,
    port: u16,
}

impl Sshd {
    fn start(f: &Fixture, host_key: &str) -> Result<Self, String> {
        let sshd = Path::new("/usr/bin/sshd");
        if !sshd.is_file() {
            return Err("/usr/bin/sshd is not installed".into());
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map_err(|e| e.to_string())?
            .port();
        let dir = f.path("sshd");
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
        let child = std::process::Command::new(sshd)
            .arg("-f")
            .arg(&cfg)
            .args(["-D", "-e"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(
                std::fs::File::create(dir.join(format!("{host_key}.log")))
                    .map_err(|e| e.to_string())?,
            )
            .spawn()
            .map_err(|e| format!("sshd did not start: {e}"))?;
        let mut s = Self { child, port };
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Ok(s);
            }
            if let Ok(Some(st)) = s.child.try_wait() {
                let log = std::fs::read_to_string(dir.join(format!("{host_key}.log")))
                    .unwrap_or_default();
                return Err(format!("sshd exited ({st}): {log}"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = s.child.kill();
        Err("sshd did not listen within 5 s".into())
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
fn connect_and_a_changed_host_key_against_a_local_sshd() {
    let f = Fixture::new("sshd");
    let dir = f.path("sshd");
    let fp_a = keygen(&dir, "host_a");
    let fp_b = keygen(&dir, "host_b");
    keygen(&dir, "user");
    std::fs::copy(dir.join("user.pub"), dir.join("authorized_keys")).unwrap();
    let sshd = match Sshd::start(&f, "host_a") {
        Ok(s) => s,
        Err(why) => {
            println!("SKIPPED (not verified here): an unprivileged sshd could not run: {why}");
            return;
        }
    };
    let port = sshd.port;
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

    let audit = Arc::new(MemoryAudit::default());
    let (mut h, rec) = f.start(audit);

    // Connect through the profile's argv, as the terminal spawns it (the
    // pane would run exactly this program; `-F` and the batch options are
    // the fixture's isolation from the real home, and a command replaces
    // the interactive shell).
    let profile = rec
        .profiles()
        .into_iter()
        .find(|p| p.name == "local")
        .unwrap();
    assert_eq!(profile.argv, ["ssh", "--", "local"]);
    let out = std::process::Command::new("/usr/bin/ssh")
        .args([
            "-F",
            &f.config_file(),
            "-o",
            "IdentityAgent=none",
            "-o",
            "BatchMode=yes",
        ])
        .args(&profile.argv[1..])
        .arg("echo connected-through-the-profile")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "connected-through-the-profile",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The plugin's check through the broker: reachable.
    assert_eq!(action(&h, "check", Some("local")), Ok(()));
    let (title, _, _) = rec.text();
    assert_eq!(title, "local is reachable");

    // The server's key changes.
    drop(sshd);
    let _sshd = match Sshd::start_on(&f, "host_b", port) {
        Ok(s) => s,
        Err(why) => {
            println!("SKIPPED (not verified here): sshd could not restart on port {port}: {why}");
            return;
        }
    };
    assert_eq!(action(&h, "check", Some("local")), Ok(()));
    let (title, report, buttons) = rec.text();
    assert!(title.contains("key has changed"), "{title}\n{report}");
    assert!(
        report.contains(&format!("Key the server sent: ED25519 {fp_b}")),
        "{report}"
    );
    assert!(
        report.contains(&format!("Fingerprint recorded at line 2: {fp_a}")),
        "{report}"
    );
    assert!(
        report.contains(&format!("{}, line 2", known.display())),
        "{report}"
    );
    assert_eq!(buttons[0].id, "forget");
    assert_eq!(rec.count("ui.notify"), 1);

    // Removal only after the confirmation, with ssh-keygen -R.
    on_ui(&h, UiEvent::Button("report".into(), "forget".into()));
    let (_, p) = <(Option<u64>, Prompt)>::from_bytes(&rec.last("ui.open-prompt").unwrap()).unwrap();
    let Prompt::Confirm(c) = p else {
        panic!("a confirmation")
    };
    assert!(c.destructive && c.detail.contains(&fp_b), "{c:?}");
    assert!(
        std::fs::read_to_string(&known).unwrap().contains(key_a[1]),
        "not removed yet"
    );
    on_ui(&h, UiEvent::Confirmed(rec.prompt_id(), true));
    let (title, text, _) = rec.text();
    assert_eq!(title, "Key removed", "{text}");
    let after = std::fs::read_to_string(&known).unwrap();
    assert!(!after.contains(key_a[1]), "{after}");
    assert!(after.contains("# fixture"));
    assert!(f.path("home/.ssh/known_hosts.old").is_file());

    // Now the key is unknown: the check says so and accepts nothing.
    assert_eq!(action(&h, "check", Some("local")), Ok(()));
    let (title, _, buttons) = rec.text();
    assert!(title.contains("not known yet"), "{title}");
    assert!(buttons.is_empty());
    assert!(
        !std::fs::read_to_string(&known)
            .unwrap()
            .contains("[127.0.0.1]")
    );

    let exit = h.shutdown().unwrap();
    assert_eq!(exit.code, Some(0), "{exit:?}");
}

/// The login shell `/etc/passwd` gives `user` (what sshd starts).
fn login_shell(user: &str) -> Option<String> {
    std::fs::read_to_string("/etc/passwd")
        .ok()?
        .lines()
        .find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.len() >= 7 && f[0] == user).then(|| f[6].to_owned())
        })
}

/// Broken, this shows a host whose Command marks are On connected
/// without them (no `ssh -G` asked, plain marks, or the target ssh named
/// not passed to the host), the published host list not written by the
/// plugin in its sandbox, or a marked login through a real sshd whose
/// prompt carries no mark.
///
/// Skips, saying why, when an unprivileged sshd cannot run here (as the
/// test above). Runs the connection but skips only the check of the
/// marks, saying why, when this account's login shell is not bash, zsh or
/// fish (any other shell gets a plain login by design) or when sshd could
/// not give the session a terminal.
#[test]
fn connect_with_command_marks_against_a_local_sshd() {
    let f = Fixture::new("marks");
    let dir = f.path("sshd");
    keygen(&dir, "host_a");
    keygen(&dir, "user");
    std::fs::copy(dir.join("user.pub"), dir.join("authorized_keys")).unwrap();
    let sshd = match Sshd::start(&f, "host_a") {
        Ok(s) => s,
        Err(why) => {
            println!("SKIPPED (not verified here): an unprivileged sshd could not run: {why}");
            return;
        }
    };
    let port = sshd.port;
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
        format!("[127.0.0.1]:{port} {} {}\n", key_a[0], key_a[1]),
    )
    .unwrap();
    // The person set Command marks to On for the host (kept in the
    // plugin's own data folder, its sandbox's working folder).
    std::fs::write(
        f.path("data/hosts.meta"),
        "ssh-manager-meta 1\nlocal\tmarks\ton\n",
    )
    .unwrap();

    let audit = Arc::new(MemoryAudit::default());
    let (mut h, rec) = f.start(audit);

    // The profile and Connect carry the marks and what ssh -G said.
    let target = format!("{user}@127.0.0.1:{port}");
    let profile = rec
        .profiles()
        .into_iter()
        .find(|p| p.name == "local")
        .unwrap();
    let ssh = profile.ssh.expect("the facts of the connection");
    assert_eq!(ssh.marks, SshMarks::Posix, "log: {}", h.log().tail(20));
    assert_eq!(ssh.target.as_deref(), Some(target.as_str()));
    assert_eq!(action(&h, "connect", Some("local")), Ok(()));
    let open = <(SshOpen,)>::from_bytes(&rec.last("terminal3.open-ssh").expect("open-ssh"))
        .unwrap()
        .0;
    assert_eq!(open.launch.alias, "local");
    assert_eq!(open.launch.marks, SshMarks::Posix);
    assert_eq!(open.launch.target.as_deref(), Some(target.as_str()));
    assert_eq!(open.launch.wsl_distro, None);

    // The host list of the history search, written in the sandbox.
    let list = std::fs::read_to_string(f.path("data/shared/search-hosts")).unwrap();
    assert!(
        list.starts_with(&format!(
            "{}-search-hosts 1\nlocal\t\t\t\t0\tlocal,127.0.0.1\t",
            crabitty_brand::DIR_NAME
        )),
        "{list:?}"
    );

    // What the terminal runs for such a pane: `ssh -t -- <alias>
    // <command>`. Here `-tt`, because this test's input is no terminal,
    // and `-F` and the batch options keep it away from the real home.
    let mut child = std::process::Command::new("/usr/bin/timeout")
        .args(["30", "/usr/bin/ssh", "-F", &f.config_file()])
        .args([
            "-o",
            "IdentityAgent=none",
            "-o",
            "BatchMode=yes",
            "-tt",
            "--",
        ])
        .arg("local")
        .arg(crabitty_core::remote_marks::posix_command())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"exit\n").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let shell = login_shell(&user).unwrap_or_default();
    let name = shell.rsplit('/').next().unwrap_or("").to_owned();
    if text.contains("PTY allocation request failed") {
        println!(
            "SKIPPED (not verified here): sshd could not give the session a terminal: {text:?}"
        );
    } else if matches!(name.as_str(), "bash" | "zsh" | "fish") {
        assert!(
            text.contains("\x1b]133;A"),
            "no prompt mark from {shell} (exit {:?}): {text:?}",
            out.status.code()
        );
    } else {
        println!(
            "SKIPPED (not verified here): the login shell of {user} is {shell:?}, which gets a plain login without command marks"
        );
    }
    drop(sshd);
    let exit = h.shutdown().unwrap();
    assert_eq!(exit.code, Some(0), "{exit:?}");
}

impl Sshd {
    /// Restarts on a known port (the client's known_hosts names it).
    fn start_on(f: &Fixture, host_key: &str, port: u16) -> Result<Self, String> {
        let dir = f.path("sshd");
        let cfg = dir.join("sshd_config");
        let text = std::fs::read_to_string(&cfg).map_err(|e| e.to_string())?;
        let text = text
            .lines()
            .map(|l| {
                if l.starts_with("HostKey ") {
                    format!("HostKey {}", dir.join(host_key).display())
                } else if l.starts_with("ListenAddress ") {
                    format!("ListenAddress 127.0.0.1:{port}")
                } else {
                    l.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&cfg, text + "\n").map_err(|e| e.to_string())?;
        let mut last = String::new();
        for _ in 0..5 {
            match Self::spawn_on(&cfg, port) {
                Ok(s) => return Ok(s),
                Err(e) => last = e,
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(last)
    }

    fn spawn_on(cfg: &Path, port: u16) -> Result<Self, String> {
        let child = std::process::Command::new("/usr/bin/sshd")
            .arg("-f")
            .arg(cfg)
            .args(["-D", "-e"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut s = Self { child, port };
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Ok(s);
            }
            if let Ok(Some(st)) = s.child.try_wait() {
                return Err(format!("sshd exited: {st}"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = s.child.kill();
        Err("sshd did not listen within 5 s".into())
    }
}
