//! The in-terminal client's SSH askpass end to end (remote-sessions spec
//! 7.2): the client's event loop (`hermitty_tui::app::run::run_on`) on a
//! private stand-in terminal whose output feeds an outer vt-core engine,
//! the askpass endpoint and SSH dialer of `src/askpass.rs` (compiled in
//! here), this package's executable as the real askpass helper, and a
//! fake `ssh` (a shell script in a private directory, passed as the `ssh`
//! program) that runs `$SSH_ASKPASS` like `ssh` does and checks the
//! answer. Nothing touches the user's `~/.ssh`, terminal or runtime
//! directory.

#![cfg(unix)]

#[allow(dead_code)]
#[path = "../src/askpass.rs"]
mod askpass;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hermitty_core::layout::PaneId;
use hermitty_core::session::{
    ConnectionState, IntentId, Presence, Role, SessionInfoView, ViewMode,
};
use hermitty_session_client::Dialer as _;
use hermitty_session_transport::{SshOptions, Transport};
use hermitty_tui::app::link::{Answer, ClientLink, Cmd, Update};
use hermitty_tui::app::run::{Connect, Io, run_on};
use hermitty_tui::app::term::Restorer;
use hermitty_tui::app::{Exit, RunOptions};
use hermitty_vt_core::{Config, Size, Terminal};

/// This package's executable: cargo builds it next to the test's `deps`
/// directory before running integration tests.
fn helper() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().and_then(Path::parent).unwrap();
    dir.join(format!(
        "{}{}",
        hermitty_brand::SESSION_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}
const PASSPHRASE_PROMPT: &str = "Enter passphrase for key '/x':";
const HOST_KEY_PROMPT: &str = "The authenticity of host 'box (192.0.2.7)' can't be established.\nED25519 key fingerprint is SHA256:abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ";
const WAIT: Duration = Duration::from_secs(20);

// ------------------------------------------------------------- fixtures

/// A private directory (mode 0700), removed at the end.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let d = std::env::temp_dir().join(format!("sess-ap-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::DirBuilder::new().mode(0o700).create(&d).unwrap();
        Self(d)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A fake `ssh`: attempt `n` (counted in `count`) runs the helper with
/// `attempts[n-1].0` and accepts only `attempts[n-1].1`; on success it
/// prints `READY` and records what it receives toward the daemon in
/// `stdin.<n>`; every outcome goes to `result`, its standard error (and
/// the helper's) to `stderr.log`.
fn fake_ssh(dir: &Path, attempts: &[(&str, &str)]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let mut cases = String::new();
    for (i, (prompt, want)) in attempts.iter().enumerate() {
        cases.push_str(&format!(
            "  {}) prompt={}; want={};;\n",
            i + 1,
            sq(prompt),
            sq(want)
        ));
    }
    let script = format!(
        r#"#!/bin/sh
d={dir}
exec 2>>"$d/stderr.log"
n=$(( $(cat "$d/count" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$d/count"
case " $* " in
  *" BatchMode=no "*) ;;
  *) echo "attempt $n: batch mode" >> "$d/result"; exit 255;;
esac
if [ "$SSH_ASKPASS_REQUIRE" != force ]; then
  echo "attempt $n: askpass not forced" >> "$d/result"; exit 255
fi
case $n in
{cases}  *) echo "attempt $n: unexpected" >> "$d/result"; exit 255;;
esac
answer=$("$SSH_ASKPASS" "$prompt")
rc=$?
if [ $rc -eq 0 ] && [ "$answer" = "$want" ]; then
  echo "attempt $n: ok" >> "$d/result"
  echo READY
  exec cat > "$d/stdin.$n"
fi
echo "attempt $n: refused rc=$rc len=${{#answer}}" >> "$d/result"
echo "Host key verification failed." >&2
exit 255
"#,
        dir = sq(&dir.display().to_string()),
    );
    let p = dir.join("ssh");
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p
}

/// Reads `READY\n` from a transport (`Err` at end of file).
fn ready(t: &mut dyn Transport) -> Result<(), String> {
    let mut got = Vec::new();
    let mut b = [0u8; 1];
    while !got.ends_with(b"\n") {
        match t.read(&mut b) {
            Ok(1) => got.push(b[0]),
            _ => return Err("ssh failed".into()),
        }
    }
    (got == b"READY\n")
        .then_some(())
        .ok_or_else(|| "unexpected output".to_owned())
}

/// A link with nothing in it: the tests look at prompts, not panes.
struct Empty;

impl ClientLink for Empty {
    fn info(&self) -> SessionInfoView {
        SessionInfoView {
            name: "work".into(),
            host: "box".into(),
            alias: Some("box".into()),
            role: Role::ReadWrite,
            view: ViewMode::Follow,
            state: ConnectionState::Connected { screen_mode: false },
            tmux: false,
        }
    }
    fn send(&self, _: Cmd) -> IntentId {
        IntentId(1)
    }
    fn take_updates(&self) -> Vec<Update> {
        Vec::new()
    }
    fn report_area(&self, _: u16, _: u16, _: (u16, u16)) {}
    fn presence(&self, _: Presence) {}
    fn answer(&self, _: Answer) {}
    fn detach(&self) {}
    fn want_history(&self, _: PaneId, _: u64) {}
}

struct ChanReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
}

