use super::*;

fn program(exe: Option<&str>, comm: Option<&str>, args: &[&str]) -> Program {
    Program {
        exe: exe.map(str::to_owned),
        comm: comm.map(str::to_owned),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
    }
}

/// The matching table of the module docs, case by case. Broken, an agent
/// started as a plain program, behind a link named after its version,
/// through a script runner or a `.cmd` file would be missed, or a program
/// whose name only looks like the declared one would be listed.
#[test]
fn the_matching_table() {
    let (prog, scr, cmd) = (Rule::Program, Rule::Script, Rule::CmdScript);
    let unix: &[(&str, Program, Option<Rule>)] = &[
        // A plain binary.
        (
            "claude",
            program(Some("claude"), Some("claude"), &["claude"]),
            Some(prog),
        ),
        // Installed as a link to a file named after its version: the
        // process table's name and the first argument say `claude`.
        (
            "claude",
            program(Some("2.0.31"), Some("claude"), &["claude", "--resume"]),
            Some(prog),
        ),
        (
            "claude",
            program(
                Some("2.0.31"),
                Some("2.0.31"),
                &["/home/u/.local/bin/claude"],
            ),
            Some(prog),
        ),
        // Linux keeps 15 bytes of the name.
        (
            "an-agent-with-a-long-name",
            program(Some("x"), Some("an-agent-with-a"), &["x"]),
            Some(prog),
        ),
        // A node wrapper (an npm install), with options and without.
        (
            "codex",
            program(
                Some("node"),
                Some("node"),
                &["node", "/usr/lib/node_modules/@openai/codex/bin/codex.js"],
            ),
            Some(scr),
        ),
        (
            "claude",
            program(
                Some("node"),
                Some("node"),
                &["node", "--no-warnings", "/x/claude.mjs", "-p"],
            ),
            Some(scr),
        ),
        (
            "codex",
            program(Some("bun"), Some("bun"), &["bun", "run", "/x/codex.cjs"]),
            Some(scr),
        ),
        (
            "codex",
            program(
                Some("deno"),
                Some("deno"),
                &["deno", "run", "-A", "/x/codex.js"],
            ),
            Some(scr),
        ),
        (
            "claude",
            program(
                Some("python3.12"),
                Some("python3.12"),
                &["python3", "-u", "/x/claude.py"],
            ),
            Some(scr),
        ),
        // The runner known by its process-table name only.
        (
            "codex",
            program(None, Some("node"), &["node", "codex.js"]),
            Some(scr),
        ),
        // Copilot CLI: a native program (its first thread may give the
        // process table another name), below npm's `node` when npm
        // installed it (`an_installed_link_names_its_script`).
        (
            "copilot",
            program(
                Some("copilot"),
                Some("MainThread"),
                &["/x/@github/copilot-linux-x64/copilot"],
            ),
            Some(prog),
        ),
        (
            "copilot",
            program(
                Some("node"),
                Some("node"),
                &["node", "/x/@github/copilot/npm-loader.js"],
            ),
            None,
        ),
        // opencode: npm names the file `opencode.exe` on every system. It
        // is found by its first argument when it is started by its name,
        // else only when `opencode.exe` is declared too.
        (
            "opencode",
            program(Some("opencode"), Some("opencode"), &["opencode", "."]),
            Some(prog),
        ),
        (
            "opencode",
            program(Some("opencode.exe"), Some("opencode.exe"), &["opencode"]),
            Some(prog),
        ),
        (
            "opencode",
            program(
                Some("opencode.exe"),
                Some("opencode.exe"),
                &["/x/bin/opencode.exe"],
            ),
            None,
        ),
        (
            "opencode.exe",
            program(
                Some("opencode.exe"),
                Some("opencode.exe"),
                &["/x/bin/opencode.exe"],
            ),
            Some(prog),
        ),
        // Antigravity's terminal command, not its editor's.
        (
            "agy",
            program(Some("agy"), Some("agy"), &["/home/u/.local/bin/agy", "-c"]),
            Some(prog),
        ),
        (
            "agy",
            program(Some("agy-ide"), Some("agy-ide"), &["agy-ide"]),
            None,
        ),
        // Look-alikes that must not match.
        (
            "claude",
            program(
                Some("claude-helper"),
                Some("claude-helper"),
                &["claude-helper"],
            ),
            None,
        ),
        (
            "claude",
            program(Some("myclaude"), Some("myclaude"), &["/bin/myclaude"]),
            None,
        ),
        (
            "claude",
            program(Some("Claude"), Some("Claude"), &["Claude"]),
            None,
        ),
        (
            "claude",
            program(Some("claude.exe"), Some("claude.exe"), &["claude.exe"]),
            None,
        ),
        (
            "claude",
            program(Some("node"), Some("node"), &["node", "/x/claude-tools.js"]),
            None,
        ),
        (
            "claude",
            program(Some("node"), Some("node"), &["node", "/x/cli.js", "claude"]),
            None,
        ),
        (
            "claude",
            program(Some("bash"), Some("bash"), &["bash", "/x/claude.js"]),
            None,
        ),
        (
            "claude",
            program(Some("vim"), Some("vim"), &["vim", "claude.md"]),
            None,
        ),
        (
            "claude",
            program(
                Some("pythonista"),
                Some("pythonista"),
                &["pythonista", "claude.py"],
            ),
            None,
        ),
        (
            "claude",
            program(Some("node"), Some("node"), &["node"]),
            None,
        ),
        ("claude", program(None, None, &[]), None),
    ];
    for (name, p, want) in unix {
        assert_eq!(
            match_rule(name, p, false),
            *want,
            "{name} {p:?} (Linux, macOS)"
        );
    }
    let windows: &[(&str, Program, Option<Rule>)] = &[
        ("claude", program(Some("claude.exe"), None, &[]), Some(prog)),
        ("claude", program(Some("CLAUDE.EXE"), None, &[]), Some(prog)),
        ("claude", program(Some("claude.cmd"), None, &[]), Some(prog)),
        ("claude", program(Some("claude.bat"), None, &[]), Some(prog)),
        (
            "codex",
            program(
                Some("node.exe"),
                None,
                &[
                    r"C:\Program Files\nodejs\node.exe",
                    r"C:\Users\u\AppData\Roaming\npm\node_modules\@openai\codex\bin\codex.js",
                ],
            ),
            Some(scr),
        ),
        (
            "codex",
            program(Some("Node.EXE"), None, &["node", r"C:\x\CODEX.JS"]),
            Some(scr),
        ),
        (
            "claude",
            program(
                Some("cmd.exe"),
                None,
                &[
                    r"C:\WINDOWS\system32\cmd.exe",
                    "/d",
                    "/s",
                    "/c",
                    r"C:\Users\John Smith\AppData\Roaming\npm\claude.cmd --resume",
                ],
            ),
            Some(cmd),
        ),
        (
            "claude",
            program(
                Some("cmd.exe"),
                None,
                &["cmd", "/C", "claude.CMD", "-p", "hi"],
            ),
            Some(cmd),
        ),
        (
            "claude",
            program(Some("cmd.exe"), None, &["cmd", "/k", "\"claude.bat\""]),
            Some(cmd),
        ),
        (
            "copilot",
            program(Some("copilot.exe"), None, &[]),
            Some(prog),
        ),
        ("agy", program(Some("agy.exe"), None, &[]), Some(prog)),
        (
            "opencode",
            program(Some("opencode.exe"), None, &[]),
            Some(prog),
        ),
        // Look-alikes and what Windows does not look at.
        (
            "claude",
            program(Some("claude-helper.exe"), None, &[]),
            None,
        ),
        ("claude", program(Some("claude.exe.bak"), None, &[]), None),
        ("claude", program(Some("claude.ps1"), None, &[]), None),
        (
            "claude",
            program(Some("cmd.exe"), None, &["cmd", "/c", "notepad claude.cmd"]),
            None,
        ),
        (
            "claude",
            program(Some("cmd.exe"), None, &["cmd", "claude.cmd"]),
            None,
        ),
        (
            "claude",
            program(Some("cmd.exe"), None, &["cmd", "/c", "claude.cmdx"]),
            None,
        ),
        (
            "claude",
            program(Some("node.exe"), Some("claude"), &["claude"]),
            None,
        ),
        (
            "claude",
            program(Some("node.exe"), None, &["node", r"C:\x\cli.js"]),
            None,
        ),
    ];
    for (name, p, want) in windows {
        assert_eq!(match_rule(name, p, true), *want, "{name} {p:?} (Windows)");
    }
}

