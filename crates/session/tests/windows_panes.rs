//! Windows: what runs in the panes of a real session daemon, and what the
//! daemon runs beside them. The programs cargo built are copied into a
//! folder of the test's own as an installed product lies on the disk (the
//! session program, the pane host, the plugin tool, `plugins/<id>`), with
//! private folders for the profile and a pipe of its own.
//!
//! - a command script (`.cmd`, the form npm installs programs in) in a new
//!   tab, by its full path, with arguments, none of which it can be made to
//!   run; a program that cannot start is a failure and leaves no pane;
//! - the agents plugin in the daemon: an agent in a pane is found by
//!   `agents runs`, ends in it, and with the plugin switched off there is
//!   neither an answer nor a process;
//! - the terminal client going on after the session picker, with the keys
//!   typed behind the answer;
//! - the Repositories screen in a pane: it opens tabs in the daemon, runs a
//!   shell in its own place, and leaves the console as it was.
//!
//! What was seen is printed on lines that begin with `OBSERVED`. Needs the
//! workspace's programs (`cargo build --workspace --bins`): without them
//! the tests fail and name what is missing.
#![cfg(windows)]

use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crabitty_core::{Pane, PaneOptions, Waker};
use crabitty_vt_core::{Config, Screen, Terminal};
use serde_json::Value;

/// How long one step may take.
const WAIT: Duration = Duration::from_secs(60);
/// Starting a plugin in its box and a look at the running programs.
const SLOW: Duration = Duration::from_secs(120);

const AGENTS: &str = "io.zerkersec.agents";
const REPOSITORIES: &str = "io.zerkersec.repositories";

/// A program cargo built for the workspace.
fn built(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("test executable");
    let p = exe
        .parent()
        .and_then(Path::parent)
        .expect("target folder")
        .join(format!("{name}.exe"));
    assert!(
        p.is_file(),
        "{} is missing: build the workspace's programs first (cargo build --workspace --bins)",
        p.display()
    );
    p
}

/// `cmd.exe` of this Windows.
fn cmd_exe() -> PathBuf {
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(system).join("System32").join("cmd.exe")
}

struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl std::fmt::Display for Ran {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let cut = |s: &str| s.trim_end().chars().take(1500).collect::<String>();
        write!(
            f,
            "exit {} stdout: {} stderr: {}",
            self.code,
            cut(&self.out),
            cut(&self.err)
        )
    }
}

