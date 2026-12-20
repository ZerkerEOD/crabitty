//! Live-upgrade tests (spec 4.4; WP-UPGRADE), with real binaries: the
//! session executable cargo built (`testing::built_binary`; the tests skip
//! with a message when it is not built, e.g. `cargo test -p` alone) runs
//! the old daemon in a private root (home, XDG directories, socket through
//! `<P>_SESSIOND_SOCKET`, `/bin/sh` panes), `daemon --upgrade` asks it to
//! hand over, and the real client library is attached across the
//! take-over. The daemons are not dumpable, so what the tests need from
//! inside them comes from their logs, who holds the endpoint
//! (`testing::endpoint_holder`: `/proc/locks` on Linux, the socket's peer
//! on macOS) and the debug-build descriptor report. Linux and macOS; the
//! last test runs the daemon as a launchd job of its own (macOS).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crabitty_core::layout::PaneId as CorePaneId;
use crabitty_core::session::{ConnectionState, LayoutView, SessionLink, SessionUpdate};
use crabitty_core::{Pane, Waker};
use crabitty_session_client::{
    AttachKind, AttachRequest, AttachedSession, Connection, Dialer, HelloOptions, Timing,
    TransportEvents,
};
use crabitty_session_proto::intent::{Intent, Launch};
use crabitty_session_proto::msg::{ClientKind, SessionTarget};
use crabitty_session_transport::{Autostart, Endpoint, Transport, TransportError, connect_local};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::snapshot::SaveOptions;

use super::wire::{self, Msg};

const T: Duration = Duration::from_secs(30);
const FULL: SaveOptions = SaveOptions { history_rows: None };

fn binary() -> Option<PathBuf> {
    let b = crate::testing::built_binary(crabitty_brand::SESSION_BINARY_NAME);
    if b.is_none() {
        eprintln!(
            "skipped: {} is not built (cargo build --workspace --bins)",
            crabitty_brand::SESSION_BINARY_NAME
        );
    }
    b
}

fn private(p: &Path) {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .unwrap();
}

/// A private root and its daemons.
struct Root {
    dir: PathBuf,
    bin: PathBuf,
    socket: PathBuf,
    old: Option<Child>,
    extra_env: Vec<(String, String)>,
    /// Every daemon of the root (the old one, each new one), stopped when
    /// the root is dropped.
    daemons: crate::testing::DaemonGuard,
}

impl Root {
    fn new(bin: PathBuf) -> Self {
        let dir = crate::testing::private_root().unwrap();
        for sub in ["home", "config", "state", "data", "cache", "run", "s"] {
            private(&dir.join(sub));
        }
        let cfg = dir.join("config").join(crabitty_brand::DIR_NAME);
        private(&cfg);
        std::fs::write(
            cfg.join("config.toml"),
            "shell.program = \"/bin/sh\"\nshell_integration.enabled = false\n\
             [notify]\ndefault_rules = false\n",
        )
        .unwrap();
        let socket = dir
            .join("s")
            .join(format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME));
        Self {
            daemons: crate::testing::DaemonGuard::new(Endpoint {
                path: socket.clone(),
            }),
            socket,
            dir,
            bin,
            old: None,
            extra_env: Vec::new(),
        }
    }

    fn env(&self) -> Vec<(String, String)> {
        let d = |s: &str| self.dir.join(s).display().to_string();
        let p = crabitty_brand::ENV_PREFIX;
        let mut v = vec![
            ("HOME".into(), d("home")),
            ("XDG_CONFIG_HOME".into(), d("config")),
            ("XDG_STATE_HOME".into(), d("state")),
            ("XDG_DATA_HOME".into(), d("data")),
            ("XDG_CACHE_HOME".into(), d("cache")),
            ("XDG_RUNTIME_DIR".into(), d("run")),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("TERM".into(), "xterm-256color".into()),
            ("LANG".into(), "C.UTF-8".into()),
            ("SHELL".into(), "/bin/sh".into()),
            (
                format!("{p}_SESSIOND_SOCKET"),
                self.socket.display().to_string(),
            ),
            (
                format!("{p}_TEST_UPGRADE_FAIL_FILE"),
                self.dir.join("fail").display().to_string(),
            ),
            (
                format!("{p}_TEST_UPGRADE_FDS"),
                self.dir.join("fds").display().to_string(),
            ),
        ];
        v.extend(self.extra_env.iter().cloned());
        v
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.bin);
        c.env_clear()
            .envs(self.env())
            .args(args)
            .current_dir(self.dir.join("home"))
            .stdin(Stdio::null());
        c
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint {
            path: self.socket.clone(),
        }
    }

    fn start(&mut self) {
        let log = std::fs::File::create(self.dir.join("daemon.log")).unwrap();
        let child = self
            .command(&["daemon", "--foreground"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        self.daemons.track(child.id());
        self.old = Some(child);
        let e = self.endpoint();
        eventually("the daemon answers", || {
            connect_local(&e, Autostart::Never).is_ok() && super::request_path(&e).exists()
        });
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default()
    }

    fn fail_at(&self, step: &str) {
        std::fs::write(self.dir.join("fail"), step).unwrap();
    }

    /// `daemon --upgrade`.
    fn upgrade(&self) -> Result<String, String> {
        let out = self
            .command(&["daemon", "--upgrade"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // Whoever holds the endpoint now (the new daemon, or the old one).
        let _ = self.daemons.holder();
        if out.status.success() {
            self.daemons.track(new_daemon_pid(&text));
            Ok(text)
        } else {
            Err(text)
        }
    }

    /// The process holding the endpoint.
    fn holder(&self) -> Option<u32> {
        self.daemons.holder()
    }

    /// The end of a test: every daemon of this root stops on `SIGTERM`
    /// and none is left.
    fn finish(mut self) {
        self.daemons.assert_all_stop(T);
        if let Some(mut c) = self.old.take() {
            let _ = c.wait();
        }
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        // Every daemon of this root (the old one, a new one) is stopped
        // (SIGTERM, then SIGKILL), also when the test failed; their panes
        // end with them.
        let killed = self.daemons.stop(Duration::from_secs(5));
        if !killed.is_empty() {
            eprintln!("daemons {killed:?} needed SIGKILL: {}", self.log());
        } else if std::thread::panicking() {
            eprintln!("the daemons' log: {}", self.log());
        }
        if let Some(mut c) = self.old.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn eventually(what: &str, f: impl Fn() -> bool) {
    let until = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < until, "{what}: not within {T:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "linux")]
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        !s.rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z')
    })
}

#[cfg(target_os = "linux")]
fn ppid(pid: u32) -> Option<u32> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    s.rsplit(')')
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// The live child processes of `parent` (from every `/proc/<pid>/stat`).
#[cfg(target_os = "linux")]
fn children(parent: u32) -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&p| ppid(p) == Some(parent) && alive(p))
        .collect()
}

/// macOS: runs and has not ended (a zombie cannot be read at all there).
#[cfg(target_os = "macos")]
fn alive(pid: u32) -> bool {
    crabitty_pty::process::facts(pid).is_ok_and(|f| f.is_some_and(|f| !f.ended))
}

#[cfg(target_os = "macos")]
fn ppid(pid: u32) -> Option<u32> {
    crabitty_pty::process::facts(pid)
        .ok()
        .flatten()
        .map(|f| f.ppid)
}

/// macOS: the live child processes of `parent` (from the process list).
#[cfg(target_os = "macos")]
fn children(parent: u32) -> Vec<u32> {
    crabitty_pty::process::all_pids()
        .unwrap_or_default()
        .into_iter()
        .filter(|&p| ppid(p) == Some(parent) && alive(p))
        .collect()
}

// ------------------------------------------------------------------- client

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

struct Dial(Endpoint);

impl Dialer for Dial {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        connect_local(&self.0, Autostart::Never)
    }
}

