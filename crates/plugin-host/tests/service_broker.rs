//! The broker without a plugin process (spec 8.3, 7.6, 14.4): the path
//! escape matrix (symbolic links, `..`, protected directories, special
//! files, a renaming thread racing the checks), denial of every brokered
//! capability including the grant table's "never" cells, the audit seam,
//! and brokered processes (environment, agent, timeout, output cap).
//! Fixture directories only; the user's files are never touched.

#![cfg(unix)]

use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crabitty_plugin_api::{Capability, TrustLevel};
use crabitty_plugin_host::service_broker::{
    Broker, BrokerConfig, CapabilityAudit, CapabilityUse, LogAudit, MAX_OUTPUT, MemoryAudit,
};
use crabitty_plugin_rpc::api::{Command, KeyValue, OpenMode, WitError};

struct Fx {
    root: PathBuf,
}

impl Fx {
    fn new(tag: &str) -> Self {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = canonical_temp_dir().join(format!(
            "svc-broker-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "home/.ssh/config.d",
            "home/evil",
            "home/.local/state/app",
            "bin",
            "app/data",
            "app/cache",
            "app/config",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("home/.ssh/config"), "Host good\n").unwrap();
        std::fs::write(root.join("home/.ssh/id_ed25519.pub"), "ssh-ed25519 AAAA\n").unwrap();
        std::fs::write(root.join("home/secret"), "SECRET").unwrap();
        std::fs::write(root.join("home/evil/config"), "SECRET").unwrap();
        std::fs::write(root.join("home/.local/state/app/grants.toml"), "x").unwrap();
        Self { root }
    }

    fn p(&self, s: &str) -> PathBuf {
        self.root.join(s)
    }

    fn broker_with(
        &self,
        trust: TrustLevel,
        granted: &[&str],
        audit: Arc<dyn CapabilityAudit>,
    ) -> Broker {
        let layout = crabitty_plugin_package::store::Layout {
            data: self.p("app/data"),
            state: self.p("home/.local/state/app"),
            cache: self.p("app/cache"),
            config: self.p("app/config"),
            bundled: None,
        };
        let caps = granted
            .iter()
            .map(|s| Capability::parse(s).unwrap())
            .collect();
        let mut cfg = BrokerConfig::new("dev.example.b", trust, caps, &layout, audit);
        cfg.home = self.p("home");
        cfg.program_dirs = vec![self.p("bin")];
        cfg.agent_socket = Some(self.p("agent.sock"));
        cfg.askpass = Some(PathBuf::from("/opt/app/askpass"));
        cfg.inherit_env = vec![("DISPLAY".into(), ":9".into())];
        cfg.runtime_dir = Some(self.p("run"));
        cfg.flatpak = false;
        Broker::new(cfg)
    }

    fn broker(&self, granted: &[&str]) -> Broker {
        self.broker_with(
            TrustLevel::Bundled,
            granted,
            Arc::new(MemoryAudit::default()),
        )
    }

    fn program(&self, name: &str, script: &str) {
        let p = self.p("bin").join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn read(b: &Broker, path: &str) -> Result<String, WitError> {
    let mut f = b.fs_open(path, OpenMode::Read)?;
    let mut s = String::new();
    f.read_to_string(&mut s).unwrap();
    Ok(s)
}

fn denied(r: Result<impl std::fmt::Debug, WitError>, what: &str) {
    match r {
        Err(WitError::Denied(_)) => {}
        other => panic!("{what}: expected denied, got {other:?}"),
    }
}

/// The path escape matrix.
#[test]
fn path_escapes_are_refused() {
    let fx = Fx::new("matrix");
    let home = fx.p("home");
    let h = home.display();
    symlink("../secret", fx.p("home/.ssh/link")).unwrap();
    symlink(fx.p("home/evil"), fx.p("home/.ssh/dirlink")).unwrap();
    symlink(fx.p("home/.ssh/config"), fx.p("home/outside-link")).unwrap();
    symlink(fx.p("home/secret"), fx.p("home/.ssh/config.d/x.conf")).unwrap();
    let b = fx.broker(&[
        "fs.read:~/.ssh/*",
        "fs.read:~/.ssh/dirlink/*",
        "fs.write:~/.ssh/config.d/*",
        "fs.read:~/.local/state/app/*",
    ]);

    // Allowed.
    assert_eq!(read(&b, "~/.ssh/config").unwrap(), "Host good\n");
    assert_eq!(
        read(&b, &format!("{h}/.ssh/config")).unwrap(),
        "Host good\n"
    );
    assert_eq!(read(&b, "~/.ssh/./config").unwrap(), "Host good\n");
    assert!(read(&b, "~/.ssh/id_ed25519.pub").is_ok());

    // `..` (lexically outside the grant).
    denied(read(&b, "~/.ssh/../secret"), "dotdot");
    denied(
        read(&b, &format!("{h}/.ssh/config.d/../../secret")),
        "dotdot absolute",
    );
    // A link inside the grant pointing outside it.
    denied(read(&b, "~/.ssh/link"), "file symlink out");
    denied(read(&b, "~/.ssh/dirlink/config"), "directory symlink out");
    // A link outside the grant pointing in is still outside lexically.
    denied(read(&b, "~/outside-link"), "symlink in");
    // Writing through a link to a file outside the grant.
    denied(
        b.fs_open("~/.ssh/config.d/x.conf", OpenMode::Write),
        "write through symlink",
    );
    denied(
        b.fs_replace("~/.ssh/config.d/x.conf", b"evil"),
        "replace through symlink",
    );
    assert_eq!(
        std::fs::read_to_string(fx.p("home/secret")).unwrap(),
        "SECRET"
    );
    // Not granted at all.
    denied(read(&b, "~/secret"), "not granted");
    denied(read(&b, "/etc/passwd"), "not granted absolute");
    denied(
        b.fs_open("~/.ssh/config", OpenMode::Write),
        "read grant used for write",
    );
    // The application's own directories, even when a glob covers them.
    denied(read(&b, "~/.local/state/app/grants.toml"), "protected");
    // Malformed.
    for bad in ["", "relative/path", "/a\0b", "~other/x"] {
        assert!(
            matches!(read(&b, bad), Err(WitError::Invalid(_))),
            "{bad:?}"
        );
    }
    // Special files: never opened (and a FIFO must not hang the broker).
    // `mkfifo(1)`: rustix has `mknodat` on Linux only, and the test runs
    // on macOS too.
    assert!(
        std::process::Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(fx.p("home/.ssh/fifo"))
            .status()
            .unwrap()
            .success()
    );
    assert!(matches!(read(&b, "~/.ssh/fifo"), Err(WitError::Other(_))));
    assert!(matches!(
        read(&b, "~/.ssh/config.d"),
        Err(WitError::Denied(_) | WitError::Other(_))
    ));

    // Writes create, replace keeps permissions and is atomic.
    let mut f = b
        .fs_open("~/.ssh/config.d/new.conf", OpenMode::Write)
        .unwrap();
    std::io::Write::write_all(&mut f, b"Host new\n").unwrap();
    drop(f);
    std::fs::set_permissions(
        fx.p("home/.ssh/config.d/new.conf"),
        std::fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    b.fs_replace("~/.ssh/config.d/new.conf", b"Host replaced\n")
        .unwrap();
    let m = std::fs::metadata(fx.p("home/.ssh/config.d/new.conf")).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o640);
    assert_eq!(
        std::fs::read_to_string(fx.p("home/.ssh/config.d/new.conf")).unwrap(),
        "Host replaced\n"
    );
    let leftovers: Vec<_> = std::fs::read_dir(fx.p("home/.ssh/config.d"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
    assert!(matches!(
        b.fs_replace("~/.ssh/config.d/big", &vec![0; (16 << 20) + 1]),
        Err(WitError::Invalid(_))
    ));
    // Stat does not follow a final link to somewhere ungranted.
    denied(b.fs_stat("~/.ssh/link"), "stat symlink out");
    let (size, _, dir) = b.fs_stat("~/.ssh/config").unwrap();
    assert_eq!((size, dir), (10, false));
}

/// A thread swaps a granted directory with a link to a secret one, as
/// fast as it can, while the broker opens a file inside it. The broker
/// must never return the secret.
#[test]
fn renaming_race_never_escapes() {
    let fx = Fx::new("race");
    std::fs::create_dir_all(fx.p("home/.ssh/d")).unwrap();
    std::fs::write(fx.p("home/.ssh/d/f"), "good").unwrap();
    std::fs::write(fx.p("home/evil/f"), "SECRET").unwrap();
    symlink(fx.p("home/evil"), fx.p("home/.ssh/alt")).unwrap();
    let b = fx.broker(&["fs.read:~/.ssh/d/f"]);
    let stop = Arc::new(AtomicBool::new(false));
    let swapper = {
        let stop = stop.clone();
        let d = fx.p("home/.ssh/d");
        let alt = fx.p("home/.ssh/alt");
        std::thread::spawn(move || {
            let mut swaps = 0u64;
            while !stop.load(Ordering::Relaxed) {
                rustix::fs::renameat_with(
                    rustix::fs::CWD,
                    &d,
                    rustix::fs::CWD,
                    &alt,
                    rustix::fs::RenameFlags::EXCHANGE,
                )
                .unwrap();
                swaps += 1;
            }
            swaps
        })
    };
    let (mut good, mut refused) = (0, 0);
    for _ in 0..5000 {
        match read(&b, "~/.ssh/d/f") {
            Ok(s) => {
                assert_eq!(s, "good", "the broker followed a swapped-in link");
                good += 1;
            }
            Err(_) => refused += 1,
        }
    }
    stop.store(true, Ordering::Relaxed);
    let swaps = swapper.join().unwrap();
    println!("race: {good} good reads, {refused} refused, {swaps} swaps");
    assert!(swaps > 100, "the race did not run");
    assert!(refused > 0, "the race never hit");
}

/// Every brokered capability is denied without its grant, and the grant
/// table's "never" cells deny even a granted capability.
#[test]
fn every_capability_is_checked() {
    let fx = Fx::new("caps");
    fx.program(
        "ssh",
        "echo \"ssh $*\"; echo \"sock=${SSH_AUTH_SOCK:-unset}\"",
    );
    fx.program("ssh-keygen", "echo keygen");
    fx.program("ssh-add", "echo \"sock=${SSH_AUTH_SOCK:-unset}\"");
    fx.program("sh", "echo pwned");
    let audit = Arc::new(MemoryAudit::default());
    let none = fx.broker_with(TrustLevel::Bundled, &[], audit.clone());
    denied(read(&none, "~/.ssh/config"), "fs.read");
    denied(none.fs_stat("~/.ssh/config"), "fs.read stat");
    denied(
        none.fs_open("~/.ssh/config.d/a", OpenMode::Write),
        "fs.write",
    );
    denied(
        none.fs_replace("~/.ssh/config.d/a", b"x"),
        "fs.write replace",
    );
    let cmd = |program: &str, args: &[&str]| Command {
        program: program.into(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        ..Command::default()
    };
    denied(none.process_run(cmd("ssh", &["-V"])), "process.spawn");
    assert_eq!(
        none.process_run(cmd("ssh", &["-V"])),
        Err(WitError::Denied("process.spawn".into()))
    );
    let entries = audit.entries();
    assert!(entries.iter().all(|e| !e.allowed));
    for cap in ["fs.read", "fs.write", "process.spawn"] {
        assert!(
            entries.iter().any(|e| e.capability == cap),
            "{cap} not audited"
        );
    }
    assert!(entries.iter().all(|e| e.target != "SECRET"));

    // "Never" cells: an unsigned plugin whose grants list process.spawn
    // and agent.sock still gets neither.
    let unsigned = fx.broker_with(
        TrustLevel::Unsigned,
        &[
            "process.spawn:ssh,ssh-add",
            "agent.sock",
            "fs.read:~/.ssh/*",
        ],
        Arc::new(MemoryAudit::default()),
    );
    denied(
        unsigned.process_run(cmd("ssh", &["-V"])),
        "never: process.spawn",
    );
    // fs.read is "individual" for unsigned: granted means granted.
    assert!(read(&unsigned, "~/.ssh/config").is_ok());

    // Bundled with process.spawn but without agent.sock: no agent.
    let no_agent = fx.broker(&["process.spawn:ssh,ssh-add,ssh-keygen,sh"]);
    let out = no_agent
        .process_run(cmd("ssh", &["-G", "--", "web1"]))
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("ssh -o IdentityAgent=none -G -- web1"),
        "{text}"
    );
    assert!(text.contains("sock=unset"), "{text}");
    // A program on the list but without argument rules.
    assert!(matches!(
        no_agent.process_run(cmd("sh", &["-c", "id"])),
        Err(WitError::Unsupported(_))
    ));
    // Not on the list.
    denied(no_agent.process_run(cmd("scp", &[])), "not on the list");
    // Path-like or hidden program names.
    for bad in ["/bin/ssh", "../ssh", ".ssh", ""] {
        assert!(matches!(
            no_agent.process_run(cmd(bad, &[])),
            Err(WitError::Invalid(_))
        ));
    }
    // With agent.sock: the socket reaches the program, never the plugin.
    let agent = fx.broker(&["process.spawn:ssh,ssh-add", "agent.sock"]);
    let out = agent.process_run(cmd("ssh-add", &["-l"])).unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&format!("sock={}", fx.p("agent.sock").display())),
        "{text}"
    );
    let out = agent.process_run(cmd("ssh", &["-V"])).unwrap();
    assert!(!String::from_utf8_lossy(&out.stdout).contains("IdentityAgent"));
}

#[test]
fn spawned_programs_get_a_host_built_environment() {
    let fx = Fx::new("env");
    fx.program(
        "ssh",
        "env | grep -E '^(PATH|HOME|DISPLAY|SSH_ASKPASS|SSH_ASKPASS_REQUIRE|LANG|EVIL)=' | sort",
    );
    let b = fx.broker(&["process.spawn:ssh"]);
    let mut c = Command {
        program: "ssh".into(),
        args: vec!["-V".into()],
        env: vec![KeyValue {
            key: "LANG".into(),
            value: "C.UTF-8".into(),
        }],
        ..Command::default()
    };
    let out = b.process_run(c.clone()).unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    // The folder the program was found in, then the fixed ones.
    let path = format!(
        "PATH={}:/usr/bin:/bin:/usr/local/bin",
        fx.p("bin").display()
    );
    assert!(text.lines().any(|l| l == path), "{text}");
    assert!(text.contains("SSH_ASKPASS=/opt/app/askpass"), "{text}");
    assert!(text.contains("SSH_ASKPASS_REQUIRE=force"), "{text}");
    assert!(text.contains("DISPLAY=:9"), "{text}");
    assert!(text.contains("LANG=C.UTF-8"), "{text}");
    c.env.push(KeyValue {
        key: "LD_PRELOAD".into(),
        value: "/tmp/evil.so".into(),
    });
    assert!(matches!(b.process_run(c), Err(WitError::Invalid(_))));
}

/// Broken, a program would silently run in the host's own folder when the
/// folder meant for it is gone.
#[test]
fn a_missing_folder_is_an_error() {
    let fx = Fx::new("nofolder");
    fx.program("ssh", "pwd; touch \"$HOME/../ran\"");
    let b = fx.broker(&["process.spawn:ssh"]);
    let c = Command {
        program: "ssh".into(),
        args: vec!["-V".into()],
        ..Command::default()
    };
    let out = b.process_run(c.clone()).unwrap();
    assert_eq!(
        PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()),
        fx.p("home")
    );
    std::fs::remove_file(fx.p("ran")).unwrap();
    std::fs::remove_dir_all(fx.p("home")).unwrap();
    match b.process_run(c) {
        Err(WitError::Other(m)) => assert!(m.contains("folder"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(!fx.p("ran").exists(), "nothing was started");
}

/// Broken, a timeout would leave what the program started running, or the
/// output written before a descendant kept the pipe open would be lost.
#[test]
fn a_timeout_ends_the_whole_tree() {
    let fx = Fx::new("tree");
    fx.program(
        "ssh",
        "echo early; sleep 30 & echo $! > \"$HOME/pid\"; wait",
    );
    let b = fx.broker(&["process.spawn:ssh"]);
    let t = std::time::Instant::now();
    let out = b
        .process_run(Command {
            program: "ssh".into(),
            args: vec!["-V".into()],
            timeout_ms: 1500,
            ..Command::default()
        })
        .unwrap();
    assert!(out.timed_out);
    assert_eq!(out.stdout, b"early\n");
    assert!(t.elapsed() < std::time::Duration::from_secs(20));
    let pid = std::fs::read_to_string(fx.p("home/pid")).unwrap();
    // `kill -0` succeeds while the process is there (a zombie included:
    // whoever adopted it may take a moment to collect it).
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
            && !std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
                .is_ok_and(|s| s.contains(") Z "))
    };
    while alive() {
        assert!(
            t.elapsed() < std::time::Duration::from_secs(20),
            "the program's child still runs"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn spawned_programs_are_bounded() {
    let fx = Fx::new("bounds");
    fx.program("ssh-add", "sleep 30");
    fx.program("ssh", "head -c 6000000 /dev/zero; echo done >&2");
    fx.program("ssh-keygen", "cat");
    let b = fx.broker(&["process.spawn:ssh,ssh-add,ssh-keygen", "fs.read:~/.ssh/*"]);
    let t = std::time::Instant::now();
    let out = b
        .process_run(Command {
            program: "ssh-add".into(),
            args: vec!["-l".into()],
            timeout_ms: 300,
            ..Command::default()
        })
        .unwrap();
    assert!(out.timed_out);
    assert_eq!(out.code, None);
    assert!(t.elapsed() < std::time::Duration::from_secs(5));
    let out = b
        .process_run(Command {
            program: "ssh".into(),
            args: vec!["-V".into()],
            ..Command::default()
        })
        .unwrap();
    assert_eq!(out.stdout.len(), MAX_OUTPUT);
    assert_eq!(out.code, Some(0));
    assert_eq!(out.stderr, b"done\n");
    // Standard input reaches the program.
    let out = b
        .process_run(Command {
            program: "ssh-keygen".into(),
            args: vec!["-l".into(), "-f".into(), "~/.ssh/config".into()],
            stdin: b"piped".to_vec(),
            ..Command::default()
        })
        .unwrap();
    assert_eq!(out.stdout, b"piped");
    assert!(matches!(
        b.process_run(Command {
            program: "ssh".into(),
            stdin: vec![0; (1 << 20) + 1],
            ..Command::default()
        }),
        Err(WitError::Invalid(_))
    ));
    assert!(matches!(
        b.process_run(Command {
            program: "ssh".into(),
            timeout_ms: 600_001,
            ..Command::default()
        }),
        Err(WitError::Invalid(_))
    ));
}

#[test]
fn the_capability_log_writes_json_lines() {
    let fx = Fx::new("log");
    // The one log format (the package store's), shared with the
    // component calls: through the host's ledger-backed log.
    let ledger = Arc::new(crabitty_plugin_package::grants::FileLedger::new(
        fx.p("app/state/plugins/grants.toml"),
        crabitty_plugin_package::grants::Grants::default(),
        crabitty_plugin_package::grants::CapabilityLog::new(
            fx.p("app/state/plugins/capability-log.jsonl"),
            10 << 20,
        ),
    ));
    let log = Arc::new(LogAudit(Arc::new(crabitty_plugin_host::seams::LedgerLog(
        ledger.clone(),
    ))));
    let b = fx.broker_with(TrustLevel::Bundled, &["fs.read:~/.ssh/config"], log);
    read(&b, "~/.ssh/config").unwrap();
    denied(read(&b, "~/secret"), "secret");
    let text = std::fs::read_to_string(fx.p("app/state/plugins/capability-log.jsonl")).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].contains("\"cap\":\"fs.read\"") && !lines[0].contains("denied"));
    assert!(lines[1].contains("\"denied\":true"));
    let uses = ledger.log().read_all();
    assert_eq!(uses.len(), 2);
    assert_eq!(uses[0].plugin, uses[1].plugin);
    // The same again is counted, not written, whoever reports it; what
    // waits is written when the host ends.
    for _ in 0..3 {
        read(&b, "~/.ssh/config").unwrap();
    }
    assert_eq!(ledger.log().read_all().len(), 2);
    crabitty_plugin_host::seams::CapabilityLog::flush(&crabitty_plugin_host::seams::LedgerLog(
        ledger.clone(),
    ));
    let uses = ledger.log().read_all();
    assert_eq!(uses.len(), 3);
    assert_eq!((uses[2].cap.as_str(), uses[2].times()), ("fs.read", 3));
    // The allowed use is remembered as the first use in the grants file.
    let g = std::fs::read_to_string(fx.p("app/state/plugins/grants.toml")).unwrap();
    assert!(g.contains("fs.read"), "{g}");
    assert!(!text.contains("Host good") && !text.contains("SECRET"));
    let _ = CapabilityUse {
        plugin: String::new(),
        capability: String::new(),
        target: String::new(),
        allowed: true,
        time_ms: 0,
    };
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