impl Ran {
    fn lines(&self) -> Vec<Value> {
        self.out
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// The state of an `agents` answer.
    fn state(&self) -> String {
        self.lines()
            .first()
            .and_then(|v| v["state"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

/// The product laid out in private folders.
struct Root {
    dir: PathBuf,
    pipe: String,
}

impl Root {
    fn new(tag: &str, config: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let tag = format!("{tag}-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(format!("winpanes-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        for d in [
            "profile",
            "appdata",
            "local",
            "tmp",
            r"work\sub",
            "tools",
            "bin",
        ] {
            std::fs::create_dir_all(dir.join(d)).expect("a private folder");
        }
        // The form the system names it in: no short names, no `\\?\`.
        let real = std::fs::canonicalize(&dir).expect("the folder");
        let text = real.display().to_string();
        let root = Self {
            dir: PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text)),
            pipe: format!(r"\\.\pipe\{}-winpanes-{tag}", crabitty_brand::DIR_NAME),
        };
        for name in [
            crabitty_brand::SESSION_BINARY_NAME,
            crabitty_brand::PANE_HOST_BINARY_NAME,
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
        ] {
            let to = root.dir.join("bin").join(format!("{name}.exe"));
            std::fs::copy(built(name), to).expect("copy a program");
        }
        root.config(config);
        root
    }

    fn at(&self, p: &str) -> PathBuf {
        self.dir.join(p)
    }

    fn session(&self) -> PathBuf {
        self.at("bin")
            .join(format!("{}.exe", crabitty_brand::SESSION_BINARY_NAME))
    }

    /// Writes the settings; panes without a program run `cmd`.
    fn config(&self, more: &str) {
        let dir = self.at("appdata").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(&dir).expect("the settings folder");
        let text = format!(
            "shell.program = '{}'\nshell.args = ['/d']\n{more}\n",
            cmd_exe().display()
        );
        std::fs::write(dir.join("config.toml"), text).expect("the settings");
    }

    /// Puts the program `name` where the bundled plugin `id` has it, with
    /// its manifest when `manifest` names one.
    fn plugin(&self, id: &str, name: &str, manifest: Option<&str>) -> PathBuf {
        let dir = self.at("bin").join("plugins").join(id);
        std::fs::create_dir_all(dir.join("bin")).expect("the plugin's folder");
        if let Some(m) = manifest {
            let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(m);
            std::fs::copy(from, dir.join("plugin.toml")).expect("the manifest");
        }
        let program = dir.join("bin").join(format!("{name}.exe"));
        std::fs::copy(built(name), &program).expect("the plugin's program");
        program
    }

    /// The whole environment of everything that is started here.
    fn vars(&self) -> Vec<(OsString, OsString)> {
        let mut v: Vec<(OsString, OsString)> = [
            "SystemRoot",
            "windir",
            "ComSpec",
            "PATHEXT",
            "SystemDrive",
            "ProgramData",
            "ProgramFiles",
            "USERNAME",
            "OS",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
        ]
        .into_iter()
        .filter_map(|k| Some((k.into(), std::env::var_os(k)?)))
        .collect();
        for (k, d) in [
            ("USERPROFILE", "profile"),
            ("HOME", "profile"),
            ("APPDATA", "appdata"),
            ("LOCALAPPDATA", "local"),
            ("TEMP", "tmp"),
            ("TMP", "tmp"),
        ] {
            v.push((k.into(), self.at(d).into_os_string()));
        }
        let old = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(self.at("tools")).chain(std::env::split_paths(&old)),
        )
        .expect("a PATH");
        v.push(("PATH".into(), path));
        let socket = format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX);
        v.push((socket.into(), self.pipe.clone().into()));
        v
    }

    /// `ctl ARGS`, at most [`WAIT`]. Its output goes to files: a daemon it
    /// starts must not hold the answer open.
    fn ctl(&self, args: &[&str]) -> Ran {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let (out, err) = (
            self.at("tmp").join(format!("{n}.out")),
            self.at("tmp").join(format!("{n}.err")),
        );
        let file = |p: &Path| Stdio::from(std::fs::File::create(p).expect("an output file"));
        let mut child = Command::new(self.session())
            .arg("ctl")
            .args(args)
            .env_clear()
            .envs(self.vars())
            .current_dir(self.at("work"))
            .stdin(Stdio::null())
            .stdout(file(&out))
            .stderr(file(&err))
            .spawn()
            .expect("the session program starts");
        let end = Instant::now() + WAIT;
        let code = loop {
            if let Some(s) = child.try_wait().expect("wait") {
                break s.code().unwrap_or(-1);
            }
            if Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                break -2;
            }
            std::thread::sleep(Duration::from_millis(15));
        };
        let text = |p: &Path| {
            let b = std::fs::read(p).unwrap_or_default();
            String::from_utf8_lossy(&b).into_owned()
        };
        Ran {
            code,
            out: text(&out),
            err: text(&err),
        }
    }

    /// `ctl ARGS` that must work; the JSON it answers.
    fn done(&self, args: &[&str]) -> Value {
        let r = self.ctl(args);
        assert_eq!(r.code, 0, "{args:?}: {r}");
        r.lines().into_iter().next().unwrap_or_default()
    }

    /// A session with `cmd` at its prompt; its pane.
    fn start(&self, name: &str) -> u64 {
        let work = self.at("work").display().to_string();
        let v = self.done(&["new", "-d", "--json", "-s", name, "-c", &work]);
        let pane = v["pane"].as_u64().expect("a pane");
        self.shows(pane, ">");
        pane
    }

    fn screen(&self, pane: u64) -> String {
        let r = self.ctl(&["capture", "-t", &format!("%{pane}"), "--json"]);
        let rows = r
            .lines()
            .first()
            .and_then(|v| v["rows"].as_array().cloned());
        rows.unwrap_or_default()
            .iter()
            .filter_map(|r| r["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Waits until the pane shows `text`; its screen.
    fn shows(&self, pane: u64, text: &str) -> String {
        until(
            &format!("{text:?} in pane {pane}"),
            WAIT,
            || {
                let s = self.screen(pane);
                s.contains(text).then_some(s)
            },
            || self.screen(pane),
        )
    }

    /// Every pane as `ls` lists it.
    fn panes(&self) -> Vec<Value> {
        let r = self.ctl(&["ls", "--json", "--panes"]);
        r.lines()
            .first()
            .and_then(|v| v["sessions"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .flat_map(|s| s["positions"].as_array().cloned().unwrap_or_default())
            .collect()
    }

    /// Waits for a pane that is not one of `known`, in the folder `dir`.
    fn new_pane(&self, known: &[u64], dir: &Path) -> u64 {
        let dir = dir.display().to_string();
        until(
            &format!("a new pane in {dir}"),
            WAIT,
            || {
                self.panes().iter().find_map(|p| {
                    let id = p["id"].as_u64()?;
                    let there = p["cwd"].as_str()?.eq_ignore_ascii_case(&dir);
                    (there && !known.contains(&id)).then_some(id)
                })
            },
            || format!("{:?}", self.panes()),
        )
    }

    /// The ids of the running programs `name` that were started from this
    /// root.
    fn running(&self, name: &str) -> Vec<u32> {
        let ask = format!(
            "Get-CimInstance Win32_Process -Filter \"Name='{name}'\" | \
             ForEach-Object {{ \"$($_.ProcessId)|$($_.ExecutablePath)\" }}"
        );
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ask])
            // PowerShell 7's own, when that started the tests, does not
            // load in Windows PowerShell.
            .env_remove("PSModulePath")
            .stdin(Stdio::null())
            .output()
            .expect("powershell");
        let own = self.dir.display().to_string().to_lowercase();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().split_once('|'))
            .filter(|(_, path)| path.to_lowercase().starts_with(&own))
            .filter_map(|(pid, _)| pid.parse().ok())
            .collect()
    }

    /// What the plugins' logs say, for a failure's message.
    fn plugin_logs(&self) -> String {
        fn walk(dir: &Path, out: &mut String) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "log") {
                    let text = std::fs::read(&p).unwrap_or_default();
                    out.push_str(&format!(
                        "{}:\n{}\n",
                        p.display(),
                        String::from_utf8_lossy(&text)
                    ));
                }
            }
        }
        let mut out = String::new();
        walk(&self.at("local"), &mut out);
        out
    }