impl Read for ChanReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.buf.is_empty() {
            match self.rx.recv() {
                Ok(b) => self.buf = b,
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        self.buf.drain(..n);
        Ok(n)
    }
}

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The client on a stand-in terminal: keys in, every output byte kept.
struct Client {
    keys: Option<Sender<Vec<u8>>>,
    out: Sink,
    run: Option<JoinHandle<Exit>>,
}

type Dialed = (Arc<askpass::SshDialer>, Box<dyn Transport>);

impl Client {
    /// Starts the client whose connect opens the askpass endpoint under
    /// `runtime` and dials `ssh`; the dialer and transport of a successful
    /// connect come back on the returned channel.
    fn start(runtime: PathBuf, ssh: PathBuf) -> (Self, Receiver<Dialed>) {
        let (keys, rx) = mpsc::channel();
        let out = Sink::default();
        let (dialed_tx, dialed) = mpsc::channel();
        let connect: Connect = Box::new(move |broker, _waker| {
            let a = askpass::start(&broker, &runtime, helper()).map_err(|e| e.to_string())?;
            let dialer = Arc::new(askpass::SshDialer::new(
                "box".into(),
                None,
                Some(a),
                SshOptions {
                    program: Some(ssh),
                    config_file: None,
                },
            ));
            let mut t = dialer.dial().map_err(|e| e.to_string())?;
            ready(t.as_mut())?;
            // The connect's hello would still be held just after the
            // prompt closed (spec 6.3, 7.2).
            if !dialer.awaiting_user() {
                return Err("the hello timer was not held after a prompt".into());
            }
            let _ = dialed_tx.send((dialer, t));
            Ok(Box::new(Empty) as Box<dyn ClientLink>)
        });
        let io = Io {
            restorer: Restorer::new(Box::new(out.clone()), None),
            size: Box::new(|| Some((80, 24))),
            on_resize: Box::new(|_| {}),
            input: Box::new(ChanReader {
                rx,
                buf: Vec::new(),
            }),
        };
        let run = std::thread::spawn(move || run_on(io, RunOptions::default(), connect));
        (
            Self {
                keys: Some(keys),
                out,
                run: Some(run),
            },
            dialed,
        )
    }

    fn output(&self) -> Vec<u8> {
        self.out.0.lock().unwrap().clone()
    }

    /// The outer terminal's screen as text, rows joined without line ends
    /// (so a wrapped line reads as one).
    fn screen(&self) -> String {
        let mut t = Terminal::new(Config {
            size: Size::new(80, 24),
            ..Config::default()
        });
        t.advance(&self.output());
        let g = t.grid();
        (0..24)
            .filter_map(|y| g.active_row(y).map(|r| r.text()))
            .collect()
    }

    fn type_keys(&self, b: &[u8]) {
        self.keys.as_ref().unwrap().send(b.to_vec()).unwrap();
    }

    fn wait_screen(&self, what: &str, needle: &str) {
        wait(what, || self.screen().contains(needle));
    }

