//! A project's layout file offered in a bar: the parent side of the
//! `project` scenario.
//!
//! A test is a chain of child runs against one scratch directory. The
//! child's private home folder holds a project, `~/src/api`, with a layout
//! file; the configuration starts every first pane in that folder. What one run leaves (the trust
//! list, the list of files not to offer, a record of open windows) is what
//! the next run finds.
//!
//! Every check of a chain is collected and reported at its end. Nothing
//! leaves the scratch directory: the child has its home, its XDG folders
//! and its runtime folder there.
//!
//! The session chain runs the same offer in a window that is a session of
//! a private background session service (the real session executable, its
//! socket in `<P>_SESSIOND_SOCKET` inside the scratch directory, started
//! before each run and stopped after it).

use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crabitty_brand::{DIR_NAME, ENV_PREFIX, SESSION_BINARY_NAME};
use crabitty_core::project_layout::{
    DECLINED_FILE, OFFER_BODY, OFFER_LATER, OFFER_NEVER, OFFER_OPEN, TRUST_CANCEL, TRUST_OPEN,
    offer_title,
};

use super::{
    CAGE, Command, Run, XVFB, check_common, run_child_in, scratch, skip_unless, wayland_env,
    x11_env,
};

/// The project's layout file: one window, two panes, two programs.
const LAYOUT: &str = "version = 1\n\n[[window]]\n\n  [[window.tab]]\n  name = \"proj\"\n\n    \
                      [[window.tab.pane]]\n    run = [\"sh\", \"-c\", \"echo project-marker-one; \
                      exec sleep 600\"]\n\n    [[window.tab.pane]]\n    split = \"right\"\n    \
                      run = [\"sleep\", \"601\"]\n";

/// Every value the child reported under `key`.
fn values(run: &Run, key: &str) -> Vec<String> {
    let prefix = format!("smoke {key} ");
    run.stdout
        .lines()
        .filter_map(|l| {
            let l = format!("{l} ");
            let at = l.find(&prefix)?;
            Some(l[at + prefix.len()..].trim_end().to_owned())
        })
        .collect()
}

struct Chain {
    name: &'static str,
    dir: PathBuf,
    project: PathBuf,
    wrapper: &'static [&'static str],
    env: Vec<(&'static str, String)>,
    cage: bool,
    label: String,
    failures: Vec<String>,
    /// New windows are sessions of a private service: its executable.
    sessions: Option<PathBuf>,
    service: Option<std::process::Child>,
}

impl Chain {
    fn new(name: &'static str, wayland: bool) -> Self {
        let dir = scratch(name);
        let project = dir.join("home").join("src").join("api");
        std::fs::create_dir_all(project.join(format!(".{DIR_NAME}"))).expect("project folder");
        let project = std::fs::canonicalize(&project).expect("project folder");
        let (wrapper, mut env) = if wayland {
            (CAGE, wayland_env())
        } else {
            (XVFB, x11_env())
        };
        env.push(("SMOKE_SCENARIO", "project".into()));
        env.push(("XDG_CURRENT_DESKTOP", "smoke".into()));
        let c = Self {
            name,
            dir,
            project,
            wrapper,
            env,
            cage: wayland,
            label: String::new(),
            failures: Vec::new(),
            sessions: None,
            service: None,
        };
        c.write_layout(LAYOUT);
        c
    }

    /// New windows are sessions of a private service run from `session`
    /// (the session executable): the child gets the GUI's connector and
    /// the service's socket.
    fn with_sessions(mut self, session: PathBuf) -> Self {
        self.sessions = Some(session);
        self.env.push(("SMOKE_CONNECTOR", "1".into()));
        let var: &'static str = Box::leak(socket_variable().into_boxed_str());
        self.env.push((var, self.socket().display().to_string()));
        self
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("s").join("sessiond.sock")
    }