#[derive(Default)]
struct Seen {
    lost: AtomicUsize,
    restored: AtomicUsize,
}

impl TransportEvents for Seen {
    fn lost(&self, _: &str, _: Option<&str>) {
        self.lost.fetch_add(1, Ordering::Relaxed);
    }
    fn restored(&self, _: u64) {
        self.restored.fetch_add(1, Ordering::Relaxed);
    }
}

struct Client {
    link: AttachedSession,
    panes: BTreeMap<CorePaneId, Box<Pane>>,
    view: Option<Box<LayoutView>>,
    seen: Arc<Seen>,
}

impl Client {
    fn attach(r: &Root, new: bool) -> Self {
        Self::attach_named(r, "up", new)
    }

    fn attach_named(r: &Root, name: &str, new: bool) -> Self {
        let timing = Timing {
            hello: Duration::from_secs(5),
            request: Duration::from_secs(20),
            ping_after: Duration::from_secs(2),
            lost_after: Duration::from_secs(6),
            backoff_first: Duration::from_millis(20),
            backoff_max: Duration::from_millis(200),
            prompt_expiry: Duration::from_secs(5),
        };
        let mut c = Connection::dial(
            Arc::new(Dial(r.endpoint())),
            HelloOptions::new(ClientKind::Gui, "0.0.0"),
            timing,
        )
        .expect("hello");
        let seen = Arc::new(Seen::default());
        c.set_transport_events(seen.clone());
        let kind = if new {
            AttachKind::New {
                name: Some(name.into()),
                launch: Launch::default(),
                size: None,
            }
        } else {
            AttachKind::Existing(SessionTarget::Name(name.into()))
        };
        let link = c
            .attach(
                AttachRequest {
                    kind,
                    params: crate::testing::attach_params(100, 30),
                    detach_others: false,
                },
                Arc::new(NoWake),
            )
            .expect("attach");
        let mut me = Self {
            link,
            panes: BTreeMap::new(),
            view: None,
            seen,
        };
        me.wait("a pane", |c| !c.panes.is_empty());
        me
    }

    fn pump(&mut self) {
        for u in self.link.take_updates() {
            match u {
                SessionUpdate::Layout(v) => self.view = Some(v),
                SessionUpdate::PaneAdded { pane, handle } => {
                    self.panes.insert(pane, handle);
                }
                SessionUpdate::PaneGone { pane, .. } => {
                    self.panes.remove(&pane);
                }
                _ => {}
            }
        }
    }