    /// The terminal client (or another program of `command`) in a console
    /// of its own.
    fn console(&self, program: &Path, args: &[&str], more: &[(&str, &str)]) -> Console {
        let mut env: Vec<(OsString, Option<OsString>)> =
            self.vars().into_iter().map(|(k, v)| (k, Some(v))).collect();
        env.extend(more.iter().map(|(k, v)| ((*k).into(), Some((*v).into()))));
        let mut opts = PaneOptions {
            command: Default::default(),
            size: Default::default(),
            engine: Config::default(),
        };
        opts.command.program = program.as_os_str().to_owned();
        opts.command.args = args.iter().map(OsString::from).collect();
        opts.command.cwd = Some(self.at("work"));
        opts.command.inherit_env = false;
        opts.command.env = env;
        opts.size.cols = 100;
        opts.size.rows = 30;
        Console(Pane::spawn_local(opts, Arc::new(NoWake)).expect("a pseudoconsole"))
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = self.ctl(&["kill-server", "-y"]);
        // Programs that have just ended hold their files a moment longer.
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.dir).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

fn until<T>(
    what: &str,
    limit: Duration,
    mut f: impl FnMut() -> Option<T>,
    state: impl FnOnce() -> String,
) -> T {
    let end = Instant::now() + limit;
    loop {
        if let Some(v) = f() {
            return v;
        }
        if Instant::now() >= end {
            panic!("waited {limit:?} for {what}; at the end: {}", state());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

/// A program in a pseudoconsole whose other end is our own engine.
struct Console(Pane);

impl Console {
    fn rows(&self) -> String {
        text(&self.0.lock())
    }

    fn typed(&self, s: &str) {
        self.0.write(s.as_bytes().to_vec());
    }

    fn wait(&self, what: &str, f: impl Fn(&Terminal) -> bool) {
        until(
            what,
            WAIT,
            || f(&self.0.lock()).then_some(()),
            || self.rows(),
        );
    }

    fn shows(&self, s: &str) {
        self.wait(&format!("{s:?} on the console"), |t| text(t).contains(s));
    }

    fn hides(&self, s: &str) {
        self.wait(&format!("no {s:?} on the console"), |t| {
            !text(t).contains(s)
        });
    }
}

fn text(t: &Terminal) -> String {
    (0..t.size().rows)
        .filter_map(|r| t.grid().active_row(r))
        .map(|r| r.text().trim_end().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Makes a repository by hand: a branch and no commit.
fn repository(at: &Path, branch: &str) {
    let git = at.join(".git");
    for d in ["objects", "refs/heads"] {
        std::fs::create_dir_all(git.join(d)).expect("a repository");
    }
    std::fs::write(git.join("HEAD"), format!("ref: refs/heads/{branch}\n")).expect("HEAD");
    std::fs::write(
        git.join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
    )
    .expect("config");
}

/// Broken, an agent or an editor that npm installed as a `.cmd` file would
/// not start in a tab, or would start without its arguments: the
/// Repositories screen gives such a program by its full path.
#[test]
fn a_command_script_runs_in_a_new_tab() {
    let root = Root::new("cmd", "[plugins]\nenabled = false\n");
    root.start("work");
    let sub = root.at(r"work\sub");
    let mut failed = Vec::new();
    for (folder, name) in [("tools", "plain.cmd"), (r"work\with space", "say it.cmd")] {
        std::fs::create_dir_all(root.at(folder)).expect("folder");
        let script = root.at(folder).join(name);
        std::fs::write(
            &script,
            "@echo SAID [%~1] [%~2] END\r\n@ping -n 60 127.0.0.1 >nul\r\n",
        )
        .expect("the script");
        let script = script.display().to_string();
        for (args, want) in [
            (&[][..], "SAID [] [] END"),
            (&["--resume", "id-1"], "SAID [--resume] [id-1] END"),
            (&["two words", "last"], "SAID [two words] [last] END"),
        ] {
            let mut line = vec!["new-tab", "-t", "=work", "-d", "--json", "-c"];
            let dir = sub.display().to_string();
            line.extend([dir.as_str(), "--", script.as_str()]);
            line.extend(args);
            let r = root.ctl(&line);
            let pane = r.lines().first().and_then(|v| v["pane"].as_u64());
            // The pane may be gone again: then nothing is on its screen.
            let end = Instant::now() + Duration::from_secs(20);
            let mut shown = String::new();
            while let Some(p) = pane {
                shown = root.screen(p);
                if shown.contains(want) || Instant::now() > end {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            let ok = shown.contains(want);
            println!("OBSERVED: {script} {args:?}: {ok}; {r}; the pane shows {shown:?}");
            if !ok {
                failed.push(format!("{name} {args:?}"));
            }
        }
    }
    assert!(failed.is_empty(), "did not run as given: {failed:#?}");
}

/// Broken, a repository's or a session's name given to a program that npm
/// installed as a `.cmd` file could run a command of its own, or reach the
/// program as something else; or a tab whose program was never started would
/// be reported as open.
#[test]
fn a_command_script_never_runs_its_arguments() {
    let root = Root::new("inject", "[plugins]\nenabled = false\n");
    let first = root.start("work");
    let folder = root.at(r"work\a & b");
    std::fs::create_dir_all(&folder).expect("folder");
    let script = folder.join("tell.cmd");
    // The arguments as the script gets them, quotes and all, in a file.
    std::fs::write(
        &script,
        "@echo [%1] [%2]>\"%~dp0said.txt\"\r\n@ping -n 60 127.0.0.1 >nul\r\n",
    )
    .expect("the script");
    let (said, marker) = (folder.join("said.txt"), root.at(r"tmp\marker.txt"));
    let script = script.display().to_string();
    let target = format!("%{first}");
    let mut failed = Vec::new();

    // Taken: the script gets exactly this.
    let makes = format!("&echo.>{}", marker.display());
    let pipes = format!("x|more>{}", marker.display());
    let folder_like = format!(r"C:\a&calc^&echo.>{}&", marker.display());
    for arg in [
        makes.as_str(),
        &pipes,
        &folder_like,
        "&calc",
        "a^b",
        "<nul",
        "(x)",
        "!PATH!",
        "a,b;c=d",
        "two  words",
    ] {
        let _ = std::fs::remove_file(&said);
        let r = root.ctl(&[
            "new-tab", "-t", "=work", "-d", "--json", "--", &script, arg, "last",
        ]);
        let want = format!("[\"{arg}\"] [last]");
        let end = Instant::now() + Duration::from_secs(20);
        let mut got = String::new();
        while Instant::now() < end && got.trim_end() != want {
            std::thread::sleep(Duration::from_millis(100));
            got = std::fs::read_to_string(&said).unwrap_or_default();
        }
        println!("OBSERVED: {arg:?}: the script got {got:?}; {r}");
        if got.trim_end() != want {
            failed.push(format!("{arg:?} arrived as {got:?}"));
        }
        if marker.exists() {
            failed.push(format!("{arg:?} ran a command"));
            let _ = std::fs::remove_file(&marker);
        }
    }

    // Found by its name, the same script gets the same line. The script of
    // that name for other systems, which npm writes too, is not taken.
    std::fs::copy(&script, root.at("tools").join("byname.cmd")).expect("the script");
    std::fs::write(root.at("tools").join("byname"), "#!/bin/sh\n").expect("a script");
    let by_name = root.at("tools").join("said.txt");
    let r = root.ctl(&[
        "new-tab", "-t", "=work", "-d", "--json", "--", "byname", &makes, "last",
    ]);
    let want = format!("[\"{makes}\"] [last]");
    let end = Instant::now() + Duration::from_secs(20);
    let mut got = String::new();
    while Instant::now() < end && got.trim_end() != want {
        std::thread::sleep(Duration::from_millis(100));
        got = std::fs::read_to_string(&by_name).unwrap_or_default();
    }
    println!("OBSERVED: by its name: the script got {got:?}; {r}");
    if got.trim_end() != want || marker.exists() {
        failed.push(format!("by its name: {got:?}, marker {}", marker.exists()));
    }

    // Refused: a sentence, a failure, no pane and no script.
    let _ = std::fs::remove_file(&said);
    let _ = std::fs::remove_file(&by_name);
    // In the folder the commands and the panes are in, and in no other.
    std::fs::copy(&script, root.at("work").join("onlyhere.cmd")).expect("the script");
    let (name, here) = ("byname".to_owned(), "onlyhere".to_owned());
    let quoted = format!("\" & echo.>{} & \"", marker.display());
    let missing = root.at("tools").join("nope.exe").display().to_string();
    let missing_script = root.at("tools").join("nope.cmd").display().to_string();
    let before = root.panes().len();
    for (program, arg) in [
        (&script, quoted.as_str()),
        (&script, "say \"hi\""),
        (&script, "%PATH%"),
        (&script, "100%"),
        (&script, "a\nb"),
        (&script, "a\rb"),
        (&script, "a\u{7}b"),
        (&script, "C:\\two words\\"),
        (&missing, "x"),
        (&missing_script, "x"),
        (&name, "%PATH%"),
        (&name, quoted.as_str()),
        (&here, "x"),
    ] {
        for start in [
            &["new-tab", "-t", "=work", "-d"][..],
            &["split", "-t", target.as_str(), "-d"],
            &["new", "-d", "-s", "other"],
        ] {
            let mut line = start.to_vec();
            line.extend(["--json", "--", program.as_str(), arg]);
            let r = root.ctl(&line);
            let message = r
                .lines()
                .first()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                .unwrap_or_default();
            println!("OBSERVED: {} {arg:?}: {r}", start[0]);
            // What the command line itself does not take is said on stderr.
            if r.code == 0 || (message.is_empty() && r.err.trim().is_empty()) {
                failed.push(format!("{} {program} {arg:?} did not say so", start[0]));
            }
        }
    }
    std::thread::sleep(Duration::from_secs(1));
    let after = root.panes();
    if after.len() != before {
        failed.push(format!("panes were left: {after:?}"));
    }
    let ran = [&said, &by_name, &marker, &root.at("work").join("said.txt")];
    if let Some(p) = ran.iter().find(|p| p.exists()) {
        failed.push(format!("something refused was run: {}", p.display()));
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Broken, on Windows the agents plugin would not start in the session
/// daemon, would not find an agent that runs in a pane or would not see it
/// end, and switching it off would leave it running or look like a fault.
#[test]
fn the_agents_plugin_in_the_session_daemon() {
    let root = Root::new("agents", "");
    root.plugin(AGENTS, "agents", Some("plugins/agents/plugin.toml"));
    let ask = ["agents", "runs", "--under", ".", "--json"];
    let r = root.ctl(&ask);
    println!("OBSERVED: before the daemon runs: {r}");
    assert_eq!((r.code, r.state().as_str()), (4, "no-daemon"), "{r}");

    // `claude.exe` is a command interpreter under that name, waiting at its
    // prompt; `codex.cmd` is what npm would install, with a script for
    // other systems beside it, and is started by its name.
    let claude = root.at("tools").join("claude.exe");
    std::fs::copy(cmd_exe(), &claude).expect("claude.exe");
    let codex = root.at("tools").join("codex.cmd");
    std::fs::write(&codex, "@ping -n 600 127.0.0.1 >nul\r\n").expect("codex.cmd");
    std::fs::write(codex.with_extension(""), "#!/bin/sh\n").expect("codex");
    root.start("work");
    let (work, sub) = (root.at("work"), root.at(r"work\sub"));
    let tab = |dir: &Path, program: &[&str]| {
        let dir = dir.display().to_string();
        let mut line = vec!["new-tab", "-t", "=work", "-d", "--json", "-c"];
        line.extend([dir.as_str(), "--"]);
        line.extend(program);
        root.done(&line)["pane"].as_u64().expect("a pane")
    };
    let first = tab(&work, &[&claude.display().to_string(), "/d"]);
    let second = tab(&sub, &["codex", "two words"]);

    let find = |r: &Ran, agent: &str| {
        r.lines()
            .into_iter()
            .find(|v| v["type"] == "run" && v["agent"] == agent)
    };
    let mut last = String::new();
    let started = Instant::now();
    let (claude_run, codex_run) = until(
        "both agents in the answer of agents runs",
        SLOW,
        || {
            let r = root.ctl(&ask);
            let now = format!("{} {}", r.code, r.state());
            if now != last {
                println!("OBSERVED: after {:?}: {r}", started.elapsed());
                last = now;
            }
            Some((find(&r, "claude")?, find(&r, "codex")?))
        },
        || format!("{}\n{}", root.ctl(&ask), root.plugin_logs()),
    );
    println!("OBSERVED: {claude_run}");
    println!("OBSERVED: {codex_run}");
    println!(
        "OBSERVED: the plugin's process: {:?}",
        root.running("agents.exe")
    );
    for (run, dir) in [(&claude_run, &work), (&codex_run, &sub)] {
        let cwd = run["cwd"].as_str().unwrap_or_default();
        assert!(
            cwd.eq_ignore_ascii_case(&dir.display().to_string()),
            "{run}"
        );
        assert_ne!(run["state"], "ended", "{run}");
        assert_eq!(run["in_pane"], true, "{run}");
        assert_eq!(run["ended_ms"], Value::Null, "{run}");
    }
    let r = root.ctl(&["agents", "runs", "--under", "sub", "--json"]);
    assert!(find(&r, "codex").is_some(), "{r}");
    assert!(find(&r, "claude").is_none(), "only what ran below it: {r}");

    let r = root.ctl(&["agents", "list", "--json"]);
    println!("OBSERVED: agents list: {r}");
    assert_eq!((r.code, r.state().as_str()), (0, "on"), "{r}");
    let known = |name: &str| r.lines().iter().any(|v| v["name"] == name);
    assert!(known("claude") && known("codex"), "{r}");

    // The agent ends with its pane.
    root.done(&["kill", "-t", &format!("%{first}"), "-y", "--json"]);
    let ended = until(
        "the end of the run",
        SLOW,
        || {
            let run = find(&root.ctl(&ask), "claude")?;
            (run["state"] == "ended").then_some(run)
        },
        || format!("{}\n{}", root.ctl(&ask), root.plugin_logs()),
    );
    println!("OBSERVED: {ended}");
    assert!(ended["ended_ms"].is_u64(), "{ended}");
    let still = find(&root.ctl(&ask), "codex").expect("the other run");
    assert_ne!(still["state"], "ended", "{still}");
    root.done(&["kill", "-t", &format!("%{second}"), "-y", "--json"]);
    let ended = until(
        "the end of the script's run",
        SLOW,
        || {
            let run = find(&root.ctl(&ask), "codex")?;
            (run["state"] == "ended").then_some(run)
        },
        || format!("{}\n{}", root.ctl(&ask), root.plugin_logs()),
    );
    println!("OBSERVED: {ended}");
    assert!(ended["ended_ms"].is_u64(), "{ended}");

    // Switched off while the daemon runs.
    root.config(&format!("[plugins]\ndisabled = [\"{AGENTS}\"]\n"));
    let r = root.ctl(&ask);
    println!("OBSERVED: switched off: {r}");
    assert_eq!((r.code, r.state().as_str()), (4, "off"), "{r}");
    until(
        "the plugin's process to end",
        WAIT,
        || root.running("agents.exe").is_empty().then_some(()),
        || format!("{:?} still run", root.running("agents.exe")),
    );
    println!("OBSERVED: the plugin's process ended once it was switched off");

    // Switched off when the daemon starts.
    root.done(&["kill-server", "-y"]);
    root.start("again");
    tab_again(&root, &claude);
    std::thread::sleep(Duration::from_secs(8));
    for ask in [&ask[..], &["agents", "list", "--json"]] {
        let r = root.ctl(ask);
        assert_eq!((r.code, r.state().as_str()), (4, "off"), "{r}");
        assert!(!r.lines().iter().any(|v| v["type"] == "run"), "{r}");
    }
    let left = root.running("agents.exe");
    assert!(left.is_empty(), "a plugin that is off runs: {left:?}");
}

/// An agent in a tab of the session `again`.
fn tab_again(root: &Root, claude: &Path) {
    let claude = claude.display().to_string();
    root.done(&[
        "new-tab", "-t", "=again", "-d", "--json", "--", &claude, "/d",
    ]);
}

/// Broken, the first keys typed after switching to another session with the
/// session picker would be lost on Windows, or reach the session that was
/// left: the console's input would have two readers.
#[test]
fn the_client_goes_on_after_the_session_picker() {
    let root = Root::new("picker", "[plugins]\nenabled = false\n");
    let one = root.start("first");
    let two = root.start("second");
    let c = root.console(&root.session(), &["client", "attach", "-t", "first"], &[]);
    // The pseudoconsole of this Windows may keep the alternate screen to
    // itself, so the client is known by its status line.
    c.shows("first");
    c.typed("echo ONE-%OS%\r");
    root.shows(one, "ONE-Windows_NT");
    c.typed("\x02");
    c.typed("s");
    c.shows("session (");
    println!("OBSERVED: the picker:\n{}", c.rows());
    // The answer and what is meant for the next session, in one piece.
    c.typed("second\recho TWO-%OS%\r");
    let shown = root.shows(two, "TWO-Windows_NT");
    c.typed("echo THREE-%OS%\r");
    root.shows(two, "THREE-Windows_NT");
    println!("OBSERVED: the second session:\n{shown}");
    println!("OBSERVED: the client:\n{}", c.rows());
    assert_eq!(shown.matches("echo TWO-").count(), 1, "{shown}");
    let first = root.screen(one);
    assert!(
        !first.contains("TWO") && !first.contains("THREE"),
        "keys went to the session that was left: {first}"
    );
    c.typed("\x02");
    c.typed("d");
    c.hides("TWO-Windows_NT");
    println!("OBSERVED: after detaching:\n{}", c.rows());
}

/// The settings of the Repositories screen: one location, no other plugin.
fn repositories(root: &Root, more: &str) -> PathBuf {
    let code = root.at("code");
    for r in ["alpha", "beta"] {
        repository(&code.join("group").join(r), &format!("on-{r}"));
    }
    root.config(&format!(
        "[plugins]\ndisabled = [\"{AGENTS}\", \"io.zerkersec.audit-log\"]\n\n\
         [plugin.\"{REPOSITORIES}\"]\nfolders = ['{}']\ngithub = false\n{more}\n",
        code.display()
    ));
    code.join("group").join("alpha")
}

/// Broken, Enter and the open keys of the Repositories screen would do
/// nothing on Windows: the session program not found from where the plugin
/// is installed, the tab in another folder, or an editor that is a `.cmd`
/// file not started.
#[test]
fn the_repositories_screen_opens_tabs() {
    let root = Root::new("tabs", "");
    let alpha = repositories(&root, "editor = \"myeditor\"");
    let program = root.plugin(REPOSITORIES, "repositories", None);
    std::fs::write(
        root.at("tools").join("myeditor.cmd"),
        "@echo EDITING\r\n@ping -n 60 127.0.0.1 >nul\r\n",
    )
    .expect("the editor");
    let first = root.start("work");
    let (work, at) = (
        root.at("work").display().to_string(),
        alpha.display().to_string(),
    );
    let v = root.done(&[
        "new-tab",
        "-t",
        "=work",
        "--json",
        "-c",
        &work,
        "--",
        &program.display().to_string(),
        "screen",
        "--at",
        &at,
    ]);
    let screen = v["pane"].as_u64().expect("a pane");
    println!("OBSERVED: the screen:\n{}", root.shows(screen, "on-alpha"));
    let target = format!("%{screen}");

    // The editor in a tab.
    root.done(&["send", "-t", &target, "--json", "e"]);
    let editor = root.new_pane(&[first, screen], &alpha);
    println!("OBSERVED: the editor:\n{}", root.shows(editor, "EDITING"));
    println!("OBSERVED: the screen says:\n{}", root.screen(screen));

    // A shell in a tab.
    root.done(&["send", "-t", &target, "--json", "--key", "Enter"]);
    let shell = root.new_pane(&[first, screen, editor], &alpha);
    root.done(&[
        "send",
        "-t",
        &format!("%{shell}"),
        "--json",
        "--enter",
        "echo IN-%OS%",
    ]);
    println!(
        "OBSERVED: the shell:\n{}",
        root.shows(shell, "IN-Windows_NT")
    );

    // Leaving ends the pane.
    root.done(&["send", "-t", &target, "--json", "q"]);
    until(
        "the screen's pane to end",
        WAIT,
        || {
            let left = root.panes();
            (!left.is_empty() && !left.iter().any(|p| p["id"].as_u64() == Some(screen)))
                .then_some(())
        },
        || root.screen(screen),
    );
}

/// Broken, an argument the editor's command line has would run a command in
/// the repository, or a tab that did not open would look like nothing had
/// happened: the screen passes a `.cmd` editor on by its full path.
#[test]
fn the_repositories_screen_passes_arguments_to_a_command_script() {
    for (tag, args, opens) in [
        ("args", r#""two words" "&echo.>ran.txt""#, true),
        ("refused", r#""two words" "%PATH%""#, false),
    ] {
        let root = Root::new(tag, "");
        let alpha = repositories(&root, &format!("editor = 'myeditor {args}'"));
        let program = root.plugin(REPOSITORIES, "repositories", None);
        std::fs::write(
            root.at("tools").join("myeditor.cmd"),
            "@echo EDITING [%1] [%2]\r\n@ping -n 60 127.0.0.1 >nul\r\n",
        )
        .expect("the editor");
        let first = root.start("work");
        let (program, at) = (program.display().to_string(), alpha.display().to_string());
        let v = root.done(&[
            "new-tab", "-t", "=work", "--json", "--", &program, "screen", "--at", &at,
        ]);
        let screen = v["pane"].as_u64().expect("a pane");
        root.shows(screen, "on-alpha");
        root.done(&["send", "-t", &format!("%{screen}"), "--json", "e"]);
        if opens {
            let editor = root.new_pane(&[first, screen], &alpha);
            let shown = root.shows(editor, "EDITING");
            println!("OBSERVED: the editor:\n{shown}");
            assert!(
                shown.contains(r#"EDITING ["two words"] ["&echo.>ran.txt"]"#),
                "{shown}"
            );
        } else {
            let shown = root.shows(screen, "did not open");
            println!("OBSERVED: the screen says:\n{shown}");
            assert_eq!(root.panes().len(), 2, "{:?}", root.panes());
        }
        assert!(!alpha.join("ran.txt").exists(), "an argument was run");
    }
}

/// The variable that makes this executable the holder of a console, below.
const HOLDER: &str = "WINPANES_HOLDER_RUNS";

/// Not a test by itself: in the console of the test below it runs the
/// program [`HOLDER`] names, and says whether the console's modes are the
/// same before and after.
#[test]
fn console_holder() {
    let Some(program) = std::env::var_os(HOLDER) else {
        return;
    };
    let before = crabitty_pty::console::save().expect("a console");
    let status = Command::new(program)
        .arg("screen")
        .env_remove(HOLDER)
        .status();
    let after = crabitty_pty::console::save().expect("a console");
    println!(
        "\r\nHELD same {} ended {:?}\r\n{before:?}\r\n{after:?}\r\nHELD END",
        before == after,
        status.ok().and_then(|s| s.code())
    );
    // Until the test has read it.
    let _ = std::io::stdin().read(&mut [0u8; 1]);
}

/// Broken, the shell after the Repositories screen would read keys as
/// escape sequences or show nothing that is typed: the console's modes
/// left as the screen, or the shell it ran in its place, had them.
#[test]
fn the_repositories_screen_gives_the_console_back() {
    let root = Root::new("modes", "");
    repositories(&root, "open_in = \"here\"");
    let program = root.plugin(REPOSITORIES, "repositories", None);
    let me = std::env::current_exe().expect("own path");
    let c = root.console(
        &me,
        &[
            "--exact",
            "console_holder",
            "--nocapture",
            "--test-threads=1",
        ],
        &[(HOLDER, &program.display().to_string())],
    );
    c.shows("NAME");
    // A shell in its place, and back.
    c.typed("\r");
    c.hides("NAME");
    c.typed("echo HERE-%OS%\r");
    c.shows("HERE-Windows_NT");
    c.typed("exit\r");
    c.shows("NAME");
    c.typed("q");
    c.shows("HELD END");
    let shown = c.rows();
    println!("OBSERVED: afterwards:\n{shown}");
    c.typed("\r");
    assert!(shown.contains("HELD same true ended Some(0)"), "{shown}");
    let t = c.0.lock();
    assert_eq!(t.active_screen(), Screen::Primary);
    let m = t.input_modes();
    assert!(!m.bracketed_paste && !m.focus_reporting, "{m:?}");
    assert_eq!(
        m.mouse_tracking,
        crabitty_vt_core::input::MouseTracking::Off
    );
}
