//! The launcher's single-instance client end to end (daily-driver spec
//! 10.1, 10.4, 21): the real launcher binary against an instance played
//! by a helper process (this test binary re-executed with
//! `LAUNCH_TEST_ROLE`) that serves the real endpoint through
//! the ipc crate, until the GTK shell serves it itself (work package G).
//!
//! Isolation: every process runs with a cleared environment, a private
//! `XDG_RUNTIME_DIR`, `HOME`, config and cache directory, a made-up
//! `WAYLAND_DISPLAY` that names no socket, no `DISPLAY` and a session bus
//! address that does not exist. When the launcher `exec`s the GTK host,
//! the host cannot reach any display and exits; the tests only watch
//! which program the process became (`/proc/<pid>/exe`) and with which
//! arguments. No window opens anywhere.
//!
//! On macOS every test runs but the two that start the real window app
//! (one execs it, one runs it under a private X server): macOS has no
//! private display a test could give it, so it would open a window on the
//! screen of whoever runs the tests. The macOS window app's own tests
//! cover its start; the launcher's single-instance client and its stub
//! host run here as on Linux.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The private X server wrapper (`scripts/xvfb-private.sh`): the server
/// picks its own display with `-displayfd` and the command starts only once
/// it accepts connections. `xvfb-run -a` raced when several tests (or test
/// binaries) started servers at once: two runs chose one display number,
/// the loser's command ran on the winner's server and died with it.
#[cfg(target_os = "linux")]
const XVFB_PRIVATE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/xvfb-private.sh");

use crabitty_ipc::{InstanceRequest, Listener, Response};

const ROLE: &str = "LAUNCH_TEST_ROLE";
const REPLY: &str = "LAUNCH_TEST_REPLY";
const FAKE_DISPLAY: &str = "wayland-launch-test";

fn target_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
        .and_then(Path::parent)
        .expect("target dir")
        .to_path_buf()
}

fn launcher() -> PathBuf {
    target_dir().join(crabitty_brand::BINARY_NAME)
}

/// `cargo test --workspace` builds every binary; testing this package
/// alone does not build the GTK host.
#[cfg(target_os = "linux")]
fn require_gui() {
    let gui = target_dir().join(crabitty_brand::GUI_BINARY_NAME);
    assert!(
        gui.is_file(),
        "{} missing: build the GTK host package (cargo test --workspace builds it)",
        gui.display()
    );
}