    fn wait(&mut self, what: &str, f: impl Fn(&Self) -> bool) {
        let until = Instant::now() + T;
        loop {
            self.pump();
            if f(self) {
                return;
            }
            assert!(
                Instant::now() < until,
                "{what}: not within {T:?}; state {:?}; text {:?}",
                self.link.info().state,
                self.text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn pane(&self) -> &Pane {
        self.panes.values().next().expect("a pane")
    }

    fn text(&self) -> String {
        self.panes
            .values()
            .next()
            .map_or_else(String::new, |p| text(&p.lock()))
    }

    fn type_(&self, s: &str) {
        self.pane().write(s.as_bytes().to_vec());
    }

    fn connected(&self) -> bool {
        matches!(self.link.info().state, ConnectionState::Connected { .. })
    }

    /// The tabs of the last layout the link posted.
    fn tabs(&self) -> usize {
        self.view.as_ref().map_or(0, |v| v.layout.tabs().len())
    }

    /// The revision of the last layout the link posted.
    fn rev(&self) -> u64 {
        self.view.as_ref().map_or(0, |v| v.rev)
    }

    /// Waits until the screen shows `needle` and returns the text.
    fn wait_text(&mut self, needle: &str) -> String {
        self.wait(&format!("{needle:?} on the screen"), |c| {
            c.text().contains(needle)
        });
        self.text()
    }

    /// The pane's full state, all history paged in.
    fn full(&mut self) -> crabitty_vt_core::snapshot::SavedState {
        let core = *self.panes.keys().next().expect("a pane");
        self.link.want_history(core, 0);
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            self.pump();
            std::thread::sleep(Duration::from_millis(20));
        }
        self.pane().lock().save_state(&FULL)
    }
}

fn text(t: &Terminal) -> String {
    let g = t.grid();
    let mut s = String::new();
    for i in 0..g.history_len() {
        if let Some(r) = g.history_row(i) {
            s.push_str(r.text().trim_end());
            s.push('\n');
        }
    }
    for r in 0..t.size().rows {
        if let Some(row) = g.active_row(r) {
            s.push_str(row.text().trim_end());
        }
        s.push('\n');
    }
    s
}

/// The number after `key=` in the newest line that has one.
fn value(text: &str, key: &str) -> Option<u32> {
    text.lines().rev().find_map(|l| {
        let at = l.find(key)?;
        let digits: String = l[at + key.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    })
}

/// The shell's pid, asked through the pane.
fn shell_pid(c: &mut Client, tag: &str) -> u32 {
    c.type_(&format!("echo {tag}=$$\n"));
    c.wait(&format!("{tag} printed"), |c| {
        value(&c.text(), &format!("{tag}=")).is_some()
    });
    value(&c.text(), &format!("{tag}=")).unwrap()
}

fn new_daemon_pid(answer: &str) -> u32 {
    answer
        .split_whitespace()
        .rev()
        .filter_map(|w| w.trim_end_matches(['.', '\n']).parse().ok())
        .next()
        .unwrap_or_else(|| panic!("no pid in {answer:?}"))
}

fn waited_old(r: &mut Root) {
    let mut c = r.old.take().expect("the old daemon");
    let until = Instant::now() + T;
    loop {
        if let Some(s) = c.try_wait().unwrap() {
            assert!(s.success(), "the old daemon exited with {s}: {}", r.log());
            return;
        }
        assert!(
            Instant::now() < until,
            "the old daemon did not exit: {}",
            r.log()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// --------------------------------------------------------------------- tests

/// Spec 4.4: a take-over with a live shell keeps its process, input queued
/// for it (more than the PTY holds, written by the old daemon's writer
/// only in part) arrives whole, its output continues, and a client that
/// was attached before resumes against the new daemon with a mirror equal
/// to a fresh attachment's (the new daemon's engine exactly).
#[test]
fn a_take_over_keeps_the_shells_and_the_clients_resume() {
    let Some(bin) = binary() else { return };
    let mut r = Root::new(bin);
    r.start();
    let old_pid = r.holder().expect("the old daemon holds the endpoint");
    let mut c = Client::attach(&r, true);
    let pid = shell_pid(&mut c, "pid");
    c.type_("echo before-$((20+1))\n");
    c.wait_text("before-21");
    // The shell stops reading; 64 KiB of input waits, most of it in the
    // daemon's writer queue (the PTY holds about 4 KiB). The count is
    // written as a product, so that only `wc`'s answer puts "65536" on
    // the screen: with the number in the command itself, the wait below
    // was over at once, the next line was typed while `head` still read,
    // and `head` took it with its last read (seen twice on slow machines:
    // "again printed: not within 30s").
    c.type_("stty raw -echo; sleep 2; head -c $((16*4096)) | wc -c; stty sane\n");
    std::thread::sleep(Duration::from_millis(300));
    for _ in 0..16 {
        c.pane().write(vec![b'x'; 4096]);
    }
    std::thread::sleep(Duration::from_millis(300));

    let answer = r
        .upgrade()
        .unwrap_or_else(|e| panic!("upgrade: {e}\nlog: {}", r.log()));
    let new_pid = new_daemon_pid(&answer);
    assert_ne!(new_pid, old_pid);
    waited_old(&mut r);
    assert_eq!(
        r.holder(),
        Some(new_pid),
        "the new daemon holds the endpoint"
    );

    // Nothing typed was lost: all 65536 bytes reached `head`.
    c.wait("the client resumed", |c| {
        c.connected() && c.seen.restored.load(Ordering::Relaxed) > 0
    });
    c.wait_text("65536");
    // `stty sane` has run and the shell is at its prompt again.
    c.wait("the prompt after the count", |c| {
        let t = c.text();
        let t = t.trim_end();
        t.ends_with('$') || t.ends_with('#')
    });
    // Same shell, no longer the old daemon's child; output continues.
    assert!(alive(pid));
    assert_ne!(ppid(pid), Some(old_pid));
    assert_eq!(shell_pid(&mut c, "again"), pid);
    c.type_("echo after-$((6*7))\n");
    c.wait_text("after-42");
    let mine = c.full();
    let mut fresh = Client::attach(&r, false);
    fresh.wait_text("after-42");
    let theirs = fresh.full();
    assert_eq!(
        mine, theirs,
        "the resumed mirror equals the daemon's engine"
    );
    drop((c, fresh));
    r.finish();
}

/// A window attached across a take-over still follows the session's
/// layout. The new daemon keeps the epoch (clients resume), and a client
/// uses a document only when its revision is above the last one it used
/// in that epoch, so the taken-over session continues its revisions. A
/// session that started over at 1 left every attached window with the
/// layout from before the upgrade: the daemon selected and opened tabs,
/// the window showed none of it (found 2026-12-20).
#[test]
fn a_window_attached_across_a_take_over_still_follows_the_layout() {
    let Some(bin) = binary() else { return };
    let mut r = Root::new(bin);
    r.start();
    let mut c = Client::attach(&r, true);
    // Revisions well above a new session's first ones.
    for n in 2..=4 {
        let _ = c.link.send_intent(Intent::NewTab(Launch::default()));
        c.wait("a new tab", |c| c.tabs() == n);
    }
    let before = c.rev();
    assert!(before >= 4, "revision {before}");

    let answer = r
        .upgrade()
        .unwrap_or_else(|e| panic!("upgrade: {e}\nlog: {}", r.log()));
    let _ = new_daemon_pid(&answer);
    waited_old(&mut r);
    c.wait("the client resumed", |c| {
        c.connected() && c.seen.restored.load(Ordering::Relaxed) > 0
    });

    let _ = c.link.send_intent(Intent::NewTab(Launch::default()));
    c.wait("the tab opened after the take-over shows", |c| {
        c.tabs() == 5
    });
    // The daemon's own count went on: a window of a build that cannot
    // start over (every build before this one) follows it too.
    let after = c.rev();
    assert!(
        after > before,
        "the session's revisions continue: {before} before, {after} after"
    );
    // A window attaching now sees the same tabs.
    let mut fresh = Client::attach(&r, false);
    fresh.wait("the layout", |c| c.tabs() == 5);
    drop((c, fresh));
    r.finish();
}

/// Device and inode of the file at `p` (not followed).
fn file_id(p: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::symlink_metadata(p).unwrap();
    (m.dev(), m.ino())
}

/// What an install does to the program: a fresh copy of `built` written
/// beside `program` and renamed over it (a new file, the old one's name
/// removed), as package managers and the install scripts do.
fn install_copy(built: &Path, program: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let part = program.with_extension("part");
    std::fs::copy(built, &part).unwrap();
    std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::rename(&part, program).unwrap();
}

/// The file process `pid` reported it runs (`binary::own_executable` in a
/// debug build writes `<pid> <device> <inode>` to the file
/// `<P>_TEST_UPGRADE_EXE` names, at each daemon's start).
fn reported_file(r: &Root, pid: u32) -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(r.dir.join("exe")).ok()?;
    text.lines().rev().find_map(|l| {
        let mut w = l.split_whitespace().map(str::parse::<u64>);
        match (w.next(), w.next(), w.next()) {
            (Some(Ok(p)), Some(Ok(dev)), Some(Ok(ino))) if p == u64::from(pid) => Some((dev, ino)),
            _ => None,
        }
    })
}

/// The case the update notice is for: the daemon was started from its
/// program file, an install then replaced that file (a new file renamed
/// over the name) while the daemon kept running, and an upgrade is asked.
/// The new daemon must run the installed file (Linux: the file it runs,
/// by device and inode; macOS: the file at the path it was started by,
/// which the old daemon checked again after the hello), and the session's
/// shell must survive with its process id. Broken, this shows the upgrade
/// refused because the old file's name is gone, the new daemon running
/// the old file, or the shell lost. Linux and macOS (Windows: the
/// requester starts the installed program itself, `win.rs`).
#[test]
fn an_upgrade_after_an_install_runs_the_installed_program_and_keeps_the_shell() {
    let Some(built) = binary() else { return };
    let mut r = Root::new(built.clone());
    // The daemon's own copy of the program, in a folder of the root, by
    // its real path (`/tmp` is a link on macOS, which the check refuses).
    let folder = r.dir.canonicalize().unwrap().join("bin");
    private(&folder);
    let program = folder.join(crabitty_brand::SESSION_BINARY_NAME);
    install_copy(&built, &program);
    let me = rustix::process::geteuid().as_raw();
    if let Err(e) = super::binary::verify(&program, me, &super::binary::record_start(&program)) {
        eprintln!("skipped: the private root is not a trusted place for a program here: {e}");
        return;
    }
    r.bin = program.clone();
    r.extra_env.push((
        format!("{}_TEST_UPGRADE_EXE", crabitty_brand::ENV_PREFIX),
        r.dir.join("exe").display().to_string(),
    ));
    r.start();
    let old_pid = r.holder().expect("the old daemon holds the endpoint");
    let before = file_id(&program);
    let Some(started_with) = reported_file(&r, old_pid) else {
        eprintln!("skipped: the daemon reports no program file (release build)");
        return;
    };
    assert_eq!(started_with, before, "the old daemon runs the private copy");
    let mut c = Client::attach(&r, true);
    let pid = shell_pid(&mut c, "pid");
    c.type_("echo before-$((20+1))\n");
    c.wait_text("before-21");

    // The install, while the daemon runs.
    install_copy(&built, &program);
    let after = file_id(&program);
    assert_ne!(after, before, "the install made a new file");

    let answer = r
        .upgrade()
        .unwrap_or_else(|e| panic!("upgrade after an install: {e}\nlog: {}", r.log()));
    let new_pid = new_daemon_pid(&answer);
    assert_ne!(new_pid, old_pid);
    waited_old(&mut r);
    assert_eq!(
        r.holder(),
        Some(new_pid),
        "the new daemon holds the endpoint"
    );
    eventually("the new daemon reports its program file", || {
        reported_file(&r, new_pid).is_some()
    });
    assert_eq!(
        reported_file(&r, new_pid),
        Some(after),
        "the new daemon runs the installed file, not the one it replaced\nlog: {}",
        r.log()
    );

    c.wait("the client resumed", Client::connected);
    assert!(alive(pid), "the shell runs");
    assert_eq!(shell_pid(&mut c, "again"), pid, "the same shell");
    c.type_("echo after-$((6*7))\n");
    c.wait_text("after-42");
    drop(c);
    r.finish();
}

/// Spec 4.4: an engine of another conformance revision (the old daemon
/// reports one, debug builds) is restored in display mode, then parsing
/// resumes: the screen survives and new output is parsed.
#[test]
fn a_take_over_across_engine_revisions_goes_through_display_mode() {
    let Some(bin) = binary() else { return };
    let mut r = Root::new(bin);
    r.extra_env.push((
        format!("{}_TEST_UPGRADE_REV", crabitty_brand::ENV_PREFIX),
        (crabitty_vt_core::CONFORMANCE_REV + 100).to_string(),
    ));
    r.start();
    let mut c = Client::attach(&r, true);
    c.type_("echo old-$((3*3))\n");
    c.wait_text("old-9");
    let answer = r
        .upgrade()
        .unwrap_or_else(|e| panic!("upgrade: {e}\nlog: {}", r.log()));
    let _ = new_daemon_pid(&answer);
    waited_old(&mut r);
    eventually("the new daemon says it used display mode", || {
        r.log().contains("display mode")
    });
    c.wait("the client resumed", Client::connected);
    c.wait_text("old-9");
    c.type_("echo new-$((4*4))\n");
    c.wait_text("new-16");
    drop(c);
    r.finish();
}

/// Spec 4.4: a failure at any hand-over step leaves the old daemon serving
/// (same process, same shell, the client back), and the next attempt
/// succeeds.
#[test]
fn a_failure_at_each_step_leaves_the_old_daemon_serving() {
    let Some(bin) = binary() else { return };
    let mut r = Root::new(bin);
    r.start();
    let old_pid = r.holder().unwrap();
    let mut c = Client::attach(&r, true);
    let pid = shell_pid(&mut c, "pid");
    let steps = [
        "spawn", "hello", "manifest", "quiesce", "pane", "ready", "commit", "bind",
    ];
    for (i, step) in steps.iter().enumerate() {
        r.fail_at(step);
        let before = children(old_pid);
        let e = r.upgrade().expect_err(step);
        assert!(!e.is_empty(), "{step}");
        assert_eq!(r.holder(), Some(old_pid), "{step}: the old daemon serves");
        assert!(r.old.as_mut().unwrap().try_wait().unwrap().is_none());
        // The failed new daemon (the old one's child the upgrade started)
        // exits on its own.
        let failed: Vec<u32> = children(old_pid)
            .into_iter()
            .filter(|p| !before.contains(p))
            .collect();
        for &p in &failed {
            r.daemons.track(p);
        }
        eventually(&format!("{step}: the failed new daemon exits"), || {
            failed.iter().all(|&p| !alive(p))
        });
        c.wait(&format!("{step}: the client is back"), Client::connected);
        let tag = format!("alive{i}");
        assert_eq!(shell_pid(&mut c, &tag), pid, "{step}: same shell");
    }
    std::fs::write(r.dir.join("fail"), "").unwrap();
    let answer = r
        .upgrade()
        .unwrap_or_else(|e| panic!("upgrade: {e}\nlog: {}", r.log()));
    let new_pid = new_daemon_pid(&answer);
    waited_old(&mut r);
    assert_eq!(r.holder(), Some(new_pid));
    c.wait("the client resumed", Client::connected);
    assert_eq!(shell_pid(&mut c, "finally"), pid);
    drop(c);
    r.finish();
}

/// The hand-over channel refuses every peer but the daemon of the
/// endpoint: a `--take-over` started by another process (here the test,
/// with its own socketpair) exits without a hello and without touching
/// the endpoint; one without a channel refuses to start; the old side
/// refuses a hello from anyone but its child.
#[test]
fn a_hostile_peer_on_the_hand_over_channel_is_refused() {
    use std::os::fd::OwnedFd;
    let hello = |pid| {
        Msg::Hello(wire::Hello {
            magic: wire::MAGIC,
            version: wire::VERSION,
            pid,
            app_version: String::new(),
            conformance_rev: 0,
            saved_state_version: 0,
        })
    };
    assert!(super::run::check_hello(&hello(42), 42).is_ok());
    assert!(super::run::check_hello(&hello(43), 42).is_err());
    let mut other = match hello(42) {
        Msg::Hello(h) => h,
        _ => unreachable!(),
    };
    other.version += 1;
    assert!(super::run::check_hello(&Msg::Hello(other), 42).is_err());
    assert!(super::run::check_hello(&Msg::Ready, 42).is_err());

    let Some(bin) = binary() else { return };
    let mut r = Root::new(bin);
    r.start();
    let old_pid = r.holder().unwrap();
    // A take-over whose channel is the test's.
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    let theirs: OwnedFd = theirs.into();
    let mut cmd = r.command(&["daemon", "--detach", "--take-over"]);
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    let child = crabitty_pty::handover::spawn_with_channel(&mut cmd, &theirs, None).unwrap();
    drop(theirs);
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("refused"), "{err}");
    let ch = super::wire::Channel::new(ours);
    ch.set_deadline(Some(Duration::from_secs(5))).unwrap();
    assert!(ch.recv().is_err(), "no hello to a stranger");
    // Without a channel at all.
    let out = r
        .command(&["daemon", "--take-over"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        r.holder(),
        Some(old_pid),
        "the running daemon was not disturbed"
    );
    assert!(connect_local(&r.endpoint(), Autostart::Never).is_ok());
    r.finish();
}

#[cfg(target_os = "linux")]
fn fd_kinds(list: &str) -> BTreeMap<String, usize> {
    let mut m = BTreeMap::new();
    for l in list.lines() {
        let Some((_, t)) = l.split_once(' ') else {
            continue;
        };
        if t.starts_with("/proc/") {
            // The listing's own directory.
            continue;
        }
        let kind = if t.contains("/outbox/") {
            // The delivery journal's current segment (numbered).
            "outbox".to_owned()
        } else if t.starts_with("socket:") {
            "socket".to_owned()
        } else if t.starts_with("pipe:") {
            "pipe".to_owned()
        } else if t.ends_with("ptmx") {
            // `/dev/ptmx`, or `/dev/pts/ptmx` where it is a link.
            "ptmx".to_owned()
        } else if t.starts_with("/dev/pts/") {
            "pts".to_owned()
        } else if t.contains("[pidfd]") || t.starts_with("pidfd:") {
            "pidfd".to_owned()
        } else {
            t.to_owned()
        };
        *m.entry(kind).or_default() += 1;
    }
    m
}

/// No descriptor leaks: the new daemon holds what a freshly started daemon
/// holds plus, per taken-over pane, its master (reader, writer, control),
/// its pidfd and two gate eventfds, and nothing of the hand-over (channel,
/// start lock); the shell holds only its terminal. Linux (pidfds,
/// eventfds and `/proc`).
#[cfg(target_os = "linux")]
#[test]
fn no_descriptor_leaks_into_the_new_daemon_or_a_pane() {
    let Some(bin) = binary() else { return };
    let mut r = Root::new(bin);
    r.start();
    let fresh = std::fs::read_to_string(r.dir.join("fds")).unwrap_or_default();
    if fresh.is_empty() {
        eprintln!("skipped: no descriptor report (release build)");
        return;
    }
    let mut c = Client::attach(&r, true);
    let pid = shell_pid(&mut c, "pid");
    std::fs::remove_file(r.dir.join("fds")).unwrap();
    let answer = r
        .upgrade()
        .unwrap_or_else(|e| panic!("upgrade: {e}\nlog: {}", r.log()));
    let _ = new_daemon_pid(&answer);
    waited_old(&mut r);
    eventually("the new daemon reports its descriptors", || {
        r.dir.join("fds").exists()
    });
    let after = std::fs::read_to_string(r.dir.join("fds")).unwrap();
    let mut want = fd_kinds(&fresh);
    *want.entry("ptmx".into()).or_default() += 3;
    *want.entry("pidfd".into()).or_default() += 1;
    *want.entry("anon_inode:[eventfd]".into()).or_default() += 2;
    assert_eq!(
        fd_kinds(&after),
        want,
        "fresh:\n{fresh}\nafter the take-over:\n{after}"
    );
    assert!(!after.contains("start.lock"), "{after}");
    // The shell: its terminal only. That is its pane's `/dev/pts/N` and,
    // where the shell opens it for job control (dash does, so `/bin/sh` on
    // Debian and Ubuntu), `/dev/tty`, which names the controlling terminal
    // of the process that opened it; so the shell's controlling terminal
    // must be that same pane terminal.
    let mut pts = std::collections::BTreeSet::new();
    let mut dev_tty = false;
    for e in std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap() {
        let t = std::fs::read_link(e.unwrap().path()).unwrap();
        let t = t.to_string_lossy().into_owned();
        if t == "/dev/tty" {
            dev_tty = true;
        } else {
            assert!(t.starts_with("/dev/pts/"), "the shell holds {t}");
            pts.insert(t);
        }
    }
    assert_eq!(pts.len(), 1, "the shell holds one pane terminal: {pts:?}");
    let pane_tty = pts.first().unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    // `pid (comm) state ppid pgrp session tty_nr ...`; comm may hold spaces.
    let tty_nr: u64 = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(4))
        .and_then(|f| f.parse().ok())
        .unwrap_or_else(|| panic!("no tty_nr in {stat}"));
    let rdev = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(pane_tty).unwrap().rdev()
    };
    // Both use the kernel's encoding of small device numbers.
    assert_eq!(
        tty_nr, rdev,
        "the shell's controlling terminal is its pane terminal {pane_tty} (holds /dev/tty: {dev_tty})"
    );
    c.wait("the client resumed", Client::connected);
    drop(c);
    r.finish();
}

/// Under systemd a live upgrade runs only where the unit outlives its main
/// process (`ExitType=cgroup`, which the shipped unit says in its
/// environment); otherwise the refusal names the setting.
#[test]
fn a_systemd_unit_without_exit_type_cgroup_refuses_the_upgrade() {
    use std::collections::HashMap;
    use std::ffi::OsString;
    let check = |foreground: bool, vars: &[(&str, String)]| {
        let m: HashMap<String, OsString> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        super::systemd_unit_allows_upgrade(foreground, &|k| m.get(k).cloned())
    };
    let me = std::process::id().to_string();
    let other = (std::process::id() + 1).to_string();
    let exit = super::unit_exit_type_var();
    // Not under systemd, or started on demand inside some other unit.
    assert!(check(true, &[]).is_ok());
    assert!(check(false, &[("INVOCATION_ID", "x".into())]).is_ok());
    assert!(
        check(
            false,
            &[("INVOCATION_ID", "x".into()), ("SYSTEMD_EXEC_PID", other)]
        )
        .is_ok()
    );
    // The service's main process, default `ExitType=main`: refused, and
    // the message names the unit setting.
    for refused in [
        check(true, &[("INVOCATION_ID", "x".into())]),
        check(
            false,
            &[
                ("INVOCATION_ID", "x".into()),
                ("SYSTEMD_EXEC_PID", me.clone()),
            ],
        ),
        check(
            true,
            &[
                ("INVOCATION_ID", "x".into()),
                (exit.as_str(), "main".into()),
            ],
        ),
    ] {
        let m = refused.unwrap_err();
        assert!(m.contains("ExitType=cgroup") && m.contains(&exit), "{m}");
    }
    // The shipped unit.
    assert!(
        check(
            true,
            &[
                ("INVOCATION_ID", "x".into()),
                (exit.as_str(), "cgroup".into())
            ]
        )
        .is_ok()
    );
}

/// Lines of `<state>/sessiond/<name>` containing `needle`.
fn state_lines(r: &Root, name: &str, needle: &str) -> usize {
    let p = r
        .dir
        .join("state")
        .join(crabitty_brand::DIR_NAME)
        .join(crate::persist::SESSIOND_DIR)
        .join(name);
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(needle))
        .count()
}

/// Spec 4.4: the sessions never ended, so a take-over shows none of a
/// resurrection's signs: no `session.created` event and no access-log
/// `resurrect` record; `sessiond.resurrect = "never"` stays in force (the
/// import is no resurrection); a pane held after its program exited is
/// held again without a second `pane.exited`.
#[test]
fn a_take_over_raises_no_resurrection_signs() {
    let Some(bin) = binary() else { return };
    let mut r = Root::new(bin);
    std::fs::write(
        r.dir
            .join("config")
            .join(crabitty_brand::DIR_NAME)
            .join("config.toml"),
        "shell.program = \"/bin/sh\"\nshell_integration.enabled = false\n\
         shell.on_exit = \"hold\"\nsessiond.resurrect = \"never\"\n\
         [notify]\ndefault_rules = false\n",
    )
    .unwrap();
    r.start();
    let c = Client::attach(&r, true);
    c.type_("exit 3\n");
    let created = "\"type\":\"session.created\"";
    let exited = "\"type\":\"pane.exited\"";
    eventually("the exit is logged", || {
        state_lines(&r, "events.log", exited) == 1
    });
    assert_eq!(state_lines(&r, "events.log", created), 1);
    let answer = r
        .upgrade()
        .unwrap_or_else(|e| panic!("upgrade: {e}\nlog: {}", r.log()));
    let new_pid = new_daemon_pid(&answer);
    waited_old(&mut r);
    assert_eq!(r.holder(), Some(new_pid));
    // The session is back (attachable), its pane held.
    let fresh = Client::attach(&r, false);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        state_lines(&r, "events.log", created),
        1,
        "no session.created for a handed session"
    );
    assert_eq!(
        state_lines(&r, "events.log", exited),
        1,
        "no second pane.exited for a held pane"
    );
    assert_eq!(
        state_lines(&r, crate::access_log::LOG_NAME, "resurrect"),
        0,
        "no access-log resurrection"
    );
    drop((c, fresh));
    r.finish();
}

// ------------------------------------------------------------ under launchd

/// The lines launchd logged in the last few minutes (printed when the
/// launchd test fails).
#[cfg(target_os = "macos")]
fn launchd_log() -> String {
    Command::new("/usr/bin/log")
        .args([
            "show",
            "--last",
            "5m",
            "--style",
            "compact",
            "--predicate",
            "subsystem == \"com.apple.xpc.launchd\"",
        ])
        .stdin(Stdio::null())
        .output()
        .map(|o| {
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            let lines: Vec<&str> = text.lines().collect();
            lines[lines.len().saturating_sub(200)..].join("\n")
        })
        .unwrap_or_else(|e| format!("<log show: {e}>"))
}

#[cfg(target_os = "macos")]
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A launchd job of the test's own in the GUI domain, removed when dropped
/// (removing it does not stop a daemon that left its process group: the
/// root's guard does that).
#[cfg(target_os = "macos")]
struct Job {
    target: String,
}

#[cfg(target_os = "macos")]
impl Job {
    /// Loads `plist` into `gui/<uid>`; `None` (the test skips) where that
    /// domain is not there.
    fn load(label: &str, plist: &Path) -> Option<Self> {
        let uid = rustix::process::getuid().as_raw();
        let domain = format!("gui/{uid}");
        let has_domain = Command::new("/bin/launchctl")
            .args(["print", &domain])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !has_domain {
            eprintln!("skipped: no launchd domain {domain} here");
            return None;
        }
        let out = Command::new("/bin/launchctl")
            .arg("bootstrap")
            .arg(&domain)
            .arg(plist)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "launchctl bootstrap: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Some(Self {
            target: format!("{domain}/{label}"),
        })
    }
}