    /// Starts the private service with the child's folders and waits until
    /// its socket answers.
    fn start_service(&mut self) -> bool {
        let Some(exe) = self.sessions.clone() else {
            return false;
        };
        for sub in ["s", "run"] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(self.dir.join(sub))
                .expect("a private folder");
        }
        let d = |s: &str| self.dir.join(s);
        let log = std::fs::File::create(d("service.log")).expect("the service's log");
        let child = Command::new(exe)
            .args(["daemon", "--foreground"])
            .env_clear()
            .env("HOME", d("home"))
            .env("XDG_CONFIG_HOME", d("config"))
            .env("XDG_CACHE_HOME", d("cache"))
            .env("XDG_DATA_HOME", d("data"))
            .env("XDG_STATE_HOME", d("state"))
            .env("XDG_RUNTIME_DIR", d("run"))
            .env(socket_variable(), self.socket())
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .env("LANG", "C.UTF-8")
            .current_dir("/")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(log)
            .process_group(0)
            .spawn()
            .expect("start the service");
        self.service = Some(child);
        let limit = Instant::now() + Duration::from_secs(30);
        while Instant::now() < limit {
            if std::os::unix::net::UnixStream::connect(self.socket()).is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Stops the service: its sessions' programs end with it.
    fn stop_service(&mut self) {
        let Some(mut child) = self.service.take() else {
            return;
        };
        let _ = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status();
        let limit = Instant::now() + Duration::from_secs(10);
        while Instant::now() < limit {
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    fn layout_file(&self) -> PathBuf {
        self.project
            .join(format!(".{DIR_NAME}"))
            .join("layout.toml")
    }

    fn write_layout(&self, text: &str) {
        std::fs::write(self.layout_file(), text).expect("layout file");
    }

    fn state(&self) -> PathBuf {
        self.dir.join("state").join(DIR_NAME)
    }

    /// The configuration for the next run: restore after a crash, and the
    /// offer, on or off. The first pane starts in the project.
    fn config(&self, restore: bool, offer: bool) {
        self.config_at(restore, offer, &self.project);
    }

    /// As [`config`](Self::config), with the first pane starting in
    /// `start`.
    fn config_at(&self, restore: bool, offer: bool, start: &Path) {
        let folder = self.dir.join("config").join(DIR_NAME);
        std::fs::create_dir_all(&folder).expect("config folder");
        let after_crash = if restore { "restore" } else { "off" };
        let text = format!(
            "[sessiond]\ndefault_persistent = {}\n{}\n[cursor]\nblink = false\n\n[shell]\nworking_directory = \"{}\"\n\n[restore]\n\
             after_crash = \"{after_crash}\"\nafter_quit = \"off\"\n\n[layouts]\n\
             offer_project = {offer}\n",
            self.sessions.is_some(),
            // The private service does not stop by itself while the run
            // waits for its turn at the display.
            if self.sessions.is_some() {
                "exit_when_idle = \"0s\"\n"
            } else {
                ""
            },
            start.display()
        );
        std::fs::write(folder.join("config.toml"), text).expect("config file");
    }

    fn run(&mut self, what: &str, step: &str, more: &[(&'static str, &str)]) -> Run {
        what.clone_into(&mut self.label);
        println!("=== {} / {what}", self.name);
        let mut env = self.env.clone();
        env.push(("SMOKE_STEP", step.into()));
        for (k, v) in more {
            env.push((k, (*v).to_owned()));
        }
        let cage = self.cage;
        let run = run_child_in(
            &self.dir,
            &format!("{}-{what}", self.name),
            self.wrapper,
            &env,
            &|dir| {
                if !cage {
                    return Vec::new();
                }
                let own = dir.join("cage");
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .recursive(true)
                    .create(&own)
                    .expect("the compositor's runtime folder");
                vec![("XDG_RUNTIME_DIR", own.display().to_string())]
            },
        );
        // The programs of a session end with the service.
        if self.service.is_some() {
            self.stop_service();
        }
        self.settle();
        run
    }

    /// Ends what the run's panes left running in the scratch directory, so
    /// that the next run starts alone.
    fn settle(&self) {
        let Ok(root) = std::fs::canonicalize(&self.dir) else {
            return;
        };
        let limit = Instant::now() + Duration::from_secs(20);
        loop {
            let left: Vec<u32> = std::fs::read_dir("/proc")
                .map(|d| {
                    d.flatten()
                        .filter_map(|e| {
                            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
                            let cwd = std::fs::read_link(e.path().join("cwd")).ok()?;
                            cwd.starts_with(&root).then_some(pid)
                        })
                        .collect()
                })
                .unwrap_or_default();
            if left.is_empty() {
                return;
            }
            if Instant::now() > limit {
                for pid in left {
                    println!("NOTE: {}: process {pid} outlived its run", self.label);
                    let _ = Command::new("kill")
                        .args(["-KILL", &pid.to_string()])
                        .status();
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn fail(&mut self, what: impl std::fmt::Display) {
        let line = format!("{} / {}: {what}", self.name, self.label);
        println!("FAILED CHECK: {line}");
        self.failures.push(line);
    }

    fn check(&mut self, ok: bool, what: impl std::fmt::Display) {
        if !ok {
            self.fail(what);
        }
    }

    fn line(&mut self, run: &Run, key: &str, want: &str) {
        let got = run.line(key);
        if got.as_deref() != Some(want) {
            self.fail(format!("`{key}`: got {got:?}, expected {want:?}"));
        }
    }

    fn common(&mut self, run: &Run) {
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check_common(run)));
        if let Err(e) = caught {
            let text = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_else(|| "a check failed".to_owned());
            self.fail(text);
        }
    }

    /// A private file of the state folder.
    fn private_file(&mut self, name: &str) {
        let path = self.state().join(name);
        let mode = std::fs::symlink_metadata(&path).map(|m| m.permissions().mode() & 0o777);
        self.check(
            matches!(mode, Ok(0o600)),
            format!("{name} is a private file: {mode:?}"),
        );
    }

    fn finish(mut self) {
        if !self.failures.is_empty() && self.sessions.is_some() {
            println!(
                "SERVICE LOG:\n{}",
                std::fs::read_to_string(self.dir.join("service.log")).unwrap_or_default()
            );
        }
        self.stop_service();
        let _ = std::fs::remove_dir_all(&self.dir);
        assert!(
            self.failures.is_empty(),
            "{} check(s) failed:\n{}",
            self.failures.len(),
            self.failures.join("\n")
        );
    }
}

/// A run that shows the bar: it names the file, and nothing opened or was
/// trusted before an answer.
fn offered(c: &mut Chain, run: &Run, answer: &str, trusted: bool) {
    c.common(run);
    let project = c.project.display().to_string();
    c.line(run, "first_folder", &project);
    c.line(run, "bar_shown", "true");
    let text = run.line("bar_text").unwrap_or_default();
    let title = offer_title(&format!("~/src/api/.{DIR_NAME}/layout.toml"));
    c.check(
        text.contains(&title) && text.contains(OFFER_BODY),
        format!("the bar names the file and says what it can do: {text:?}"),
    );
    for label in [OFFER_OPEN, OFFER_LATER, OFFER_NEVER] {
        c.check(
            text.contains(label),
            format!("the bar has the button {label:?}: {text:?}"),
        );
    }
    c.line(
        run,
        "at_bar",
        &format!("windows=1 panes=1 trusted={trusted}"),
    );
    c.line(run, "answer", &format!("{answer:?} found=true"));
}

/// A run whose dialog showed: every program of the file, Cancel the
/// default with the focus, nothing opened or trusted before the answer.
fn dialog(c: &mut Chain, run: &Run, answer: &str, trusted: bool) {
    c.line(run, "dialog_shown", "true");
    let lines = values(run, "dialog_line");
    let all = lines.join("\n");
    for want in [
        "start 2 programs:",
        "\"sh\" \"-c\" \"echo project-marker-one; exec sleep 600\"",
        "\"sleep\" \"601\"",
        "If the file changes you are asked again.",
    ] {
        c.check(
            all.contains(want),
            format!("the dialog shows {want:?}: {lines:#?}"),
        );
    }
    c.line(
        run,
        "dialog_default",
        &format!("{TRUST_CANCEL:?} focus={TRUST_CANCEL:?}"),
    );
    c.line(
        run,
        "at_dialog",
        &format!("windows=1 panes=1 trusted={trusted}"),
    );
    c.line(run, "dialog_answer", &format!("{answer:?} found=true"));
    c.line(run, "dialog_gone", "true");
}

fn project_chain(name: &'static str, wayland: bool) {
    let mut c = Chain::new(name, wayland);
    let trust_list = c.state().join(crabitty_config::layout_trust::STORE_FILE);
    let declined = c.state().join(DECLINED_FILE);

    // 1. The bar shows and nothing opens; "Not now" closes it.
    c.config(false, true);
    let run = c.run("later", "offer", &[("SMOKE_ANSWER", "later")]);
    offered(&mut c, &run, OFFER_LATER, false);
    c.line(&run, "bar_gone", "true");
    c.line(&run, "after", "windows=1 panes=1 trusted=false bar=false");

    // 2. "Open" on an untrusted file: the dialog, and Cancel opens and
    //    trusts nothing.
    let run = c.run("cancel", "offer", &[("SMOKE_ANSWER", "cancel")]);
    offered(&mut c, &run, OFFER_OPEN, false);
    dialog(&mut c, &run, TRUST_CANCEL, false);
    c.line(&run, "after", "windows=1 panes=1 trusted=false bar=false");
    c.check(!trust_list.exists(), "Cancel trusts nothing");

    // 3. "Trust and Open": the file's window opens with its two panes, and
    //    the file is trusted.
    let run = c.run("trust", "offer", &[("SMOKE_ANSWER", "trust")]);
    offered(&mut c, &run, OFFER_OPEN, false);
    dialog(&mut c, &run, TRUST_OPEN, false);
    c.line(&run, "opened", "true");
    c.line(&run, "banners", "");
    c.line(&run, "after", "windows=2 panes=3 trusted=true bar=false");
    c.private_file(crabitty_config::layout_trust::STORE_FILE);

    // 4. The next start opens the trusted file without the dialog.
    let run = c.run("trusted", "offer", &[("SMOKE_ANSWER", "trusted")]);
    offered(&mut c, &run, OFFER_OPEN, true);
    c.line(&run, "dialog_seen", "false opened=true");
    c.line(&run, "opened", "true");
    c.line(&run, "after", "windows=2 panes=3 trusted=true bar=false");

    // 5. An edited file asks again.
    c.write_layout(&format!("{LAYOUT}# edited\n"));
    let run = c.run("edited", "offer", &[("SMOKE_ANSWER", "cancel")]);
    offered(&mut c, &run, OFFER_OPEN, true);
    dialog(&mut c, &run, TRUST_CANCEL, true);
    c.line(&run, "after", "windows=1 panes=1 trusted=true bar=false");

    // 6. "Don't offer here", then a new start: no bar.
    let run = c.run("never", "offer", &[("SMOKE_ANSWER", "never")]);
    offered(&mut c, &run, OFFER_NEVER, true);
    c.line(&run, "bar_gone", "true");
    c.line(&run, "declined", "true");
    c.private_file(DECLINED_FILE);
    let run = c.run("after-never", "none", &[]);
    c.common(&run);
    c.line(
        &run,
        "none",
        "windows=1 panes=1 bar=false started=1 ended=1",
    );
    let _ = std::fs::remove_file(&declined);

    // 7. The setting off: no look at all.
    c.config(false, false);
    let run = c.run("off", "none", &[]);
    c.common(&run);
    c.line(
        &run,
        "none",
        "windows=1 panes=1 bar=false started=0 ended=0",
    );

    // 8. A restored window: no bar. The first run records its window and
    //    ends as a crash does; the next start brings it back.
    c.config(true, true);
    let run = c.run("crash", "crash", &[]);
    c.line(&run, "recorded", "true");
    c.line(&run, "crash", "now");
    let run = c.run("restored", "restored", &[]);
    c.common(&run);
    c.line(&run, "restored", "true");
    c.line(
        &run,
        "none",
        "windows=1 panes=1 bar=false started=0 ended=0",
    );

    // 9. A window that opens outside any project: its look finds nothing.
    //    Its shell changes into the project and says so: the bar shows.
    //    After "Not now" the shell changes into a folder below and says
    //    so: a look runs, and the file is not offered again.
    let other = c.dir.join("home").join("other");
    std::fs::create_dir_all(&other).expect("a folder outside the project");
    let other = std::fs::canonicalize(&other).expect("a folder outside the project");
    let below = c.project.join("sub");
    std::fs::create_dir_all(&below).expect("a folder in the project");
    c.config_at(false, true, &other);
    let project = c.project.display().to_string();
    let below = below.display().to_string();
    let run = c.run(
        "moved",
        "moved",
        &[
            ("SMOKE_PROJECT", project.as_str()),
            ("SMOKE_BELOW", below.as_str()),
        ],
    );
    c.common(&run);
    c.line(&run, "first_folder", &other.display().to_string());
    c.line(
        &run,
        "before",
        "windows=1 panes=1 bar=false started=1 ended=1",
    );
    c.line(&run, "prompt", "true");
    c.line(&run, "first_report", "bar=true started=2 ended=2");
    let text = run.line("bar_text").unwrap_or_default();
    let title = offer_title(&format!("~/src/api/.{DIR_NAME}/layout.toml"));
    c.check(
        text.contains(&title),
        format!("the bar names the project's file: {text:?}"),
    );
    c.line(&run, "bar_gone", "true");
    c.line(&run, "looked", "true");
    c.line(
        &run,
        "second_report",
        "windows=1 panes=1 bar=false started=3 ended=3",
    );

    c.finish();
}

fn socket_variable() -> String {
    format!("{ENV_PREFIX}_SESSIOND_SOCKET")
}

/// The session executable beside the test's `deps` folder.
fn session_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.parent()?.join(SESSION_BINARY_NAME);
    if p.is_file() {
        Some(p)
    } else {
        eprintln!(
            "SKIPPED: {} missing: build the executables first (cargo build --bins)",
            p.display()
        );
        None
    }
}

/// The offer in a window that is a session of this machine's own service
/// (new windows are kept running): the bar shows from the folder the
/// service tells for the first pane, "Trust and Open" opens the file's
/// window; a shell of a session window that changes into the project and
/// reports it brings the bar, as in an ordinary window.
fn project_session_chain(name: &'static str, wayland: bool) {
    let Some(session) = session_binary() else {
        return;
    };
    let mut c = Chain::new(name, wayland).with_sessions(session);

    // 1. The window is a session; the bar shows; "Trust and Open" opens
    //    the file's window with its two panes.
    c.config(false, true);
    let started = c.start_service();
    c.check(started, "the private service answers");
    let run = c.run("session-trust", "offer", &[("SMOKE_ANSWER", "trust")]);
    c.line(&run, "window", "session=true auto=true laid_out=true");
    offered(&mut c, &run, OFFER_OPEN, false);
    dialog(&mut c, &run, TRUST_OPEN, false);
    c.line(&run, "opened", "true");
    c.line(&run, "banners", "");
    c.line(&run, "after", "windows=2 panes=3 trusted=true bar=false");

    // 2. A window that opens outside any project; its shell, which runs in
    //    the service, changes into the project and says so: the bar shows.
    let other = c.dir.join("home").join("other");
    std::fs::create_dir_all(&other).expect("a folder outside the project");
    let other = std::fs::canonicalize(&other).expect("a folder outside the project");
    let below = c.project.join("sub");
    std::fs::create_dir_all(&below).expect("a folder in the project");
    c.config_at(false, true, &other);
    let project = c.project.display().to_string();
    let below = below.display().to_string();
    let started = c.start_service();
    c.check(started, "the private service answers again");
    let run = c.run(
        "session-moved",
        "moved",
        &[
            ("SMOKE_PROJECT", project.as_str()),
            ("SMOKE_BELOW", below.as_str()),
        ],
    );
    c.common(&run);
    c.line(&run, "window", "session=true auto=true laid_out=true");
    c.line(&run, "first_folder", &other.display().to_string());
    c.line(
        &run,
        "before",
        "windows=1 panes=1 bar=false started=1 ended=1",
    );
    c.line(&run, "prompt", "true");
    c.line(&run, "first_report", "bar=true started=2 ended=2");
    c.line(&run, "bar_gone", "true");
    c.line(&run, "looked", "true");
    c.line(
        &run,
        "second_report",
        "windows=1 panes=1 bar=false started=3 ended=3",
    );
    c.finish();
}

#[test]
fn project_layout_in_a_session_window_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "sh", "sleep", "kill"]) {
        return;
    }
    project_session_chain("proj-ses-x11", false);
}

#[test]
fn project_layout_in_a_session_window_under_headless_cage() {
    if skip_unless(&["cage", "sh", "sleep", "kill"]) {
        return;
    }
    project_session_chain("proj-ses-wl", true);
}

#[test]
fn project_layout_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "sh", "sleep", "kill"]) {
        return;
    }
    project_chain("proj-x11", false);
}

#[test]
fn project_layout_under_headless_cage() {
    if skip_unless(&["cage", "sh", "sleep", "kill"]) {
        return;
    }
    project_chain("proj-wl", true);
}

/// The file the chain writes parses as the layout the dialog describes.
#[test]
fn the_chains_layout_file_parses() {
    let home = Path::new("/home/u");
    let folder = home.join("src");
    let source = crabitty_config::layout::LayoutSource {
        kind: crabitty_config::layout::LayoutKind::Project,
        file: &folder.join("layout.toml"),
        folder: &folder,
        home,
    };
    let parsed = crabitty_config::layout::parse_layout(LAYOUT.as_bytes(), &source)
        .expect("the chain's layout parses");
    assert_eq!(parsed.layout.summary().programs, 2);
}