/// Broken, a runner's options or a `run` word would be taken for the
/// script, or a script would be looked for past the first eight words.
#[test]
fn the_first_script_argument() {
    let a = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<String>>();
    assert_eq!(
        script_argument(&a(&["node", "-x", "--y", "s.js"]), "node"),
        Some("s.js")
    );
    assert_eq!(
        script_argument(&a(&["bun", "run", "s.js"]), "bun"),
        Some("s.js")
    );
    assert_eq!(
        script_argument(&a(&["node", "run", "s.js"]), "node"),
        Some("run")
    );
    assert_eq!(script_argument(&a(&["node"]), "node"), None);
    let mut long = vec!["node"];
    long.extend(std::iter::repeat_n("-o", MAX_SCRIPT_SCAN));
    long.push("late.js");
    assert_eq!(script_argument(&a(&long), "node"), None);
    assert_eq!(runner("python3", false).as_deref(), Some("python3"));
    assert_eq!(runner("PYTHON3.EXE", true).as_deref(), Some("python3"));
    assert_eq!(runner("python3-config", false), None);
    assert_eq!(runner("node.exe", false), None, "no .exe outside Windows");
    assert_eq!(
        cmd_script(&a(&["cmd", "/d", "/c", "\"C:\\a b\\x.cmd\" y"])).as_deref(),
        Some("C:\\a b\\x.cmd")
    );
    // The line a pane's command script is started with, as the C runtime's
    // rules split it.
    assert_eq!(
        cmd_script(&a(&[
            "C:\\Windows\\System32\\cmd.exe",
            "/e:ON",
            "/v:OFF",
            "/d",
            "/c",
            "C:\\a",
            "b\\x.cmd two",
            "words last",
        ]))
        .as_deref(),
        Some("C:\\a b\\x.cmd")
    );
    assert_eq!(cmd_script(&a(&["cmd", "/c", "dir"])), None);
}