#[cfg(target_os = "macos")]
impl Drop for Job {
    fn drop(&mut self) {
        let _ = Command::new("/bin/launchctl")
            .args(["bootout", &self.target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// macOS: the daemon runs as a launchd job of its own (in `gui/<uid>`,
/// started by launchd in the foreground, so it is the job's main process)
/// with two panes; after an upgrade and ten seconds the new daemon holds
/// the endpoint, both shells kept their process ids and still echo, and
/// the old daemon is gone. Broken, this shows launchd ending the new
/// daemon or the shells when the job's main process (the old daemon)
/// exits, the old daemon staying, or the panes being lost in the
/// hand-over; the failure prints what launchd logged.
#[cfg(target_os = "macos")]
#[test]
fn an_upgrade_under_launchd_keeps_both_panes_and_the_old_daemon_goes() {
    let Some(bin) = binary() else { return };
    let r = Root::new(bin);
    let label = format!(
        "{}.test-upgrade.{}",
        crabitty_brand::APP_ID,
        std::process::id()
    );
    let mut env = String::new();
    for (k, v) in r.env() {
        env.push_str(&format!(
            "<key>{}</key><string>{}</string>",
            xml(&k),
            xml(&v)
        ));
    }
    let plist = r.dir.join("job.plist");
    std::fs::write(
        &plist,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\"><dict>\
             <key>Label</key><string>{label}</string>\
             <key>ProgramArguments</key><array>\
             <string>{bin}</string><string>daemon</string><string>--foreground</string>\
             </array>\
             <key>EnvironmentVariables</key><dict>{env}</dict>\
             <key>WorkingDirectory</key><string>{home}</string>\
             <key>StandardOutPath</key><string>/dev/null</string>\
             <key>StandardErrorPath</key><string>{log}</string>\
             <key>RunAtLoad</key><true/>\
             </dict></plist>\n",
            label = xml(&label),
            bin = xml(&r.bin.display().to_string()),
            home = xml(&r.dir.join("home").display().to_string()),
            log = xml(&r.dir.join("daemon.log").display().to_string()),
        ),
    )
    .unwrap();
    let Some(job) = Job::load(&label, &plist) else {
        return;
    };
    let e = r.endpoint();
    eventually("the daemon under launchd answers", || {
        connect_local(&e, Autostart::Never).is_ok() && super::request_path(&e).exists()
    });
    let old_pid = r.holder().expect("the job's daemon holds the endpoint");
    let mut one = Client::attach_named(&r, "one", true);
    let mut two = Client::attach_named(&r, "two", true);
    let pid_one = shell_pid(&mut one, "one");
    let pid_two = shell_pid(&mut two, "two");

    let answer = r
        .upgrade()
        .unwrap_or_else(|e| panic!("upgrade: {e}\nlog: {}\nlaunchd: {}", r.log(), launchd_log()));
    let new_pid = new_daemon_pid(&answer);
    assert_ne!(new_pid, old_pid);
    std::thread::sleep(Duration::from_secs(10));
    let report = || format!("daemon log: {}\nlaunchd: {}", r.log(), launchd_log());
    assert_eq!(
        r.holder(),
        Some(new_pid),
        "the new daemon answers on the endpoint\n{}",
        report()
    );
    assert!(alive(new_pid), "the new daemon runs\n{}", report());
    assert!(!alive(old_pid), "the old daemon is gone\n{}", report());
    assert!(
        alive(pid_one) && alive(pid_two),
        "both shells run\n{}",
        report()
    );
    for (c, pid, tag) in [(&mut one, pid_one, "after1"), (&mut two, pid_two, "after2")] {
        c.wait("the client resumed", Client::connected);
        assert_eq!(shell_pid(c, tag), pid, "same shell\n{}", report());
        c.type_(&format!("echo {tag}-$((5*5))\n"));
        c.wait_text(&format!("{tag}-25"));
    }
    drop((one, two));
    drop(job);
    r.finish();
}
