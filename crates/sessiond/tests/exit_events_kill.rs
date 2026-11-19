//! Exit test 4's restart mid-delivery with a REAL crash (spec 23.5 item 4;
//! `exit_events_route` stops its in-process daemon cleanly): the session
//! executable's `daemon --foreground` in a private root, its `test`
//! channel failing on purpose (`fail_first` before delivery,
//! `fail_after_write` after it, before the outbox settles), killed with
//! `SIGKILL` while the delivery waits for its retry (the first retry comes
//! after 5 s), then started again on the same root with the channel
//! healthy. The outbox journal survives the kill: a failure before
//! delivery is delivered exactly once after the restart, a failure after
//! delivery at most twice.
//!
//! Needs the session executable (`cargo build --workspace --bins`), else it
//! skips with a `skipping:` line.

#![cfg(target_os = "linux")]

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crabitty_session_client::{Connection, HelloOptions};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{ClientKind, ControlMsg};
use crabitty_session_transport::{Autostart, Endpoint, connect_local};
use crabitty_sessiond::testing::{built_binary, private_root};

const SLOW: Duration = Duration::from_secs(60);

fn config(options: &str) -> String {
    format!(
        r#"shell.program = "/bin/sh"
shell_integration.enabled = false

[notify]
default_rules = false
[[notify.channel]]
name = "out"
kind = "test"
{options}
[[notify.rule]]
name = "created"
events = ["session.created"]
channels = ["out"]
"#
    )
}

struct Root {
    dir: PathBuf,
    socket: PathBuf,
}

impl Root {
    fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt as _;
        let dir = private_root().expect("private root");
        let config = format!("config/{}", crabitty_brand::DIR_NAME);
        for sub in ["home", &config, "state", "data", "cache", "run", "s"] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir.join(sub))
                .expect("private directory");
        }
        Self {
            socket: dir
                .join("s")
                .join(format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME)),
            dir,
        }
    }

    fn write_config(&self, options: &str) {
        std::fs::write(
            self.dir
                .join("config")
                .join(crabitty_brand::DIR_NAME)
                .join("config.toml"),
            config(options),
        )
        .expect("config");
    }

    fn spawn(&self, exe: &Path, log: &str) -> Child {
        let d = |s: &str| self.dir.join(s).display().to_string();
        let p = crabitty_brand::ENV_PREFIX;
        Command::new(exe)
            .args(["daemon", "--foreground"])
            .env_clear()
            .env("HOME", d("home"))
            .env("XDG_CONFIG_HOME", d("config"))
            .env("XDG_STATE_HOME", d("state"))
            .env("XDG_DATA_HOME", d("data"))
            .env("XDG_CACHE_HOME", d("cache"))
            .env("XDG_RUNTIME_DIR", d("run"))
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env(format!("{p}_SESSIOND_SOCKET"), &self.socket)
            .env(format!("{p}_TEST_CHANNELS"), "1")
            .current_dir(self.dir.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(self.dir.join(log)).expect("log"))
            .spawn()
            .expect("start the daemon")
    }

    fn log(&self) -> String {
        ["first.log", "second.log"]
            .iter()
            .map(|l| {
                format!(
                    "{l}:\n{}",
                    std::fs::read_to_string(self.dir.join(l)).unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn connect(&self) -> Connection {
        let end = Instant::now() + SLOW;
        loop {
            if let Ok(t) = connect_local(
                &Endpoint {
                    path: self.socket.clone(),
                },
                Autostart::Never,
            ) && let Ok(c) = Connection::open(t, HelloOptions::new(ClientKind::Ctl, "0.0.0"))
            {
                return c;
            }
            assert!(
                Instant::now() < end,
                "the daemon did not answer\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn lines(&self) -> usize {
        std::fs::read_to_string(
            self.dir
                .join("state")
                .join(crabitty_brand::DIR_NAME)
                .join("sessiond")
                .join("test-channels")
                .join("out.jsonl"),
        )
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("\"type\":\"session.created\""))
        .count()
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        // A daemon of this root still running (the test failed before it
        // stopped it) is stopped through its endpoint.
        let guard = crabitty_sessiond::testing::DaemonGuard::new(Endpoint {
            path: self.socket.clone(),
        });
        let _ = guard.stop(Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn kill_and_wait(mut c: Child) {
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&c),
        rustix::process::Signal::KILL,
    )
    .expect("SIGKILL");
    let _ = c.wait();
}

/// One session created, its delivery's first attempt failing with
/// `options`; the daemon killed before the retry; restarted healthy.
/// Returns the deliveries before the kill and at the end.
fn crash_during_delivery(exe: &Path, options: &str) -> (usize, usize, Root) {
    let root = Root::new();
    root.write_config(options);
    let first = root.spawn(exe, "first.log");
    let mut c = root.connect();
    let r = c
        .control(ControlMsg::NewSession {
            name: Some("flaky".into()),
            launch: Launch::default(),
            size: None,
            attach: None,
        })
        .expect("a detached session");
    assert!(matches!(r, ControlMsg::Created { .. }), "{r:?}");
    drop(c);
    // The first attempt happens at once; the retry only after 5 s.
    std::thread::sleep(Duration::from_millis(1500));
    let before = root.lines();
    kill_and_wait(first);

    root.write_config("");
    let mut second = root.spawn(exe, "second.log");
    let _ = root.connect();
    let end = Instant::now() + Duration::from_secs(30);
    while root.lines() <= before && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    // Nothing more arrives after that.
    std::thread::sleep(Duration::from_secs(2));
    let after = root.lines();
    let _ = second.kill();
    let _ = second.wait();
    (before, after, root)
}

#[test]
fn a_killed_daemon_delivers_from_its_outbox_after_the_restart() {
    const NAME: &str = "exit_events_kill (SIGKILL mid-delivery)";
    let Some(exe) = built_binary(crabitty_brand::SESSION_BINARY_NAME) else {
        return support::skip(
            NAME,
            "the session executable is not built (`cargo build --workspace --bins` first)",
        );
    };
    // Failure before delivery: nothing written before the kill, exactly
    // one delivery after the restart.
    let (before, after, root) = crash_during_delivery(&exe, "options = { fail_first = 1 }");
    assert_eq!((before, after), (0, 1), "{}", root.log());
    drop(root);
    // Failure after delivery, before settlement: written once before the
    // kill, delivered again after it (at most one duplicate).
    let (before, after, root) = crash_during_delivery(&exe, "options = { fail_after_write = 1 }");
    assert_eq!((before, after), (1, 2), "{}", root.log());
}