/// Private directories for one test.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    /// Under `/tmp` itself, not `TMPDIR`: a socket address holds at most
    /// 107 bytes, which a long temporary directory would overflow. The
    /// root is private (mode 0700) and removed on drop.
    fn new(name: &str) -> Self {
        let root = Path::new("/tmp").join(format!("launch-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        for d in ["run", "home", "config", "cache"] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(root.join(d))
                .unwrap();
        }
        Self { root }
    }

    fn runtime(&self) -> PathBuf {
        self.root.join("run")
    }

    fn endpoint(&self) -> PathBuf {
        let rt = self.runtime().into_os_string();
        crabitty_ipc::endpoint_from(&move |k| match k {
            "XDG_RUNTIME_DIR" => Some(rt.clone()),
            "WAYLAND_DISPLAY" => Some(FAKE_DISPLAY.into()),
            _ => None,
        })
        .unwrap()
    }

    /// A command with a cleared, private environment.
    fn command(&self, program: &Path) -> Command {
        let mut c = Command::new(program);
        c.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.join("home"))
            .env("XDG_RUNTIME_DIR", self.runtime())
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("WAYLAND_DISPLAY", FAKE_DISPLAY)
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent/session-bus",
            )
            .env("GTK_A11Y", "test")
            .stdin(Stdio::null());
        c
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(
            self.endpoint().parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        );
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A helper process and the `ROLE:` lines it prints.
struct Helper {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Helper {
    fn start(sb: &Sandbox, role: &str, reply: &str) -> Self {
        let mut child = sb
            .command(&std::env::current_exe().unwrap())
            .args([
                "--exact",
                "helper_process",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ROLE, role)
            .env(REPLY, reply)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead as _;
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(at) = line.find("ROLE:") {
                    let _ = tx.send(line[at + 5..].to_owned());
                }
            }
        });
        Self { child, lines }
    }

    fn next(&self, within: Duration) -> Option<String> {
        self.lines.recv_timeout(within).ok()
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-CONT", &self.child.id().to_string()])
            .status();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Not a test of its own: the helper processes' body.
#[test]
fn helper_process() {
    let Some(role) = std::env::var_os(ROLE) else {
        return;
    };
    match role.to_str().unwrap() {
        "instance" => fake_instance(),
        "cache" => write_multiple_mode_cache(),
        "probe" => probe_server_hello(),
        other => panic!("unknown role {other}"),
    }
}

/// Waits (up to 60 s) for the instance at `$LAUNCH_TEST_PROBE` to answer a
/// hello, then hangs up without sending a request (nothing opens). The
/// endpoint exists from before the toolkit starts but is served only after
/// the first frame (spec 10.2); a launch before that waits only
/// `HELLO_TIMEOUT` and then starts its own process, so the windowed test
/// waits for this instead of for the socket file.
fn probe_server_hello() {
    use std::os::unix::net::UnixStream;
    let path = std::env::var_os("LAUNCH_TEST_PROBE").expect("LAUNCH_TEST_PROBE");
    let start = Instant::now();
    let mut conn = UnixStream::connect(&path).expect("connect");
    conn.set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    crabitty_ipc::write_frame(
        &mut conn,
        &crabitty_ipc::ClientHello::current(crabitty_launch::APP_VERSION),
    )
    .expect("hello");
    match crabitty_ipc::read_frame::<crabitty_ipc::ServerHello>(&mut conn) {
        Ok(h) => println!("ROLE:accepted after {:?}: {h:?}", start.elapsed()),
        Err(e) => println!("ROLE:no hello after {:?}: {e}", start.elapsed()),
    }
}

/// Serves the endpoint like a running instance; prints each request.
fn fake_instance() {
    let reply = match std::env::var(REPLY).unwrap_or_default() {
        r if r.starts_with("fail:") => Response::Failed(r[5..].to_owned()),
        _ => Response::Done,
    };
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let wake_tx = Mutex::new(wake_tx);
    let server = Listener::bind()
        .expect("bind")
        .serve(crabitty_launch::APP_VERSION, move || {
            let _ = wake_tx.lock().unwrap().send(());
        })
        .expect("serve");
    let server = Arc::new(Mutex::new(server));
    println!("ROLE:ready");
    while wake_rx.recv().is_ok() {
        let s = server.lock().unwrap();
        while let Some(incoming) = s.try_next() {
            match &incoming.request {
                InstanceRequest::Open(w) => println!(
                    "ROLE:open profile={:?} tab={:?} cwd={:?} token={:?} cmd={:?}",
                    w.profile, w.as_tab, w.working_directory, w.activation_token, w.command
                ),
                InstanceRequest::Activate { .. } => println!("ROLE:activate"),
            }
            incoming.reply(reply.clone());
        }
    }
}

/// A valid startup cache whose configuration says `instance.mode =
/// "multiple"`, for the config sources of this (sandboxed) environment.
fn write_multiple_mode_cache() {
    let mut config = crabitty_config::Config::default();
    config.instance.mode = crabitty_config::model::InstanceMode::Multiple;
    let fingerprint = crabitty_config::Sources::platform_default(None).fingerprint();
    let cache =
        crabitty_core::cache::StartupCache::new(fingerprint, config, [None, None, None, None]);
    let path = crabitty_core::cache::default_path().unwrap();
    crabitty_core::cache::store(&path, &cache).unwrap();
    assert_eq!(
        crabitty_launch::cached_instance_mode(),
        Some(crabitty_config::model::InstanceMode::Multiple)
    );
    println!("ROLE:written");
}

struct Run {
    code: Option<i32>,
    stderr: String,
    took: Duration,
}

fn run_launcher(sb: &Sandbox, args: &[&str], extra_env: &[(&str, &str)]) -> Run {
    let mut c = sb.command(&launcher());
    c.args(args).stdout(Stdio::null()).stderr(Stdio::piped());
    for (k, v) in extra_env {
        c.env(k, v);
    }
    let t = Instant::now();
    let out = c.output().unwrap();
    Run {
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        took: t.elapsed(),
    }
}

/// The launcher, hard-linked into a directory of its own next to a stub
/// GTK host: a shell script that records its process id and arguments in
/// `$HOME/gui-args` and exits. (The launcher looks for the host next to
/// its own resolved path, so a hard link, not a symlink; the directory is
/// inside the target directory so the link stays on one file system.)
fn stub_launcher(sb: &Sandbox) -> PathBuf {
    let dir = target_dir()
        .join("launch-tests")
        .join(sb.root.file_name().unwrap());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join(crabitty_brand::BINARY_NAME);
    if std::fs::hard_link(launcher(), &bin).is_err() {
        std::fs::copy(launcher(), &bin).unwrap();
    }
    let gui = dir.join(crabitty_brand::GUI_BINARY_NAME);
    std::fs::write(
        &gui,
        "#!/bin/sh\nprintf '%s\\n' \"$$\" \"$@\" > \"$HOME/gui-args\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&gui, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// Runs the launcher with the stub host; returns how long until the stub
/// ran and exited, the arguments it got, and the launcher's standard
/// error. Asserts that the stub ran in the launcher's process (`exec`).
fn becomes_gui(sb: &Sandbox, args: &[&str]) -> (Duration, Vec<String>, String) {
    let bin = stub_launcher(sb);
    let record = sb.root.join("home").join("gui-args");
    let _ = std::fs::remove_file(&record);
    let t = Instant::now();
    let child = sb
        .command(&bin)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    let took = t.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let _ = std::fs::remove_dir_all(bin.parent().unwrap());
    let text = std::fs::read_to_string(&record)
        .unwrap_or_else(|_| panic!("the GTK host did not run; stderr: {stderr}"));
    let mut lines = text.lines().map(str::to_owned);
    assert_eq!(
        lines.next().as_deref(),
        Some(pid.to_string().as_str()),
        "exec keeps the process id"
    );
    (took, lines.collect(), stderr)
}

/// The real GTK host: the launcher's process becomes it (same pid).
#[cfg(target_os = "linux")]
#[test]
fn without_an_instance_the_launcher_execs_the_real_gtk_host() {
    require_gui();
    let sb = Sandbox::new("realgui");
    let t = Instant::now();
    let mut child = sb
        .command(&launcher())
        .args(["-e", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut became = false;
    while t.elapsed() < Duration::from_secs(5) && !became {
        became = std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|e| {
            e.to_string_lossy()
                .contains(crabitty_brand::GUI_BINARY_NAME)
        });
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(became, "process {pid} never became the GTK host");
}

#[test]
fn a_second_launch_is_handed_to_the_instance_and_exits_0() {
    let sb = Sandbox::new("handed");
    let inst = Helper::start(&sb, "instance", "done");
    assert_eq!(inst.next(Duration::from_secs(10)).as_deref(), Some("ready"));
    let r = run_launcher(
        &sb,
        &[
            "--tab",
            "--profile",
            "fish",
            "--working-directory",
            "/",
            "-e",
            "echo",
            "a b; rm -rf ~",
        ],
        &[
            ("XDG_ACTIVATION_TOKEN", "tok-1"),
            ("SECRET_FOR_TEST", "must-not-travel"),
        ],
    );
    assert_eq!(r.code, Some(0), "stderr: {}", r.stderr);
    assert!(r.took < Duration::from_secs(1), "{:?}", r.took);
    let line = inst.next(Duration::from_secs(2)).expect("request");
    assert_eq!(
        line,
        r#"open profile=Some("fish") tab=Some(true) cwd=Some("/") token=Some("tok-1") cmd=["echo", "a b; rm -rf ~"]"#
    );
    assert!(!line.contains("must-not-travel"));

    // Without options: the launcher's current directory, no tab flag.
    let r = run_launcher(&sb, &[], &[]);
    assert_eq!(r.code, Some(0), "stderr: {}", r.stderr);
    let line = inst.next(Duration::from_secs(2)).expect("request");
    assert!(
        line.starts_with("open profile=None tab=None cwd=Some("),
        "{line}"
    );
    assert!(line.ends_with("token=None cmd=[]"), "{line}");
}

#[test]
fn a_refusal_is_printed_and_exits_1() {
    let sb = Sandbox::new("refused");
    let inst = Helper::start(&sb, "instance", "fail:no profile named nope");
    assert_eq!(inst.next(Duration::from_secs(10)).as_deref(), Some("ready"));
    let r = run_launcher(&sb, &["--profile", "nope"], &[]);
    assert_eq!(r.code, Some(1));
    assert!(r.stderr.contains("no profile named nope"), "{}", r.stderr);
}

#[test]
fn an_invalid_working_directory_is_refused_by_the_instance() {
    let sb = Sandbox::new("badcwd");
    let inst = Helper::start(&sb, "instance", "done");
    assert_eq!(inst.next(Duration::from_secs(10)).as_deref(), Some("ready"));
    let r = run_launcher(&sb, &["--working-directory", "/nonexistent/dir"], &[]);
    assert_eq!(r.code, Some(1));
    assert!(r.stderr.contains("not a directory"), "{}", r.stderr);
    assert!(
        inst.next(Duration::from_millis(300)).is_none(),
        "never reached the UI"
    );
}

#[test]
fn without_an_instance_the_launcher_becomes_the_gui_with_the_same_arguments() {
    let sb = Sandbox::new("noinst");
    let (took, argv, stderr) = becomes_gui(&sb, &["--tab", "-e", "true"]);
    assert_eq!(argv, ["--tab", "-e", "true"], "stderr: {stderr}");
    assert!(took < Duration::from_secs(1), "{took:?}");
    assert!(!stderr.contains("separate process"), "{stderr}");
}

#[test]
fn a_stopped_instance_makes_the_launch_start_its_own_process_within_1s() {
    let sb = Sandbox::new("sigstop");
    let inst = Helper::start(&sb, "instance", "done");
    assert_eq!(inst.next(Duration::from_secs(10)).as_deref(), Some("ready"));
    let pid = inst.child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-STOP", &pid])
            .status()
            .unwrap()
            .success()
    );
    let (took, argv, stderr) = becomes_gui(&sb, &["-e", "true"]);
    assert!(took < Duration::from_secs(1), "{took:?}");
    assert!(
        took >= crabitty_ipc::HELLO_TIMEOUT - Duration::from_millis(20),
        "{took:?}"
    );
    assert_eq!(argv, ["--new-instance", "-e", "true"]);
    assert!(stderr.contains("starting a separate process"), "{stderr}");
}

#[test]
fn new_instance_bypasses_the_running_instance() {
    let sb = Sandbox::new("bypass");
    let inst = Helper::start(&sb, "instance", "done");
    assert_eq!(inst.next(Duration::from_secs(10)).as_deref(), Some("ready"));
    for args in [
        &["--new-instance", "-e", "true"][..],
        &["-o", "font.size=13", "-e", "true"],
        &["--exit-after", "first-frame", "-e", "true"],
    ] {
        let (took, argv, _) = becomes_gui(&sb, args);
        assert_eq!(argv, args);
        assert!(took < Duration::from_millis(500), "{args:?}: {took:?}");
    }
    assert!(
        inst.next(Duration::from_millis(300)).is_none(),
        "no request reached the instance"
    );
}

#[test]
fn instance_mode_multiple_in_the_startup_cache_bypasses_the_instance() {
    let sb = Sandbox::new("multiple");
    let cache = Helper::start(&sb, "cache", "");
    assert_eq!(
        cache.next(Duration::from_secs(10)).as_deref(),
        Some("written")
    );
    let inst = Helper::start(&sb, "instance", "done");
    assert_eq!(inst.next(Duration::from_secs(10)).as_deref(), Some("ready"));
    let (_, argv, _) = becomes_gui(&sb, &["-e", "true"]);
    assert_eq!(argv, ["-e", "true"]);
    assert!(inst.next(Duration::from_millis(300)).is_none());
}

#[test]
fn an_untrusted_endpoint_directory_is_never_used() {
    let sb = Sandbox::new("untrusted");
    let dir = sb.endpoint().parent().unwrap().to_path_buf();
    std::fs::DirBuilder::new().mode(0o755).create(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_, argv, stderr) = becomes_gui(&sb, &["-e", "true"]);
    assert_eq!(argv, ["--new-instance", "-e", "true"]);
    assert!(
        stderr.contains("not owned by this user") || stderr.contains("mode"),
        "{stderr}"
    );
}

#[test]
fn local_commands_never_contact_an_instance() {
    let sb = Sandbox::new("local");
    let inst = Helper::start(&sb, "instance", "done");
    assert_eq!(inst.next(Duration::from_secs(10)).as_deref(), Some("ready"));
    let v = run_launcher(&sb, &["--version"], &[]);
    assert_eq!(v.code, Some(0));
    let h = run_launcher(&sb, &["--help"], &[]);
    assert_eq!(h.code, Some(0));
    let t = run_launcher(&sb, &["+terminfo"], &[]);
    assert_eq!(t.code, Some(0), "{}", t.stderr);
    let i = run_launcher(&sb, &["+import-theme", "/nonexistent/x.conf"], &[]);
    assert_eq!(i.code, Some(1));
    let bad = run_launcher(&sb, &["--bogus"], &[]);
    assert_eq!(bad.code, Some(2));
    assert!(inst.next(Duration::from_millis(300)).is_none());
}

/// `+terminfo` prints the embedded source on standard output;
/// `+import-theme` writes into the private config directory's theme
/// directory, prints the file and what was not mapped, refuses to replace
/// without `--force`, and exits 1 on a bad file. Neither starts a GUI.
#[test]
fn terminfo_and_import_theme_from_the_command_line() {
    let sb = Sandbox::new("plus-commands");
    let out = sb.command(&launcher()).arg("+terminfo").output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        crabitty_core::env::TERMINFO_SOURCE
    );

    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../theme/tests/fixtures/kelp.ghostty");
    let import = |extra: &[&str]| {
        let mut c = sb.command(&launcher());
        c.arg("+import-theme").arg(&fixture).args(extra);
        c.output().unwrap()
    };
    let first = import(&["--name", "kelp-cli"]);
    let stdout = String::from_utf8_lossy(&first.stdout).into_owned();
    assert_eq!(
        first.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let theme = sb
        .root
        .join("config")
        .join(crabitty_brand::DIR_NAME)
        .join("themes")
        .join("kelp-cli.toml");
    assert!(theme.is_file(), "{stdout}");
    assert!(stdout.contains("kelp-cli.toml"), "{stdout}");
    let again = import(&["--name", "kelp-cli"]);
    assert_eq!(again.status.code(), Some(1), "no --force: not replaced");
    let forced = import(&["--name", "kelp-cli", "--force"]);
    assert_eq!(forced.status.code(), Some(0));
    let bad = import(&["--name", "Not A Name"]);
    assert_eq!(bad.status.code(), Some(1));
}

/// The real GTK host as the instance: a first launch under Xvfb serves the
/// endpoint, a second launch opens a second window in it and exits 0;
/// `xdotool` then counts two windows of the first process. Both run a
/// `sleep`, so neither window has closed when they are counted.
///
/// Under Xvfb the endpoint is keyed by `DISPLAY` (which the private server picks),
/// not by the sandbox's made-up `WAYLAND_DISPLAY`, so the script waits for
/// any instance socket in the sandbox's endpoint directory.
#[cfg(target_os = "linux")]
#[test]
fn second_launch_opens_a_window_in_the_first_process_under_xvfb() {
    require_gui();
    for tool in ["Xvfb", "xauth", "xdotool"] {
        let found = std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()));
        if !found {
            eprintln!("SKIPPED: {tool} not installed");
            return;
        }
    }
    let sb = Sandbox::new("xvfb2");
    let script = r#"set -u
"$BIN" -e sh -c 'sleep 120' & first=$!
up() { for s in "$SOCKDIR"/instance-*.sock; do [ -S "$s" ] && sock=$s && return 0; done; return 1; }
sock=
i=0; while ! up && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done
up && echo "socket after $i polls" || echo "no socket after 60 s"
LAUNCH_TEST_PROBE=$sock LAUNCH_TEST_ROLE=probe "$PROBE" --exact helper_process --nocapture --test-threads=1 2>&1 | grep 'ROLE:'
"$BIN" -e sh -c 'sleep 120'; echo "second=$?"
i=0; n=0
while [ $i -lt 300 ]; do
  n=$(xdotool search --onlyvisible --pid $first 2>/dev/null | wc -l)
  [ "$n" -ge 2 ] && break
  sleep 0.1; i=$((i+1))
done
echo "windows=$n"
kill $first || echo "the first process had already exited""#;
    let sockdir = sb.endpoint().parent().unwrap().to_path_buf();
    let out = sb
        .command(Path::new(XVFB_PRIVATE))
        .env_remove("WAYLAND_DISPLAY")
        .env("GDK_BACKEND", "x11")
        .env("BIN", launcher())
        .env("PROBE", std::env::current_exe().unwrap())
        .env("SOCKDIR", sockdir)
        .args(["-s", "-screen 0 1280x800x24", "sh", "-c", script])
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("second=0"), "{text}");
    assert!(text.contains("windows=2"), "{text}");
}
