//! The harness of the end-to-end tests: a private root (home, XDG
//! directories, the daemon's socket through `<P>_SESSIOND_SOCKET`, a
//! private `PATH` with a fake `ssh`), the real session executable as the
//! daemon and as the control commands, and outer terminals (a core `Pane`
//! on a private pseudoterminal, a vt-core engine) running the in-terminal
//! client.
//!
//! Every process gets a cleared environment holding only the private
//! values: never the user's home, runtime directory, session bus, keyring
//! or `~/.ssh`.

#![allow(dead_code)]

pub mod linked;

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use crabitty_core::{Pane, PaneOptions, Waker};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseTracking, NamedKey};
use crabitty_vt_core::{Config, Mode, Screen, Terminal};

/// How long a wait lasts before the test fails.
pub const WAIT: Duration = Duration::from_secs(30);

/// The session executable cargo built beside this test.
pub fn session_binary() -> PathBuf {
    let exe = std::env::current_exe().expect("test executable");
    // target/<profile>/deps/<test> → target/<profile>/<binary>
    let dir = exe.parent().and_then(Path::parent).expect("target dir");
    dir.join(format!(
        "{}{}",
        crabitty_brand::SESSION_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}

/// Whether the tools the outer terminal's script needs are present.
pub fn tools_present() -> bool {
    Command::new("/bin/sh")
        .args([
            "-c",
            "command -v stty && command -v env && command -v sleep",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

macro_rules! needs_tools {
    () => {
        if !support::tools_present() {
            eprintln!("skipped: /bin/sh, stty, env or sleep missing");
            return;
        }
    };
}

fn make_private_dir(p: &Path) {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.create(p).expect("private directory");
}

/// The `[notify]` part every root's configuration has: the `test` channel
/// `t` (enabled by `<P>_TEST_CHANNELS=1`) and no rules.
const NOTIFY: &str = r#"
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
"#;

/// A private root and the processes started in it.
pub struct Root {
    pub dir: PathBuf,
    pub bin: PathBuf,
    pub socket: PathBuf,
    daemon: Option<Child>,
    /// The Keychain may be asked (macOS; see [`Root::allow_keychain`]).
    keychain: bool,
}

impl Root {
    /// A fresh root with the default test configuration and `extra` TOML
    /// (dotted keys) before the `[notify]` table.
    pub fn new(extra: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        // Short: a socket address holds at most 107 bytes.
        let dir = PathBuf::from("/tmp").join(format!(
            "e2e-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in [
            "home", "config", "state", "data", "cache", "run", "s", "bin",
        ] {
            make_private_dir(&dir.join(sub));
        }
        let cfg_dir = dir.join("config").join(crabitty_brand::DIR_NAME);
        make_private_dir(&cfg_dir);
        std::fs::write(
            cfg_dir.join("config.toml"),
            format!(
                "shell.program = \"/bin/sh\"\nshell_integration.enabled = false\n{extra}\n{NOTIFY}"
            ),
        )
        .expect("config");
        let root = Self {
            socket: dir
                .join("s")
                .join(format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME)),
            bin: session_binary(),
            dir,
            daemon: None,
            keychain: false,
        };
        root.write_fake_ssh();
        root
    }

    /// Appends TOML (tables) to the configuration file.
    pub fn append_config(&self, toml: &str) {
        use std::io::Write as _;
        let path = self
            .dir
            .join("config")
            .join(crabitty_brand::DIR_NAME)
            .join("config.toml");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("config");
        writeln!(f, "\n{toml}").expect("append");
    }

    /// Writes an executable script.
    pub fn script(&self, path: &Path, text: &str) {
        std::fs::write(path, text).expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        }
    }

    /// Lets the processes of this root ask the login keychain (macOS): only
    /// for a test that runs where `<P>_TEST_KEYCHAIN=1` says the account's
    /// keychain may be used (the macOS workflow's runner), never by default.
    pub fn allow_keychain(&mut self) {
        self.keychain = true;
    }

    /// The whole environment of every process of this root.
    pub fn env(&self) -> Vec<(String, String)> {
        let d = |s: &str| self.dir.join(s).display().to_string();
        let p = crabitty_brand::ENV_PREFIX;
        let mut env: Vec<(String, String)> = vec![
            ("HOME".into(), d("home")),
            ("XDG_CONFIG_HOME".into(), d("config")),
            ("XDG_STATE_HOME".into(), d("state")),
            ("XDG_DATA_HOME".into(), d("data")),
            ("XDG_CACHE_HOME".into(), d("cache")),
            ("XDG_RUNTIME_DIR".into(), d("run")),
            ("PATH".into(), format!("{}:/usr/bin:/bin", d("bin"))),
            ("TERM".into(), "xterm-256color".into()),
            ("LANG".into(), "C.UTF-8".into()),
            ("SHELL".into(), "/bin/sh".into()),
            (
                format!("{p}_SESSIOND_SOCKET"),
                self.socket.display().to_string(),
            ),
            (format!("{p}_TEST_CHANNELS"), "1".into()),
        ];
        // Never the person's own Keychain (macOS: it belongs to the login,
        // whatever `HOME` says), unless a test was allowed it. A test that
        // is gets the account's own `HOME`: with a private one the
        // Keychain answers "locked" (seen on the macOS runner); the
        // service's folders stay the private ones the XDG variables name.
        if self.keychain {
            if let Some(home) = std::env::var_os("HOME").and_then(|h| h.into_string().ok()) {
                for (k, v) in &mut env {
                    if k == "HOME" {
                        *v = home.clone();
                    }
                }
            }
        } else {
            env.push((crabitty_keychain::tool::no_keychain_variable(), "1".into()));
        }
        env
    }

    /// `ssh` on the private `PATH`: checks the arguments of spec 7.2 and
    /// runs the session executable's stdio bridge locally (the "remote"
    /// host is this root). Every run appends one line to `ssh.log` in the
    /// root holding all its arguments, options included (`-o BatchMode=yes
    /// -o ConnectTimeout=4 … -- <alias> …`), so a test can see what a
    /// connection was given. Aliases that fail as real hosts do:
    ///
    /// - `down`: a refused connection (exit 255).
    /// - `needpw`: a host that wants a password, as `ssh` in batch mode
    ///   reports it ("Permission denied (publickey,password).", exit 255).
    /// - `nocrab`: a host without the program the connection runs (exit
    ///   127, as the remote shell ends).
    /// - `slow`: a host that does not answer: nothing for 20 seconds, then
    ///   a timed-out connection (exit 255). The fake ignores
    ///   `ConnectTimeout`, so a caller's own deadline is what ends it first.
    ///
    /// A shell script: Linux and macOS (the tests that use it do not run on
    /// Windows).
    fn write_fake_ssh(&self) {
        let script = format!(
            "#!/bin/sh\n\
             echo \"$*\" >> '{log}'\n\
             while [ $# -gt 0 ]; do\n\
             \x20 if [ \"$1\" = \"--\" ]; then shift; break; fi\n\
             \x20 shift\n\
             done\n\
             alias=\"$1\"; shift\n\
             if [ \"$alias\" = down ]; then\n\
             \x20 echo \"ssh: connect to host down port 22: Connection refused\" >&2\n\
             \x20 exit 255\n\
             fi\n\
             if [ \"$alias\" = needpw ]; then\n\
             \x20 echo \"needpw: Permission denied (publickey,password).\" >&2\n\
             \x20 exit 255\n\
             fi\n\
             if [ \"$alias\" = nocrab ]; then\n\
             \x20 echo \"sh: 1: $1: not found\" >&2\n\
             \x20 exit 127\n\
             fi\n\
             if [ \"$alias\" = slow ]; then\n\
             \x20 sleep 20 </dev/null >/dev/null 2>&1\n\
             \x20 echo \"ssh: connect to host slow port 22: Connection timed out\" >&2\n\
             \x20 exit 255\n\
             fi\n\
             if [ \"$*\" != \"{remote} sessiond --stdio\" ]; then\n\
             \x20 echo \"unexpected remote command: $*\" >&2\n\
             \x20 exit 127\n\
             fi\n\
             exec '{bin}' stdio\n",
            log = self.dir.join("ssh.log").display(),
            remote = crabitty_brand::BINARY_NAME,
            bin = self.bin.display(),
        );
        let path = self.dir.join("bin").join("ssh");
        std::fs::write(&path, script).expect("fake ssh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        }
    }

    /// A command of the session executable in this root's environment.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.bin);
        c.env_clear()
            .envs(self.env())
            .args(args)
            .current_dir(self.dir.join("home"))
            .stdin(Stdio::null());
        c
    }

    /// `ctl ARGS`, waited for.
    pub fn ctl(&self, args: &[&str]) -> Ctl {
        let mut a = vec!["ctl"];
        a.extend_from_slice(args);
        let out = self
            .command(&a)
            .output()
            .unwrap_or_else(|e| panic!("ctl {args:?}: {e}"));
        Ctl::from(args, out)
    }

    /// Starts the daemon in the foreground (`daemon --foreground`) and waits
    /// until it answers.
    pub fn start_daemon(&mut self) {
        let log = std::fs::File::create(self.dir.join("daemon.log")).expect("daemon log");
        let child = self
            .command(&["daemon", "--foreground"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("start the daemon");
        self.daemon = Some(child);
        self.wait_until("the daemon answers", || self.ctl(&["ls"]).code == 0);
    }

    /// Stops the daemon this root started with `SIGTERM` (sessions stay
    /// dormant, spec 5.10) and waits for it.
    #[cfg(unix)]
    pub fn term_daemon(&mut self) {
        let mut child = self.daemon.take().expect("a daemon of this root");
        let pid = rustix::process::Pid::from_child(&child);
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).expect("SIGTERM");
        let end = Instant::now() + WAIT;
        loop {
            if let Some(s) = child.try_wait().expect("wait") {
                assert!(
                    s.success(),
                    "the daemon stopped with {s}: {}",
                    self.daemon_log()
                );
                return;
            }
            assert!(Instant::now() < end, "the daemon did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The process id of the daemon this root started.
    pub fn daemon_pid(&self) -> Option<u32> {
        self.daemon.as_ref().map(Child::id)
    }

    /// The daemon's standard error so far.
    pub fn daemon_log(&self) -> String {
        std::fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default()
    }

    /// The `ls --json` list, validated against the schema.
    pub fn sessions(&self, extra: &[&str]) -> Vec<serde_json::Value> {
        let mut a = vec!["ls", "--json"];
        a.extend_from_slice(extra);
        let out = self.ctl(&a);
        assert_eq!(out.code, 0, "{out}");
        let v = validate_ls_json(&out.stdout);
        v["sessions"].as_array().cloned().unwrap_or_default()
    }

    /// The session named `name` in `ls --json`.
    pub fn session(&self, name: &str) -> Option<serde_json::Value> {
        self.sessions(&["--all"])
            .into_iter()
            .find(|s| s["name"] == name)
    }

    pub fn wait_until(&self, what: &str, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + WAIT;
        while !f() {
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; daemon log:\n{}",
                self.daemon_log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `ctl ARGS` started and left running (a command that waits for a
    /// person, or a program that stays attached); its output is collected
    /// by [`Running::finish`].
    pub fn spawn_ctl(&self, args: &[&str]) -> Running {
        let mut a = vec!["ctl"];
        a.extend_from_slice(args);
        let child = self
            .command(&a)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("ctl {args:?}: {e}"));
        Running {
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            child: Some(child),
        }
    }

    /// The configuration file of this root.
    pub fn config_path(&self) -> PathBuf {
        self.dir
            .join("config")
            .join(crabitty_brand::DIR_NAME)
            .join("config.toml")
    }

    /// `ctl events tail ARGS` running, its lines on a channel.
    pub fn tail(&self, args: &[&str]) -> Tail {
        let mut a = vec!["ctl", "events", "tail"];
        a.extend_from_slice(args);
        let mut child = self
            .command(&a)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("events tail");
        let out = child.stdout.take().expect("stdout");
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Tail { child, lines: rx }
    }

    /// An outer terminal of `cols`×`rows` running `client ARGS`.
    pub fn client(&self, args: &[&str], cols: u16, rows: u16) -> Outer {
        Outer::start(self, args, cols, rows)
    }

    /// Every file named `name` below the root.
    pub fn find(&self, name: &str) -> Vec<PathBuf> {
        fn walk(d: &Path, name: &str, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, name, out);
                } else if p.file_name().is_some_and(|f| f == name) {
                    out.push(p);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.dir, name, &mut out);
        out
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        // A daemon started on demand (autostart) is not our child: stop it
        // through its socket.
        let _ = self
            .command(&["ctl", "kill-server", "-y"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // Whatever still holds this root's endpoint (a daemon that did not
        // stop, an autostarted or taken-over one): SIGTERM, then SIGKILL.
        #[cfg(target_os = "linux")]
        {
            let guard = crabitty_sessiond::testing::DaemonGuard::new(
                crabitty_session_transport::Endpoint {
                    path: self.socket.clone(),
                },
            );
            if let Some(c) = &self.daemon {
                guard.track(c.id());
            }
            let killed = guard.stop(Duration::from_secs(5));
            if !killed.is_empty() {
                eprintln!("daemons {killed:?} needed SIGKILL");
            }
        }
        if let Some(mut c) = self.daemon.take() {
            let end = Instant::now() + Duration::from_secs(5);
            while c.try_wait().ok().flatten().is_none() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        } else {
            eprintln!("left {} for inspection", self.dir.display());
        }
    }
}

/// A finished control command.
pub struct Ctl {
    pub args: Vec<String>,
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Ctl {
    /// A finished command's outcome, for a command a test built itself.
    pub fn from_output(args: &[&str], o: Output) -> Self {
        Self::from(args, o)
    }

    fn from(args: &[&str], o: Output) -> Self {
        Self {
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            code: o.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }
}

impl std::fmt::Display for Ctl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ctl {:?} exited {}\nstdout: {}\nstderr: {}",
            self.args, self.code, self.stdout, self.stderr
        )
    }
}

/// A control command left running ([`Root::spawn_ctl`]); killed on drop
/// when it was not finished.
pub struct Running {
    pub args: Vec<String>,
    child: Option<Child>,
}

impl Running {
    /// Its process id (the session executable itself: no shell between).
    pub fn pid(&self) -> u32 {
        self.child.as_ref().map_or(0, Child::id)
    }

    /// Whether it has ended (without collecting its output).
    pub fn ended(&mut self) -> bool {
        self.child
            .as_mut()
            .is_none_or(|c| c.try_wait().ok().flatten().is_some())
    }

    /// Waits for the end; its status and output.
    pub fn finish(mut self) -> Ctl {
        let child = self.child.take().expect("not finished yet");
        let end = Instant::now() + WAIT;
        let mut child = child;
        while child.try_wait().ok().flatten().is_none() {
            if Instant::now() >= end {
                let _ = child.kill();
                let out = child.wait_with_output().expect("output");
                panic!(
                    "ctl {:?} did not end: {}",
                    self.args,
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = child.wait_with_output().expect("output");
        let args: Vec<&str> = self.args.iter().map(String::as_str).collect();
        Ctl::from(&args, out)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// A running `events tail`.
pub struct Tail {
    pub child: Child,
    pub lines: Receiver<String>,
}

impl Tail {
    /// Waits for a line for which `f` holds.
    pub fn expect(&self, what: &str, f: impl Fn(&str) -> bool) -> String {
        let end = Instant::now() + WAIT;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(l) if f(&l) => return l,
                Ok(_) => {}
                Err(_) => panic!("events tail: no line with {what}"),
            }
        }
    }

    /// Waits for the process to end; its exit status.
    pub fn wait(mut self) -> i32 {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(s) = self.child.try_wait().expect("wait") {
                return s.code().unwrap_or(-1);
            }
            assert!(Instant::now() < end, "events tail did not end");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Tail {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ------------------------------------------------------------ ls --json

/// Parses `ls --json` output and validates it against the documented
/// schema (`crates/session/src/ctl/ls-schema.json`); returns the value.
pub fn validate_ls_json(text: &str) -> serde_json::Value {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../../src/ctl/ls-schema.json"))
            .expect("the schema is JSON");
    let v: serde_json::Value =
        serde_json::from_str(text).unwrap_or_else(|e| panic!("ls --json: {e}: {text}"));
    let mut errors = Vec::new();
    check(&schema, &v, "$", &mut errors);
    assert!(
        errors.is_empty(),
        "ls --json breaks its schema: {errors:?}\n{text}"
    );
    v
}

/// Parses one line of `--json` output and validates it against `schema`
/// (the text of one of the schema files beside the commands).
pub fn validate_json(schema: &str, text: &str) -> serde_json::Value {
    let schema: serde_json::Value = serde_json::from_str(schema).expect("the schema is JSON");
    let v: serde_json::Value =
        serde_json::from_str(text.trim_end()).unwrap_or_else(|e| panic!("{e}: {text}"));
    let mut errors = Vec::new();
    check(&schema, &v, "$", &mut errors);
    assert!(
        errors.is_empty(),
        "the output breaks its schema: {errors:?}\n{text}"
    );
    v
}

/// The subset of JSON Schema 2020-12 the schemas use: `type` (one or a
/// list), `const`, `enum`, `required`, `properties`, `items`, `minimum`,
/// `maximum`, `pattern`. Any other keyword is refused, so the validator
/// cannot silently pass a schema it does not understand.
fn check(s: &serde_json::Value, v: &serde_json::Value, at: &str, errors: &mut Vec<String>) {
    use serde_json::Value;
    let Some(obj) = s.as_object() else {
        errors.push(format!("{at}: schema is not an object"));
        return;
    };
    for (k, kw) in obj {
        match k.as_str() {
            "$schema" | "title" | "description" => {}
            "type" => {
                let types: Vec<&str> = match kw {
                    Value::String(t) => vec![t.as_str()],
                    Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                    _ => vec![],
                };
                let ok = types.iter().any(|t| match *t {
                    "object" => v.is_object(),
                    "array" => v.is_array(),
                    "string" => v.is_string(),
                    "boolean" => v.is_boolean(),
                    "null" => v.is_null(),
                    "integer" => v.is_u64() || v.is_i64(),
                    "number" => v.is_number(),
                    _ => false,
                });
                if !ok {
                    errors.push(format!("{at}: {v} is not of type {types:?}"));
                }
            }
            "const" => {
                if kw != v {
                    errors.push(format!("{at}: {v} is not {kw}"));
                }
            }
            "enum" => {
                if !kw.as_array().is_some_and(|a| a.contains(v)) {
                    errors.push(format!("{at}: {v} is not one of {kw}"));
                }
            }
            "required" => {
                for r in kw
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if v.as_object().is_some_and(|o| !o.contains_key(r)) {
                        errors.push(format!("{at}: lacks {r}"));
                    }
                }
            }
            "properties" => {
                if let (Some(props), Some(o)) = (kw.as_object(), v.as_object()) {
                    for (name, sub) in props {
                        if let Some(x) = o.get(name) {
                            check(sub, x, &format!("{at}.{name}"), errors);
                        }
                    }
                }
            }
            "items" => {
                for (i, x) in v.as_array().into_iter().flatten().enumerate() {
                    check(kw, x, &format!("{at}[{i}]"), errors);
                }
            }
            "minimum" => {
                if let (Some(m), Some(x)) = (kw.as_f64(), v.as_f64())
                    && x < m
                {
                    errors.push(format!("{at}: {x} < {m}"));
                }
            }
            "maximum" => {
                if let (Some(m), Some(x)) = (kw.as_f64(), v.as_f64())
                    && x > m
                {
                    errors.push(format!("{at}: {x} > {m}"));
                }
            }
            "pattern" => {
                let re = regex::Regex::new(kw.as_str().unwrap_or("")).expect("pattern");
                if let Some(x) = v.as_str()
                    && !re.is_match(x)
                {
                    errors.push(format!("{at}: {x:?} does not match {re}"));
                }
            }
            other => errors.push(format!("{at}: keyword {other} not understood")),
        }
    }
}

// ------------------------------------------------------------ outer terminal

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

type SetSize = Box<dyn Fn(&Pane, u16, u16)>;

/// An outer terminal: a core pane (vt-core engine) on a private
/// pseudoterminal, running `/bin/sh -c` that starts the client with the
/// root's environment only, then prints its exit status and the
/// terminal's settings (`stty -a`).
pub struct Outer {
    pub pane: Pane,
    set_size: SetSize,
}

pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

impl Outer {
    fn start(root: &Root, args: &[&str], cols: u16, rows: u16) -> Self {
        let mut line = String::from("env -i");
        for (k, v) in root.env() {
            line.push(' ');
            line.push_str(&quote(&format!("{k}={v}")));
        }
        line.push(' ');
        line.push_str(&quote(&root.bin.display().to_string()));
        line.push_str(" client");
        for a in args {
            line.push(' ');
            line.push_str(&quote(a));
        }
        let script =
            format!("{line}; s=$?; sleep 1; echo \"EXITED $s\"; stty -a; echo DONE; sleep 10");
        let mut shell = crabitty_config::model::Shell {
            program: Some("/bin/sh".into()),
            args: vec!["-c".into(), script],
            ..crabitty_config::model::Shell::default()
        };
        shell.term = Some("xterm-256color".into());
        let mut command = crabitty_core::env::child_command(
            &shell,
            &crabitty_core::LaunchOptions::default(),
            &[],
        );
        command.cwd = Some(root.dir.join("home"));
        let mut opts = PaneOptions {
            command,
            size: Default::default(),
            engine: Config::default(),
        };
        opts.size.cols = cols;
        opts.size.rows = rows;
        let size = opts.size;
        let pane = Pane::spawn_local(opts, Arc::new(NoWake)).expect("spawn on a pty");
        let set_size = Box::new(move |p: &Pane, cols: u16, rows: u16| {
            p.lock().resize(crabitty_vt_core::Size::new(cols, rows));
            let mut s = size;
            s.cols = cols;
            s.rows = rows;
            p.resize(s);
        });
        Self { pane, set_size }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        (self.set_size)(&self.pane, cols, rows);
    }

    pub fn wait(&self, what: &str, f: impl Fn(&Terminal) -> bool) {
        let end = Instant::now() + WAIT;
        loop {
            if f(&self.pane.lock()) {
                return;
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; screen:\n{}",
                text(&self.pane.lock())
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The client drew its alternate screen with `name` in the status line.
    pub fn attached(&self, name: &str) {
        self.wait("the client's alternate screen", |t| {
            t.active_screen() == Screen::Alternate && last_row(t).contains(name)
        });
    }

    /// The visible text (no history).
    pub fn screen(&self) -> Vec<String> {
        rows(&self.pane.lock())
    }

    /// Waits until `needle` is on the screen.
    pub fn shows(&self, needle: &str) {
        self.wait(&format!("{needle:?} on the screen"), |t| {
            rows(t).iter().any(|r| r.contains(needle))
        });
    }

    /// A key press as the outer terminal encodes it in its current modes.
    pub fn key(&self, key: Key, mods: Modifiers, text: &str) {
        let ev = KeyEvent {
            key,
            mods,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: text.into(),
        };
        let mut b = Vec::new();
        self.pane.lock().encode_key(&ev, &mut b);
        self.pane.write(b);
    }

    /// Types `s` and presses Enter.
    pub fn type_line(&self, s: &str) {
        for c in s.chars() {
            self.key(Key::Char(c), Modifiers::NONE, &c.to_string());
            std::thread::sleep(Duration::from_millis(2));
        }
        self.key(Key::Named(NamedKey::Enter), Modifiers::NONE, "");
    }

    /// The prefix (`ctrl+b`) and then `c`.
    pub fn prefix(&self, c: char) {
        self.key(Key::Char('b'), Modifiers::CTRL, "");
        std::thread::sleep(Duration::from_millis(50));
        self.key(Key::Char(c), Modifiers::NONE, &c.to_string());
    }

    /// Waits for the end and checks that the outer terminal is restored:
    /// primary screen, mouse, bracketed paste, focus events and Kitty
    /// keyboard flags off, cursor shown, autowrap on, and the terminal's
    /// settings (`stty -a` on the same pseudoterminal) back to cooked mode.
    /// Returns the client's exit status.
    pub fn restored(&self) -> i32 {
        self.wait("the settings after the exit", |t| text(t).contains("DONE"));
        let t = self.pane.lock();
        let screen = text(&t);
        assert_eq!(
            t.active_screen(),
            Screen::Primary,
            "alternate screen left\n{screen}"
        );
        let m = t.input_modes();
        assert_eq!(m.mouse_tracking, MouseTracking::Off, "mouse\n{screen}");
        assert!(!m.bracketed_paste, "bracketed paste\n{screen}");
        assert!(!m.focus_reporting, "focus events\n{screen}");
        assert_eq!(m.kitty.0, 0, "Kitty keyboard flags\n{screen}");
        assert_eq!(
            t.mode(Mode::Dec(25)),
            crabitty_vt_core::term::ModeState::Set,
            "cursor shown\n{screen}"
        );
        assert_eq!(
            t.mode(Mode::Dec(7)),
            crabitty_vt_core::term::ModeState::Set,
            "autowrap\n{screen}"
        );
        let words: Vec<&str> = screen.split_whitespace().collect();
        for flag in ["icanon", "echo", "isig", "icrnl", "opost"] {
            assert!(words.contains(&flag), "{flag} not restored\n{screen}");
            assert!(!words.contains(&&*format!("-{flag}")), "-{flag}\n{screen}");
        }
        screen
            .lines()
            .find_map(|l| l.trim().strip_prefix("EXITED "))
            .and_then(|c| c.trim().parse().ok())
            .unwrap_or(-1)
    }
}

/// The active rows' text, trailing blanks removed.
pub fn rows(t: &Terminal) -> Vec<String> {
    let g = t.grid();
    (0..t.size().rows)
        .map(|r| {
            g.active_row(r)
                .map(|row| row.text().trim_end().to_owned())
                .unwrap_or_default()
        })
        .collect()
}

fn last_row(t: &Terminal) -> String {
    rows(t).pop().unwrap_or_default()
}

/// History and active rows.
pub fn text(t: &Terminal) -> String {
    let g = t.grid();
    let mut s = String::new();
    for i in 0..g.history_len() {
        if let Some(r) = g.history_row(i) {
            s.push_str(r.text().trim_end());
            s.push('\n');
        }
    }
    for r in rows(t) {
        s.push_str(&r);
        s.push('\n');
    }
    s
}

/// Whether process `pid` runs (not gone, not ended and waiting to be
/// reaped): `/proc` on Linux, the process table on macOS.
pub fn alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|l| {
            l.rfind(')')
                .and_then(|i| l[i + 1..].trim_start().chars().next())
                .is_some_and(|c| c != 'Z' && c != 'X')
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        crabitty_pty::process::facts(pid).is_ok_and(|f| f.is_some_and(|f| !f.ended))
    }
}

/// The parent of process `pid`: `/proc` on Linux, the process table on
/// macOS.
pub fn parent(pid: u32) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        rest.split_ascii_whitespace().nth(1)?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        crabitty_pty::process::facts(pid)
            .ok()
            .flatten()
            .map(|f| f.ppid)
    }
}

/// A program that leaves the terminal session of whoever starts it, then
/// runs the words after it: `setsid(1)` where it is installed (Linux),
/// else Perl's `POSIX::setsid` (macOS has no `setsid` command; it ships
/// Perl). `None` when neither is there.
pub fn setsid_words() -> Option<String> {
    for p in ["/usr/bin/setsid", "/bin/setsid"] {
        if Path::new(p).exists() {
            return Some(p.to_owned());
        }
    }
    Path::new("/usr/bin/perl")
        .exists()
        .then(|| "/usr/bin/perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV or die'".to_owned())
}

/// Whether the pane listed in `pos` (`ls --json --panes`) names its
/// program as `name`, as Linux names it: a `#!` script after the script on
/// both systems. One difference stays: macOS's `/bin/sh` is a small
/// program that runs bash, so a shell started as `sh` is named as the
/// process table names it there (`bash`), never empty.
pub fn program_is(pos: &serde_json::Value, name: &str) -> bool {
    if pos["program"] == name {
        return true;
    }
    #[cfg(target_os = "macos")]
    if name == "sh" {
        let Some(pid) = pos["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) else {
            return false;
        };
        let table = crabitty_pty::process::facts(pid)
            .ok()
            .flatten()
            .and_then(|f| f.name);
        return table.is_some_and(|n| !n.is_empty() && pos["program"] == n.as_str());
    }
    false
}