    /// Closes the terminal and returns how the client ended.
    fn close(&mut self) -> Exit {
        self.keys = None;
        self.run.take().unwrap().join().unwrap()
    }

    fn finished(&self) -> bool {
        self.run.as_ref().is_some_and(JoinHandle::is_finished)
    }
}

fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

fn position(hay: &[u8], needle: &str) -> Option<usize> {
    hay.windows(needle.len())
        .position(|w| w == needle.as_bytes())
}

// ---------------------------------------------------------------- tests

/// (a) A passphrase asked before the alternate screen, (b) one asked in
/// the status line on a reconnect through the same dialer (the endpoint
/// outlives the first connect), (c) neither secret reaches the outer
/// terminal, `ssh`'s or the helper's standard error, or the stream toward
/// the daemon; `ssh` runs without batch mode with askpass forced.
#[test]
fn passphrase_prompts_before_and_during_the_screen_never_leak_the_secret() {
    let s = Scratch::new("pp");
    let first = "first-S3cret-4711";
    let second = "second-S3cret-0815";
    let ssh = fake_ssh(
        &s.0,
        &[(PASSPHRASE_PROMPT, first), (PASSPHRASE_PROMPT, second)],
    );
    let (mut c, dialed) = Client::start(s.0.join("run"), ssh);

    // (a) The initial connect asks on the primary screen.
    c.wait_screen("the first prompt", "ssh: Enter passphrase for key '/x':");
    assert!(
        !contains(&c.output(), "\x1b[?1049h"),
        "not yet on the screen"
    );
    c.type_keys(first.as_bytes());
    std::thread::sleep(Duration::from_millis(100));
    c.type_keys(b"\r");
    let (dialer, t1) = dialed.recv_timeout(WAIT).expect("connected");
    wait("the alternate screen", || {
        contains(&c.output(), "\x1b[?1049h")
    });
    let out = c.output();
    let asked = position(&out, "Enter passphrase").unwrap();
    assert!(asked < position(&out, "\x1b[?1049h").unwrap());

    // (b) A reconnect asks in the status line.
    let (tx, reconnected) = mpsc::channel();
    {
        let dialer = dialer.clone();
        std::thread::spawn(move || {
            let r = dialer.dial().map_err(|e| e.to_string()).and_then(|mut t| {
                ready(t.as_mut())?;
                Ok(t)
            });
            let _ = tx.send(r);
        });
    }
    c.wait_screen(
        "the reconnect's prompt",
        "ssh: Enter passphrase for key '/x':",
    );
    // The reconnect's hello timer is held while the user answers.
    assert!(dialer.awaiting_user());
    c.type_keys(second.as_bytes());
    std::thread::sleep(Duration::from_millis(100));
    c.type_keys(b"\r");
    let t2 = reconnected
        .recv_timeout(WAIT)
        .expect("reconnect finished")
        .expect("reconnected");
    wait("the prompt to close", || {
        !c.screen().contains("Enter passphrase")
    });
    assert_eq!(s.read("result"), "attempt 1: ok\nattempt 2: ok\n");

    let exit = c.close();
    assert!(matches!(exit, Exit::Failed(_)), "{exit:?}");
    drop((t1, t2, dialer));
    wait("ssh to see the end of the stream", || {
        s.0.join("stdin.1").exists() && s.0.join("stdin.2").exists()
    });

    // (c) The secrets went to `ssh` only.
    let out = c.output();
    for secret in [first, second] {
        assert!(!contains(&out, secret), "secret on the outer terminal");
        assert!(!s.read("stderr.log").contains(secret), "secret in a log");
        for f in ["stdin.1", "stdin.2"] {
            assert!(!s.read(f).contains(secret), "secret toward the daemon");
        }
    }
    // The typed characters were not echoed one by one either.
    assert!(!contains(&out, "S3cret"));
    // The endpoint is gone with the dialer.
    let run = s.0.join("run");
    wait("the endpoint to go", || {
        std::fs::read_dir(&run).is_ok_and(|mut d| d.next().is_none())
    });
}