/// Broken, an npm install whose script is not named after the program
/// (Claude Code's `cli.js`) would be missed on Linux and macOS, or any
/// script would match.
#[cfg(unix)]
#[test]
fn an_installed_link_names_its_script() {
    let root = std::env::temp_dir().join(format!("proclist-installed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::create_dir_all(root.join("lib/pkg")).unwrap();
    std::fs::write(root.join("lib/pkg/cli.js"), "//").unwrap();
    std::fs::write(root.join("lib/pkg/other.js"), "//").unwrap();
    std::fs::write(root.join("lib/pkg/native"), "").unwrap();
    std::os::unix::fs::symlink("../lib/pkg/cli.js", root.join("bin/probe-agent")).unwrap();
    std::os::unix::fs::symlink("../lib/pkg/native", root.join("bin/probe-native")).unwrap();
    let dirs = vec![root.join("missing"), root.join("bin")];
    let found = installed_in(&dirs, &["probe-agent", "probe-native", "absent"]);
    let cli = std::fs::canonicalize(root.join("lib/pkg/cli.js")).unwrap();
    assert_eq!(found, vec![("probe-agent".to_owned(), cli.clone())]);
    let abs = cli.to_string_lossy().into_owned();
    assert_eq!(installed_match(&found, &abs, None), Some("probe-agent"));
    let lib = root.join("lib");
    assert_eq!(
        installed_match(&found, "pkg/cli.js", Some(&lib)),
        Some("probe-agent")
    );
    assert_eq!(
        installed_match(&found, "pkg/cli.js", None),
        None,
        "no folder known"
    );
    assert_eq!(installed_match(&found, "pkg/other.js", Some(&lib)), None);
    assert_eq!(installed_match(&[], &abs, None), None);
    // Through the link itself, as `node bin/probe-agent` starts it.
    let via = root.join("bin/probe-agent").to_string_lossy().into_owned();
    assert_eq!(installed_match(&found, &via, None), Some("probe-agent"));
    let _ = std::fs::remove_dir_all(&root);
}

/// Broken, the walk would run forever on a cycle, past its bound, report
/// a parent that ended as part of the chain, or fail instead of stopping.
#[test]
fn the_walk_is_bounded_and_stops_where_a_process_ended() {
    use std::collections::HashMap;
    let tree: HashMap<u32, u32> = [(100, 50), (50, 10), (10, 1), (1, 0)].into_iter().collect();
    let parent = |p: u32| tree.get(&p).copied();
    assert_eq!(walk(100, &parent), [100, 50, 10, 1]);
    assert_eq!(walk(1, &parent), [1]);
    assert!(walk(0, &parent).is_empty());
    assert!(walk(77, &parent).is_empty(), "no such process");
    // 50 ended between reading 100's parent and reading its own.
    let gone: HashMap<u32, u32> = [(100, 50), (10, 1), (1, 0)].into_iter().collect();
    assert_eq!(walk(100, &|p| gone.get(&p).copied()), [100]);
    // A cycle and a process naming itself.
    let cycle: HashMap<u32, u32> = [(5, 6), (6, 5)].into_iter().collect();
    assert_eq!(walk(5, &|p| cycle.get(&p).copied()), [5, 6]);
    let me: HashMap<u32, u32> = [(5, 5)].into_iter().collect();
    assert_eq!(walk(5, &|p| me.get(&p).copied()), [5]);
    // Deeper than the bound: the process and MAX_CHAIN parents.
    let deep: HashMap<u32, u32> = (2..500).map(|p| (p + 1, p)).collect();
    let chain = walk(400, &|p| deep.get(&p).copied());
    assert_eq!(chain.len(), MAX_CHAIN + 1);
    assert_eq!(chain[0], 400);
    assert_eq!(chain[MAX_CHAIN], 400 - MAX_CHAIN as u32);
}

/// Broken, a hostile process name (spaces, parentheses, what looks like
/// the fields after it) would move the parent or the start time, or
/// another account's process would be taken for this one's.
#[test]
fn linux_lines_parse_with_hostile_names() {
    // Fields 10 to 21, then `starttime` (22) and two more.
    let tail = "1 2 3 4 5 6 7 8 9 10 11 12 5000 999 888";
    for name in [
        "sh",
        "my tool",
        "a (b) c",
        ") S 1 1 1",
        "((",
        "x) R 7 (y",
        "",
    ] {
        let line = format!("977 ({name}) S 4321 977 977 34817 977 4194304 {tail}\n");
        let s = parse_stat(&line).unwrap_or_else(|| panic!("{name:?}"));
        assert_eq!(
            (s.comm.as_str(), s.ppid, s.start, s.state),
            (name, 4321, 5000, 'S')
        );
        assert!(!s.ended());
    }
    let z = format!("9 (z) Z 1 9 9 0 -1 4194304 {tail}");
    assert!(parse_stat(&z).unwrap().ended());
    assert_eq!(parse_stat("9 (z) SS 1"), None);
    assert_eq!(parse_stat("9 z S 1"), None);
    assert_eq!(parse_stat("9 (z) S 1 2 3"), None, "no start time");
    assert_eq!(parse_stat(&"(".repeat(MAX_STAT + 1)), None);
    let status = "Name:\tsh\nUmask:\t0022\nUid:\t1000\t0\t0\t0\nGid:\t1000\t1000\t1000\t1000\n";
    assert_eq!(parse_status_uids(status), Some((1000, 0)));
    assert_eq!(parse_status_uids("Name:\tx\n"), None);
    assert_eq!(parse_status_uids("Uid:\tx\t1\n"), None);
    assert!(account_keeps(1000, 1000, 1000));
    assert!(!account_keeps(0, 0, 1000), "root's process");
    assert!(
        !account_keeps(1000, 0, 1000),
        "a program that changed to root"
    );
    assert!(!account_keeps(0, 1000, 1000));
    assert!(!account_keeps(1001, 1001, 1000), "another account's");
    assert_eq!(
        split_cmdline(b"node\0/x/cli.js\0--resume\0"),
        ["node", "/x/cli.js", "--resume"]
    );
    assert_eq!(split_cmdline(b"claude"), ["claude"]);
    assert!(split_cmdline(b"").is_empty());
    assert_eq!(split_cmdline(&b"a\0".repeat(100)).len(), ARGS_KEPT);
    assert_eq!(
        exe_name(Path::new("/usr/bin/node")).as_deref(),
        Some("node")
    );
    assert_eq!(
        exe_name(Path::new("/opt/x/2.0.31 (deleted)")).as_deref(),
        Some("2.0.31")
    );
    assert_eq!(exe_name(Path::new("/")), None);
    let mut b = 2i32.to_ne_bytes().to_vec();
    b.extend_from_slice(b"/usr/local/bin/node\0\0\0node\0x.js\0");
    assert_eq!(procargs2_exec_path(&b), Some(&b"/usr/local/bin/node"[..]));
    assert_eq!(procargs2_exec_path(&[1, 0]), None);
    assert_eq!(procargs2_exec_path(&[1, 0, 0, 0, 0]), None);
    assert!(valid_name("claude") && valid_name("codex_2.x-y"));
    assert!(
        !valid_name("") && !valid_name(".x") && !valid_name("a/b") && !valid_name(&"a".repeat(65))
    );
}

/// A child that runs until it is ended, started in `dir` as `program`.
struct Child(std::process::Child);

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Waits (by condition, at most 10 s) for `f` to give an answer.
fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if std::time::Instant::now() > end {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A copy of a program that runs a while, named `name` in `dir`, and the
/// arguments that keep it running.
fn long_runner(dir: &Path, name: &str) -> (PathBuf, Vec<&'static str>) {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let to = dir.join(format!("{name}.exe"));
        std::fs::copy(root.join(r"System32\PING.EXE"), &to).unwrap();
        (to, vec!["-n", "60", "127.0.0.1"])
    }
    #[cfg(not(windows))]
    {
        let to = dir.join(name);
        std::fs::copy("/bin/sleep", &to).unwrap();
        (to, vec!["60"])
    }
}

/// Written to run unchanged on Linux, macOS and Windows. Broken, a
/// running program of this account with the declared name would be
/// missed, given the wrong parent, chain or folder, or a program whose
/// name only starts with the declared one would be listed.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_running_program_is_found_by_its_name_with_its_place() {
    let me = std::process::id();
    let dir = std::env::temp_dir().join(format!("proclist-find-{me}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let name = format!("crabprobe-{me}");
    let (exe, args) = long_runner(&dir, &name);
    let start = || {
        std::process::Command::new(&exe)
            .args(&args)
            .current_dir(&dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
    };
    // Another test of this process may start a program while the copy was
    // still open for writing: its child holds that file until it has
    // started, and the system refuses to run the copy meanwhile.
    let mut started = start();
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while started
        .as_ref()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::ExecutableFileBusy)
        && std::time::Instant::now() < limit
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
        started = start();
    }
    let child = Child(started.expect("the copied program starts"));
    let pid = child.0.id();
    let found = wait_for(|| {
        find(&[name.as_str(), "no-such-program-here"])
            .unwrap()
            .into_iter()
            .find(|f| f.pid == pid)
    })
    .expect("the child is listed");
    assert_eq!(found.name, name);
    assert_eq!(found.parent, me);
    assert_eq!(found.ancestors.first(), Some(&me));
    assert!(found.started > 0, "a start time");
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
    assert_eq!(
        found.cwd.as_deref().map(canon),
        Some(canon(&dir)),
        "its folder"
    );
    assert!(same_account(pid));
    // Only the declared name: a shorter one, another one or none at all
    // finds nothing of it.
    let short = "crabprobe";
    assert!(!find(&[short]).unwrap().iter().any(|f| f.pid == pid));
    assert!(find(&[]).unwrap().is_empty());
    assert!(
        find(&["../x"]).unwrap().is_empty(),
        "an invalid name is ignored"
    );
    drop(child);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Broken, a program run by a script runner (here Python, when the
/// machine has it) would be missed. Linux and macOS.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_script_run_by_python_is_found_by_its_script_name() {
    let me = std::process::id();
    let Some(python) = [
        "/usr/bin/python3",
        "/usr/local/bin/python3",
        "/opt/homebrew/bin/python3",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.is_file()) else {
        eprintln!("no python3 on this machine: the script rule was not run live");
        return;
    };
    let dir = std::env::temp_dir().join(format!("proclist-py-{me}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let name = format!("crabprobe_{me}");
    let script = dir.join(format!("{name}.py"));
    std::fs::write(&script, "import time\ntime.sleep(60)\n").unwrap();
    let child = Child(
        std::process::Command::new(&python)
            .arg(&script)
            .current_dir(&dir)
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("python starts"),
    );
    let pid = child.0.id();
    let found = wait_for(|| {
        find(&[name.as_str()])
            .unwrap()
            .into_iter()
            .find(|f| f.pid == pid)
    });
    assert!(found.is_some(), "the Python script is listed as {name}");
    drop(child);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Written to run unchanged on Linux, macOS and Windows. Broken, the
/// chain of a grandchild would miss its parent or this process, or a
/// process that is gone would give a chain.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn the_parent_chain_of_a_real_grandchild() {
    let me = std::process::id();
    #[cfg(windows)]
    let (child, grandchild) = {
        let child = Child(
            std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "ping -n 60 127.0.0.1 >NUL"])
                .stdin(std::process::Stdio::null())
                .spawn()
                .expect("cmd starts"),
        );
        let cid = child.0.id();
        let gc = wait_for(|| {
            crate::sys::winlist::rows()?
                .into_iter()
                .find(|(_, parent, name)| *parent == cid && name.eq_ignore_ascii_case("ping.exe"))
                .map(|(pid, _, _)| pid)
        })
        .expect("cmd started ping");
        (child, gc)
    };
    #[cfg(not(windows))]
    let (child, grandchild) = {
        use std::io::BufRead as _;
        let mut child = Child(
            std::process::Command::new("/bin/sh")
                .args(["-c", "sleep 60 & echo $!; wait"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("sh starts"),
        );
        let mut line = String::new();
        std::io::BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let gc: u32 = line.trim().parse().expect("the grandchild's pid");
        (child, gc)
    };
    let cid = child.0.id();
    let chain = parent_chain(grandchild);
    assert!(chain.len() >= 3, "{chain:?}");
    assert_eq!(&chain[..3], &[grandchild, cid, me], "{chain:?}");
    assert_eq!(parent_of(grandchild), Some(cid));
    assert_eq!(parent_of(cid), Some(me));
    assert_eq!(parent_chain(cid)[..2], [cid, me]);
    assert!(parent_chain(0).is_empty());
    assert!(parent_chain(u32::MAX - 3).is_empty(), "no such process");
    // The grandchild outlives its parent otherwise.
    #[cfg(unix)]
    {
        if let Some(p) = i32::try_from(grandchild)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
        }
    }
    #[cfg(windows)]
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &grandchild.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    drop(child);
    // Linux and macOS: a child that ended and was reaped has no chain,
    // unless its number was handed to a newer process meanwhile, which is
    // then not our child (Windows reuses numbers too soon to say this
    // there).
    #[cfg(unix)]
    {
        let mut c = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let gone = c.id();
        c.wait().unwrap();
        let chain = parent_chain(gone);
        assert!(chain.is_empty() || parent_of(gone) != Some(me), "{chain:?}");
    }
}
