//! Windows: the session daemon and the commands of a program
//! that drives sessions, run for real against a private service (the
//! session executable cargo built, a pipe of the test's own, private
//! folders for the profile and the application data).
//!
//! The steps are those of a program that drives sessions: is the service
//! there, start a session detached with a program in a folder at a size
//! (which starts the service), list every pane with its facts, type text,
//! a key and a paste, read the screen with colours and history, add a tab
//! and a split, follow a pane's screen, close a pane, a tab and a session,
//! the pane facts with a program running and idle, a pane's folder after a
//! `cd` in `cmd` and in PowerShell, a close with a grace of a program that
//! ends in time and of one the close does not reach, and a process that
//! outlives its pane on purpose. Every step prints what it
//! saw on a line starting with `OBSERVED`, and the test goes on after a
//! step that failed: at its end it fails with the list of every step that
//! did not do what the product says it does, so one run answers them all.
//! Run with `--nocapture` to keep the lines of a passing run.
#![cfg(windows)]

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

/// How long a wait lasts before the step fails.
const WAIT: Duration = Duration::from_secs(30);

/// The session executable cargo built beside this test.
fn session_binary() -> PathBuf {
    let exe = std::env::current_exe().expect("test executable");
    let dir = exe.parent().and_then(Path::parent).expect("target dir");
    dir.join(format!(
        "{}{}",
        crabitty_brand::SESSION_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}

/// A command's outcome.
struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl Ran {
    /// The one JSON line of a `--json` answer.
    fn json(&self) -> Option<Value> {
        serde_json::from_str(self.out.trim_end()).ok()
    }
}

/// The private folders, the pipe and what every step saw.
struct Root {
    dir: PathBuf,
    bin: PathBuf,
    pipe: String,
    failed: Vec<String>,
}

impl Root {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let tag = format!(
            "{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(format!("winsvc-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["profile", "appdata", "local", "tmp", "work", r"work\sub"] {
            std::fs::create_dir_all(dir.join(sub)).expect("a private folder");
        }
        // The settings: the session daemon's own, nothing of
        // the person's.
        let cfg = dir.join("appdata").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(&cfg).expect("the settings folder");
        // The shell of a pane started without a program: Windows
        // PowerShell, with the shell integration (on by default).
        std::fs::write(
            cfg.join("config.toml"),
            "shell.program = 'powershell.exe'\nshell.args = ['-NoLogo']\n",
        )
        .expect("the settings file");
        Self {
            // Canonical: the folder a pane reports is the one the system
            // names (no short 8.3 names).
            dir: dunce(&dir),
            bin: session_binary(),
            pipe: format!(r"\\.\pipe\{}-winsvc-{tag}", crabitty_brand::DIR_NAME),
            failed: Vec::new(),
        }
    }

    fn work(&self) -> String {
        self.dir.join("work").display().to_string()
    }

    /// The whole environment of every process of this root: what Windows
    /// programs need, and private folders for the rest.
    fn command(&self, args: &[&str]) -> Command {
        let p = crabitty_brand::ENV_PREFIX;
        let d = |s: &str| self.dir.join(s);
        let mut c = Command::new(&self.bin);
        c.env_clear();
        // What Windows gives every process of a signed-in person, except
        // the folders made private below, `COMPUTERNAME` (the service
        // has to know this machine's name without it) and `PSModulePath`
        // (the test may be started from PowerShell 7, whose value is not
        // the one Windows PowerShell gives itself).
        for k in [
            "SystemRoot",
            "windir",
            "ComSpec",
            "PATH",
            "PATHEXT",
            "SystemDrive",
            "ProgramData",
            "ALLUSERSPROFILE",
            "PUBLIC",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "CommonProgramFiles",
            "CommonProgramFiles(x86)",
            "CommonProgramW6432",
            "USERNAME",
            "USERDOMAIN",
            "OS",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
            "PROCESSOR_IDENTIFIER",
            "PROCESSOR_LEVEL",
            "PROCESSOR_REVISION",
        ] {
            if let Some(v) = std::env::var_os(k) {
                c.env(k, v);
            }
        }
        c.env("USERPROFILE", d("profile"))
            .env("HOME", d("profile"))
            .env("APPDATA", d("appdata"))
            .env("LOCALAPPDATA", d("local"))
            .env("TEMP", d("tmp"))
            .env("TMP", d("tmp"))
            .env(format!("{p}_SESSIOND_SOCKET"), &self.pipe)
            .args(args)
            .current_dir(d("work"))
            .stdin(Stdio::null());
        c
    }

    /// `ctl ARGS`, waited for (at most [`WAIT`]: a hang is a failure).
    fn ctl(&self, args: &[&str]) -> Ran {
        let mut a = vec!["ctl"];
        a.extend_from_slice(args);
        let mut child = self
            .command(&a)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("ctl {args:?}: {e}"));
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        // Read as it comes: a stream another process still holds open
        // (a service started by the command that inherited it) never ends,
        // and that is a failure to see, not a hang of the test.
        let read = |mut r: Box<dyn std::io::Read + Send>| {
            let text = std::sync::Arc::new(std::sync::Mutex::new((String::new(), false)));
            let t = text.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match r.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => t
                            .lock()
                            .unwrap()
                            .0
                            .push_str(&String::from_utf8_lossy(&buf[..n])),
                    }
                }
                t.lock().unwrap().1 = true;
            });
            text
        };
        let (o, e) = (read(Box::new(out)), read(Box::new(err)));
        let end = Instant::now() + WAIT;
        let mut code = loop {
            if let Some(st) = child.try_wait().expect("wait") {
                break st.code().unwrap_or(-1);
            }
            if Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                break -2;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let ended = Instant::now() + Duration::from_secs(5);
        while !(o.lock().unwrap().1 && e.lock().unwrap().1) && Instant::now() < ended {
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut err = e.lock().unwrap().0.clone();
        if !(o.lock().unwrap().1 && e.lock().unwrap().1) {
            err.push_str(
                " [the command ended, but its output stayed open: another process holds it]",
            );
            code = -3;
        }
        Ran {
            code,
            out: o.lock().unwrap().0.clone(),
            err,
        }
    }

    /// Records a step: prints what it saw, and remembers a failure.
    fn step(&mut self, name: &str, ok: bool, r: &Ran) {
        let cut = |s: &str| s.chars().take(600).collect::<String>();
        println!(
            "OBSERVED: {name}: {} (exit {}) stdout: {} stderr: {}",
            if ok { "ok" } else { "FAILED" },
            r.code,
            cut(r.out.trim_end()),
            cut(r.err.trim_end())
        );
        if !ok {
            self.failed.push(format!("{name} (exit {})", r.code));
        }
    }

    /// `ctl ARGS` that must answer with exit 0 and one JSON line with
    /// `"v":1`; the line, when it came.
    fn json(&mut self, name: &str, args: &[&str]) -> Option<Value> {
        let r = self.ctl(args);
        let v = r.json();
        let ok = r.code == 0 && v.as_ref().is_some_and(|v| v["v"] == 1);
        self.step(name, ok, &r);
        v.filter(|_| ok)
    }

    /// Polls `ctl ARGS` until `f` holds for its output, at most `wait`.
    fn until(&self, args: &[&str], wait: Duration, f: impl Fn(&Ran) -> bool) -> (bool, Ran) {
        let end = Instant::now() + wait;
        loop {
            let r = self.ctl(args);
            if f(&r) {
                return (true, r);
            }
            if Instant::now() >= end {
                return (false, r);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// The position of pane `id` in `ls --json --panes`.
    fn position(&self, id: u64) -> Option<Value> {
        let v = self.ctl(&["ls", "--json", "--panes"]).json()?;
        v["sessions"]
            .as_array()?
            .iter()
            .flat_map(|s| s["positions"].as_array().cloned().unwrap_or_default())
            .find(|p| p["id"].as_u64() == Some(id))
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        // The service ends, whoever started it.
        let _ = self.ctl(&["kill-server", "-y"]);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Whether process `pid` runs (`tasklist`, which every Windows has).
fn alive(pid: u64) -> bool {
    let out = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .stdin(Stdio::null())
        .output();
    out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
}

/// The process id a pane's program wrote to `file`, waited for.
fn pid_in(file: &Path, wait: Duration) -> Option<u64> {
    let end = Instant::now() + wait;
    loop {
        if let Some(pid) = std::fs::read_to_string(file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            return Some(pid);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Whether a listed program name is `name` (`.exe` and case aside).
fn program_is(v: &Value, name: &str) -> bool {
    v["program"].as_str().is_some_and(|p| {
        let p = p.to_ascii_lowercase();
        p.strip_suffix(".exe").unwrap_or(&p) == name
    })
}

/// `p` canonical, without the `\\?\` prefix `canonicalize` adds on
/// Windows (the form a shell reports).
fn dunce(p: &Path) -> PathBuf {
    let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = c.display().to_string();
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
}

fn id(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

fn screen_text(r: &Ran) -> String {
    r.json()
        .and_then(|v| {
            v["rows"].as_array().map(|rows| {
                rows.iter()
                    .filter_map(|r| r["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        })
        .unwrap_or_default()
}

#[test]
fn a_program_drives_sessions_on_windows() {
    let mut root = Root::new();
    let work = root.work();
    let sub = format!(r"{work}\sub");
    println!("OBSERVED: private root {}", root.dir.display());

    // ---- Is it there: the commands' own features, and no service yet.
    root.json("features --json", &["features", "--json"]);
    let r = root.ctl(&["ls", "--json"]);
    root.step(
        "ls --json before the service runs (exit 4)",
        r.code == 4,
        &r,
    );

    // ---- A session, detached, with its program in a folder at a size:
    // the service starts on demand.
    let made = root.json(
        "new -d (starts the service)",
        &[
            "new", "-d", "--json", "-s", "work-1", "--size", "100x30", "-c", &work, "--",
            "cmd.exe", "/d",
        ],
    );
    let Some(made) = made else {
        let r = root.ctl(&["ls", "--json"]);
        root.step("ls --json after a failed start", false, &r);
        panic!("no session could be started: {:?}", root.failed);
    };
    let p = id(&made["pane"]);
    let pane = format!("%{p}");
    let (ok, r) = root.until(&["capture", "-t", &pane, "--json"], WAIT, |r| {
        screen_text(r).contains('>')
    });
    root.step("capture shows the program's prompt", ok, &r);

    // ---- Every pane with its facts.
    let r = root.ctl(&["ls", "--json", "--panes"]);
    let v = r.json();
    let automation = v
        .as_ref()
        .is_some_and(|v| v["service"]["automation"] == true);
    root.step(
        "ls --json --panes (service.automation)",
        r.code == 0 && automation,
        &r,
    );
    let pos = root.position(p);
    let facts = pos.clone().unwrap_or_default();
    println!(
        "OBSERVED: pane facts: pid {} cwd {} program {} title {} running {} tab_name {}",
        facts["pid"],
        facts["cwd"],
        facts["program"],
        facts["title"],
        facts["running"],
        facts["tab_name"]
    );
    let r = Ran {
        code: 0,
        out: facts.to_string(),
        err: String::new(),
    };
    root.step(
        "the pane is listed with its process id",
        facts["pid"].as_u64().is_some_and(|x| x > 0),
        &r,
    );
    root.step(
        "the pane is listed in the folder it started in",
        facts["cwd"].as_str() == Some(work.as_str()),
        &r,
    );
    // The program is named while nothing else runs in the pane; asked
    // again for a while, so a moment's start-up is not taken for more.
    let end = Instant::now() + Duration::from_secs(10);
    let mut named = facts;
    while !named["program"].as_str().is_some_and(|s| !s.is_empty()) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(250));
        named = root.position(p).unwrap_or_default();
    }
    println!(
        "OBSERVED: ten seconds later: program {} running {}",
        named["program"], named["running"]
    );
    let r = Ran {
        code: 0,
        out: named.to_string(),
        err: String::new(),
    };
    root.step(
        "the pane is listed with its program",
        named["program"].as_str().is_some_and(|s| !s.is_empty()),
        &r,
    );
    // An idle `cmd` (started with switches that run nothing) is a shell at
    // its prompt: nothing runs, and the program is `cmd` itself.
    root.step(
        "an idle cmd is not running and is its own program",
        named["running"] == false && program_is(&named, "cmd"),
        &r,
    );

    // ---- The facts while a program runs in the pane, and after it ended.
    root.json(
        "send ping to cmd",
        &[
            "send",
            "-t",
            &pane,
            "--json",
            "--enter",
            "ping -n 20 127.0.0.1",
        ],
    );
    let end = Instant::now() + Duration::from_secs(20);
    let mut busy = Value::Null;
    while Instant::now() < end {
        busy = root.position(p).unwrap_or_default();
        if busy["running"] == true && program_is(&busy, "ping") {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    println!(
        "OBSERVED: cmd running ping: running {} program {}",
        busy["running"], busy["program"]
    );
    let r = Ran {
        code: 0,
        out: busy.to_string(),
        err: String::new(),
    };
    root.step(
        "a running program is listed as running, by its name",
        busy["running"] == true && program_is(&busy, "ping"),
        &r,
    );
    // The ping has printed, so it is attached to the pane's console. A
    // Ctrl+C that arrives before a new program has attached does not reach
    // it: sent the moment the program was listed, the key once left the
    // ping running (the ping's own lines have "bytes="; the typed command
    // does not).
    let (printed, _) = root.until(&["capture", "-t", &pane, "--json"], WAIT, |r| {
        screen_text(r).to_lowercase().contains("bytes=")
    });
    println!("OBSERVED: the ping printed before Ctrl+C is sent: {printed}");
    // Ctrl+C stops it: the ping would run about nineteen seconds by
    // itself (and so ends either way before the steps below type).
    let sent = Instant::now();
    root.json(
        "send Ctrl+C to the running program",
        &["send", "-t", &pane, "--json", "--key", "C-c"],
    );
    let end = Instant::now() + Duration::from_secs(8);
    let mut after = Value::Null;
    while Instant::now() < end {
        after = root.position(p).unwrap_or_default();
        if after["running"] == false && program_is(&after, "cmd") {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    println!(
        "OBSERVED: {:?} after Ctrl+C: running {} program {}",
        sent.elapsed(),
        after["running"],
        after["program"]
    );
    let r = Ran {
        code: 0,
        out: after.to_string(),
        err: String::new(),
    };
    root.step(
        "Ctrl+C stops the program that runs in the pane",
        after["running"] == false && program_is(&after, "cmd"),
        &r,
    );
    let end = Instant::now() + Duration::from_secs(30);
    let mut idle = after;
    while Instant::now() < end {
        if idle["running"] == false && program_is(&idle, "cmd") {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
        idle = root.position(p).unwrap_or_default();
    }
    println!(
        "OBSERVED: cmd after the ping ended: running {} program {}",
        idle["running"], idle["program"]
    );
    let r = Ran {
        code: 0,
        out: idle.to_string(),
        err: String::new(),
    };
    root.step(
        "after the program ended the pane is idle again",
        idle["running"] == false && program_is(&idle, "cmd"),
        &r,
    );

    // ---- Typing: text, a key, a paste.
    root.json(
        "send text",
        &["send", "-t", &pane, "--json", "echo MARK-41"],
    );
    root.json(
        "send --key Enter",
        &["send", "-t", &pane, "--json", "--key", "Enter"],
    );
    let (ok, r) = root.until(&["capture", "-t", &pane, "--json"], WAIT, |r| {
        screen_text(r).lines().any(|l| l.trim() == "MARK-41")
    });
    root.step("the typed command ran (its output on the screen)", ok, &r);
    root.json(
        "send --paste",
        &[
            "send",
            "-t",
            &pane,
            "--json",
            "--paste",
            "--",
            "echo PASTED-42",
        ],
    );
    root.json(
        "send --key Enter after the paste",
        &["send", "-t", &pane, "--json", "--key", "Enter"],
    );
    let (ok, r) = root.until(&["capture", "-t", &pane, "--json"], WAIT, |r| {
        screen_text(r).lines().any(|l| l.trim() == "PASTED-42")
    });
    root.step("the pasted command ran", ok, &r);

    // ---- Reading with colours, the screen and history apart.
    let c = root.json(
        "capture --styled --screen --history",
        &[
            "capture",
            "-t",
            &pane,
            "--json",
            "--styled",
            "--screen",
            "--history",
            "50",
        ],
    );
    if let Some(c) = c {
        println!(
            "OBSERVED: capture: size {} cursor {} alt_screen {} rows {} history {}",
            c["size"],
            c["cursor"],
            c["alt_screen"],
            c["rows"].as_array().map_or(0, Vec::len),
            c["history"].as_array().map_or(0, Vec::len)
        );
    }

    // ---- A tab and a split.
    let tab = root.json(
        "new-tab",
        &[
            "new-tab", "-t", "=work-1", "-d", "--title", "second", "-c", &work, "--json", "--",
            "cmd.exe", "/d",
        ],
    );
    let p2 = tab.as_ref().map(|t| id(&t["pane"]));
    let tab2 = tab.as_ref().map(|t| id(&t["tab"]));
    let split = p2.and_then(|p2| {
        root.json(
            "split",
            &[
                "split",
                "-t",
                &format!("%{p2}"),
                "-h",
                "-d",
                "--json",
                "-c",
                &sub,
                "--",
                "cmd.exe",
                "/d",
            ],
        )
    });
    let p3 = split.as_ref().map(|s| id(&s["pane"]));
    if let (Some(p2), Some(p3)) = (p2, p3) {
        let a = root.position(p2).unwrap_or_default();
        let b = root.position(p3).unwrap_or_default();
        let r = Ran {
            code: 0,
            out: format!("{a} {b}"),
            err: String::new(),
        };
        root.step(
            "the tab's name and the split's folder are listed",
            a["tab_name"] == "second" && b["cwd"].as_str() == Some(sub.as_str()),
            &r,
        );
    }

    // ---- Following a pane's screen.
    let mut stream = root
        .command(&["ctl", "stream", "--json", "-t", &pane])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("stream");
    let out = stream.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for l in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    let first = rx.recv_timeout(Duration::from_secs(15));
    let _ = stream.kill();
    let _ = stream.wait();
    let line = first.unwrap_or_default();
    let ok = serde_json::from_str::<Value>(&line).is_ok_and(|v| v["v"] == 1);
    let r = Ran {
        code: 0,
        out: line,
        err: String::new(),
    };
    root.step("stream gives a first frame", ok, &r);

    // ---- Folders: does the listing follow a `cd`? `cmd` reports no
    // folder; the system tells the folder its process is in.
    root.json(
        "send cd to cmd",
        &["send", "-t", &pane, "--json", "--enter", r"cd sub"],
    );
    let end = Instant::now() + Duration::from_secs(15);
    let mut cwd = Value::Null;
    while Instant::now() < end {
        cwd = root
            .position(p)
            .map(|f| f["cwd"].clone())
            .unwrap_or_default();
        if cwd.as_str() == Some(sub.as_str()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    println!("OBSERVED: cmd after `cd sub`: cwd {cwd}");
    let r = Ran {
        code: 0,
        out: cwd.to_string(),
        err: String::new(),
    };
    root.step(
        "cmd's folder follows its `cd` (read from the system)",
        cwd.as_str() == Some(sub.as_str()),
        &r,
    );
    // PowerShell with the shell integration reports its folder: the
    // configured shell, started without a program of the caller's (shell
    // integration is for the shell a pane starts on its own).
    let ps = root.json(
        "new -d with PowerShell",
        &["new", "-d", "--json", "-s", "ps-1", "-c", &work],
    );
    if let Some(ps) = ps {
        let q = id(&ps["pane"]);
        let qp = format!("%{q}");
        let (ok, r) = root.until(
            &["capture", "-t", &qp, "--json"],
            Duration::from_secs(60),
            |r| screen_text(r).contains("PS "),
        );
        root.step("PowerShell shows its prompt", ok, &r);
        // The first line typed into a new PowerShell, sent the moment its
        // prompt shows, and nothing typed after it: how long until the
        // line is taken (the pane counts as running) and until the folder
        // follows. Windows PowerShell loads the module of `cd` at its
        // first use, so the first line may take a while.
        let sent = Instant::now();
        root.json(
            "send cd to PowerShell",
            &["send", "-t", &qp, "--json", "--enter", "cd sub"],
        );
        let end = sent + Duration::from_secs(120);
        let mut cwd = Value::Null;
        let mut taken: Option<Duration> = None;
        while Instant::now() < end {
            let f = root.position(q).unwrap_or_default();
            if taken.is_none() && f["running"] == true {
                taken = Some(sent.elapsed());
            }
            cwd = f["cwd"].clone();
            if cwd.as_str() == Some(sub.as_str()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let followed = cwd.as_str() == Some(sub.as_str());
        println!(
            "OBSERVED: PowerShell's first line: taken after {taken:?}, folder followed {followed} after {:?}",
            sent.elapsed()
        );
        let r = Ran {
            code: 0,
            out: cwd.to_string(),
            err: String::new(),
        };
        root.step(
            "PowerShell's folder follows its `cd` (shell integration)",
            followed,
            &r,
        );
        let facts = root.position(q).unwrap_or_default();
        println!(
            "OBSERVED: PowerShell pane facts: pid {} cwd {} program {} running {}",
            facts["pid"], facts["cwd"], facts["program"], facts["running"]
        );
        let shown = root.ctl(&["capture", "-t", &qp, "--json"]);
        println!(
            "OBSERVED: PowerShell's screen after `cd sub`: {:?}",
            screen_text(&shown)
        );
        if !followed {
            // Does one more key make it go on? Observed only.
            let again = Instant::now();
            root.json(
                "send --key Enter to PowerShell",
                &["send", "-t", &qp, "--json", "--key", "Enter"],
            );
            let end = again + Duration::from_secs(30);
            let mut now = Value::Null;
            while Instant::now() < end {
                now = root
                    .position(q)
                    .map(|f| f["cwd"].clone())
                    .unwrap_or_default();
                if now.as_str() == Some(sub.as_str()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            println!(
                "OBSERVED: after one more Enter: cwd {now} after {:?}",
                again.elapsed()
            );
        }
        // The next line: PowerShell is warm now.
        let sent = Instant::now();
        root.json(
            "send a command to PowerShell",
            &["send", "-t", &qp, "--json", "--enter", "echo PS-MARK-7"],
        );
        let (ok, shown) = root.until(
            &["capture", "-t", &qp, "--json"],
            Duration::from_secs(30),
            |r| screen_text(r).lines().any(|l| l.trim() == "PS-MARK-7"),
        );
        println!(
            "OBSERVED: PowerShell ran the next typed line: {ok} after {:?}; screen: {:?}",
            sent.elapsed(),
            screen_text(&shown)
        );
        root.step(
            "PowerShell runs a line typed with its Enter",
            ok && sent.elapsed() < Duration::from_secs(10),
            &shown,
        );
        let facts = root.position(q).unwrap_or_default();
        println!(
            "OBSERVED: PowerShell pane facts after it: cwd {} program {} running {}",
            facts["cwd"], facts["program"], facts["running"]
        );
        // A close with a grace of a program that ends when its console
        // closes: answered without waiting for the grace.
        let started = Instant::now();
        let r = root.ctl(&["kill", "-t", "=ps-1", "-y", "--json", "--grace", "20s"]);
        let took = started.elapsed();
        println!(
            "OBSERVED: kill --grace 20s of PowerShell: {took:?}, exit {} stdout: {} stderr: {}",
            r.code,
            r.out.trim_end(),
            r.err.trim_end()
        );
        let ended = r
            .json()
            .is_some_and(|v| v["v"] == 1 && v["closed"] == "session" && v["session_ended"] == true);
        root.step(
            "kill --grace of a program that ends in time answers before the grace is over",
            r.code == 0 && ended && took < Duration::from_secs(15),
            &r,
        );
        // Gone already when the step passed.
        let _ = root.ctl(&["kill", "-t", "=ps-1", "-y"]);
    }

    // ---- A close with a grace of a pane whose program started a process
    // the close does not reach (in a console of its own), and a process
    // that outlives its pane on purpose (started through the system's
    // management service, outside the pane).
    let g = root.json(
        "new -d for the grace",
        &[
            "new", "-d", "--json", "-s", "grace-1", "-c", &work, "--", "cmd.exe", "/d",
        ],
    );
    if let Some(g) = g {
        let gp = format!("%{}", id(&g["pane"]));
        let (ok, r) = root.until(&["capture", "-t", &gp, "--json"], WAIT, |r| {
            screen_text(r).contains('>')
        });
        root.step("the grace pane shows its prompt", ok, &r);
        let stray_file = root.dir.join("work").join("stray.pid");
        let kept_file = root.dir.join("work").join("kept.pid");
        let stray_line = format!(
            "powershell -NoProfile -Command \"$p = Start-Process ping -ArgumentList '-n','300','127.0.0.1' -WindowStyle Hidden -PassThru; Set-Content -Path '{}' -Value $p.Id\"",
            stray_file.display()
        );
        root.json(
            "send: start a process in a console of its own",
            &["send", "-t", &gp, "--json", "--enter", &stray_line],
        );
        let stray = pid_in(&stray_file, Duration::from_secs(60));
        let kept_line = format!(
            "powershell -NoProfile -Command \"$r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{CommandLine='ping -n 300 127.0.0.1'}}; Set-Content -Path '{}' -Value $r.ProcessId\"",
            kept_file.display()
        );
        root.json(
            "send: start a process outside the pane",
            &["send", "-t", &gp, "--json", "--enter", &kept_line],
        );
        let kept = pid_in(&kept_file, Duration::from_secs(60));
        println!(
            "OBSERVED: started in a console of its own: {stray:?} (alive {:?}); outside the pane: {kept:?} (alive {:?})",
            stray.map(alive),
            kept.map(alive)
        );
        let started = Instant::now();
        let r = root.ctl(&["kill", "-t", "=grace-1", "-y", "--json", "--grace", "3s"]);
        let took = started.elapsed();
        println!(
            "OBSERVED: kill --grace 3s: {took:?}, exit {} stdout: {} stderr: {}",
            r.code,
            r.out.trim_end(),
            r.err.trim_end()
        );
        let ended = r
            .json()
            .is_some_and(|v| v["v"] == 1 && v["closed"] == "session" && v["session_ended"] == true);
        root.step(
            "kill --grace waits for the grace while a process is left",
            r.code == 0 && ended && took >= Duration::from_millis(2500),
            &r,
        );
        let end = Instant::now() + Duration::from_secs(15);
        while stray.is_some_and(alive) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(250));
        }
        let r = Ran {
            code: 0,
            out: format!(
                "stray {stray:?} alive {:?}; kept {kept:?} alive {:?}",
                stray.map(alive),
                kept.map(alive)
            ),
            err: String::new(),
        };
        println!("OBSERVED: after the grace: {}", r.out);
        root.step(
            "after the grace the process the close did not reach is ended",
            stray.is_some_and(|p| !alive(p)),
            &r,
        );
        root.step(
            "a process outside the pane is never touched",
            kept.is_some_and(alive),
            &r,
        );
        // Gone already when the step passed.
        let _ = root.ctl(&["kill", "-t", "=grace-1", "-y"]);
        for pid in [stray, kept].into_iter().flatten() {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/F"])
                .stdin(Stdio::null())
                .output();
        }
    }

    // ---- Closing: a pane, a tab, the session.
    if let Some(p3) = p3 {
        root.json(
            "kill a pane",
            &["kill", "-t", &format!("%{p3}"), "-y", "--json"],
        );
    }
    if let Some(t2) = tab2 {
        root.json(
            "kill a tab",
            &["kill", "-t", &format!("@{t2}"), "-y", "--json"],
        );
    }
    let r = root.ctl(&["ls", "--json", "--panes"]);
    let left: Vec<u64> = r
        .json()
        .and_then(|v| {
            v["sessions"].as_array().map(|s| {
                s.iter()
                    .flat_map(|s| s["positions"].as_array().cloned().unwrap_or_default())
                    .map(|p| id(&p["id"]))
                    .collect()
            })
        })
        .unwrap_or_default();
    root.step("only the first pane is left", left == [p], &r);
    root.json(
        "kill the session",
        &["kill", "-t", "=work-1", "-y", "--json"],
    );
    let r = root.ctl(&["ls", "--json"]);
    let none = r
        .json()
        .is_some_and(|v| v["sessions"].as_array().is_some_and(Vec::is_empty));
    root.step("no session is left", r.code == 0 && none, &r);

    let failed = std::mem::take(&mut root.failed);
    assert!(
        failed.is_empty(),
        "steps that failed on Windows: {failed:#?}"
    );
}