/// (d) The host-key question is shown in full and never answered by the
/// client: `ssh` waits until the user acts, and a cancel gives the helper
/// a non-zero exit and an empty answer.
#[test]
fn a_host_key_question_is_shown_and_never_answered_by_the_client() {
    let s = Scratch::new("hk");
    let ssh = fake_ssh(&s.0, &[(HOST_KEY_PROMPT, "yes")]);
    let (mut c, dialed) = Client::start(s.0.join("run"), ssh);
    c.wait_screen("the host-key question", "(yes/no/[fingerprint])?");
    let screen = c.screen();
    assert!(
        screen.contains("The authenticity of host 'box (192.0.2.7)'"),
        "{screen}"
    );
    assert!(
        screen.contains("SHA256:abcdefghijklmnopqrstuvwxyz"),
        "{screen}"
    );
    // Nothing answers on the user's behalf.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(s.read("result"), "", "answered without the user");
    assert!(!c.finished());
    // The answer would be visible while typed (not a secret); cancel.
    c.type_keys(b"ye");
    c.wait_screen("the typed text", "[fingerprint])? ye");
    c.type_keys(b"\x03");
    wait("ssh to give up", || !s.read("result").is_empty());
    assert_eq!(s.read("result"), "attempt 1: refused rc=1 len=0\n");
    wait("the client to stop", || c.finished());
    let exit = c.close();
    assert!(matches!(exit, Exit::Failed(_)), "{exit:?}");
    assert!(dialed.try_recv().is_err(), "no connection");
    assert!(!contains(&c.output(), "\x1b[?1049h"), "never on the screen");
}

/// (e) The helper fails closed: without the endpoint variable it is not
/// the helper at all (usage error), and with a missing socket, a bad or
/// missing token, or a token the endpoint does not know it exits non-zero
/// and prints nothing.
#[test]
fn the_helper_fails_closed() {
    use hermitty_session_transport::askpass::{AskRequest, AskpassServer, AskpassUi, env_names};
    let s = Scratch::new("he");
    let (sock_var, token_var) = env_names();
    let good_token = "ab".repeat(32);
    let run = |env: &[(&str, &str)]| {
        let mut cmd = Command::new(helper());
        cmd.arg(PASSPHRASE_PROMPT)
            .env_remove(&sock_var)
            .env_remove(&token_var)
            .env("SSH_ASKPASS_PROMPT", "")
            .stdin(std::process::Stdio::null());
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    };
    // Not started as the helper: a usage error, nothing on standard output.
    let o = run(&[]);
    assert!(!o.status.success());
    assert!(o.stdout.is_empty());
    let missing = s.0.join("nothing-here").display().to_string();
    for env in [
        vec![
            (sock_var.as_str(), missing.as_str()),
            (token_var.as_str(), good_token.as_str()),
        ],
        vec![
            (sock_var.as_str(), ""),
            (token_var.as_str(), good_token.as_str()),
        ],
        vec![(sock_var.as_str(), missing.as_str())],
        vec![
            (sock_var.as_str(), missing.as_str()),
            (token_var.as_str(), "zz"),
        ],
    ] {
        let o = run(&env);
        assert_eq!(o.status.code(), Some(1), "{env:?}");
        assert!(o.stdout.is_empty(), "{env:?}");
    }
    // A live endpoint with the wrong token: refused, the UI never asked.
    struct Never(Mutex<usize>);
    impl AskpassUi for Never {
        fn ask(&self, _: &AskRequest) -> Option<String> {
            *self.0.lock().unwrap() += 1;
            Some("leak".into())
        }
    }
    let ui = Arc::new(Never(Mutex::new(0)));
    let server = AskpassServer::start(&s.0.join("run"), "ssh", ui.clone()).unwrap();
    let [(_, sock), (_, token)] = server.env();
    let mut wrong = token.into_bytes();
    wrong[0] = if wrong[0] == b'0' { b'1' } else { b'0' };
    let wrong = String::from_utf8(wrong).unwrap();
    let o = run(&[
        (sock_var.as_str(), sock.as_str()),
        (token_var.as_str(), wrong.as_str()),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    assert_eq!(*ui.0.lock().unwrap(), 0);
    drop(server);
}
