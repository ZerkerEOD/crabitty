//! End to end on Linux, across processes (spec 4.2, 7.2): daemon autostart
//! with two racing starters and the spawn-plus-`setsid` rule, the bridge
//! as a real process on pipes, and SSH stdio through a throwaway `sshd`.
//!
//! This test runs without the libtest harness (`harness = false`): the
//! same executable is also the stand-in session executable (`<exe> daemon
//! --detach` becomes a fake daemon that echoes) and the bridge (`TE_ROLE=
//! bridge`), whose standard output must carry nothing but the daemon's
//! bytes, which libtest's own output would break.
//!
//! Everything lives in a fixture directory under `/tmp` made for each
//! test (a socket address holds at most 107 bytes). The SSH test starts
//! an unprivileged `sshd` on 127.0.0.1 with a private configuration, host
//! key, `known_hosts` and user key in the fixture (`ssh -F` the fixture's
//! configuration, `IdentityAgent none`, so nothing reads the user's
//! `~/.ssh` or agent; `PermitUserRC no` on the server), and skips with a
//! message where `sshd` cannot run that way. The remote command runs
//! through the login shell of this user, as `sshd` always does.

fn main() {
    #[cfg(target_os = "linux")]
    linux::main();
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::io::{BufRead as _, BufReader, Read, Write};
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitCode, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use crabitty_session_transport::{
        AskpassEnv, Autostart, Endpoint, Listener, PeerKind, SshFailure, SshOptions, SshTarget,
        Transport, TransportError, connect_local, connect_ssh_with, preamble, run_bridge,
        ssh_failure,
    };

    const ROLE: &str = "TE_ROLE";
    const ENDPOINT: &str = "TE_ENDPOINT";
    const LOG: &str = "TE_LOG";
    const STOP: &str = "TE_STOP";
    const SCRIPT: &str = "TE_SCRIPT";

    type Test = (&'static str, fn());

    const TESTS: &[Test] = &[
        ("autostart_race_threads", autostart_race_threads),
        ("autostart_race_processes", autostart_race_processes),
        (
            "autostart_never_and_failed_start",
            autostart_never_and_failed_start,
        ),
        ("bridge_process_end_to_end", bridge_process_end_to_end),
        (
            "bridge_process_refuses_an_unsafe_endpoint",
            bridge_refuses_unsafe,
        ),
        ("ssh_end_to_end", ssh_end_to_end),
        ("ssh_shutdown_handle", ssh_shutdown_handle),
    ];

    pub(super) fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args == ["daemon", "--detach"] {
            fake_daemon();
        }
        match std::env::var(ROLE).as_deref() {
            Ok("bridge") => {
                let e = Endpoint {
                    path: std::env::var_os(ENDPOINT).expect("endpoint").into(),
                };
                let code = run_bridge(&e);
                std::process::exit(if code == ExitCode::SUCCESS { 0 } else { 1 });
            }
            Ok("starter") => starter(),
            _ => {}
        }
        let filters: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        let listing = args.iter().any(|a| a == "--list");
        let mut failed = Vec::new();
        let mut ran = 0;
        for (name, f) in TESTS {
            if !filters.is_empty() && !filters.iter().any(|x| name.contains(x.as_str())) {
                continue;
            }
            if listing {
                println!("{name}: test");
                continue;
            }
            ran += 1;
            let (tx, rx) = std::sync::mpsc::channel();
            let f = *f;
            std::thread::spawn(move || {
                let r = std::panic::catch_unwind(f);
                let _ = tx.send(r.is_ok());
            });
            match rx.recv_timeout(Duration::from_secs(90)) {
                Ok(true) => println!("test {name} ... ok"),
                Ok(false) => {
                    println!("test {name} ... FAILED");
                    failed.push(*name);
                }
                Err(_) => {
                    println!("test {name} ... FAILED (timed out)");
                    println!(
                        "\ntest result: FAILED. {} passed; 1 failed",
                        ran - 1 - failed.len()
                    );
                    std::process::exit(101);
                }
            }
        }
        if listing {
            return;
        }
        if failed.is_empty() {
            println!("\ntest result: ok. {ran} passed; 0 failed");
        } else {
            println!(
                "\ntest result: FAILED. {} passed; {} failed: {failed:?}",
                ran - failed.len(),
                failed.len()
            );
            std::process::exit(101);
        }
    }

    // Fixture ---------------------------------------------------------------

    struct Fixture {
        root: PathBuf,
        endpoint: Endpoint,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let root = Path::new("/tmp").join(format!(
                "se-{}-{}-{tag}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(root.join("rt"))
                .unwrap();
            let endpoint = Endpoint {
                path: root
                    .join("rt")
                    .join(crabitty_brand::DIR_NAME)
                    .join("sessiond.sock"),
            };
            Self { root, endpoint }
        }

        fn path(&self, p: &str) -> PathBuf {
            self.root.join(p)
        }

        fn env(&self) -> Vec<(&'static str, OsString)> {
            vec![
                (ENDPOINT, self.endpoint.path.clone().into_os_string()),
                (LOG, self.path("spawns.log").into_os_string()),
                (STOP, self.path("stop").into_os_string()),
            ]
        }

        /// An executable shell script (paths are ours: no quoting needed
        /// beyond single quotes).
        fn script(&self, name: &str, body: &str) -> PathBuf {
            let p = self.path(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
            p
        }

        fn exports(&self) -> String {
            self.env()
                .iter()
                .map(|(k, v)| format!("export {k}='{}'\n", v.to_string_lossy()))
                .collect()
        }

        /// The stand-in session executable: checks its words, then execs
        /// this test binary as the fake daemon.
        fn session_binary(&self) -> PathBuf {
            let exe = std::env::current_exe().unwrap();
            self.script(
                "session.sh",
                &format!(
                    "[ \"$#\" -eq 2 ] && [ \"$1\" = daemon ] && [ \"$2\" = --detach ] || exit 64\n{}exec '{}' daemon --detach\n",
                    self.exports(),
                    exe.display()
                ),
            )
        }

        fn spawn_log(&self) -> Vec<String> {
            std::fs::read_to_string(self.path("spawns.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::write(self.path("stop"), b"");
            std::thread::sleep(Duration::from_millis(150));
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn expect_line(r: &mut dyn Read) -> String {
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        while r.read(&mut b).expect("read a line") == 1 {
            if b[0] == b'\n' {
                return String::from_utf8(line).unwrap();
            }
            line.push(b[0]);
        }
        panic!("end of stream after {:?}", String::from_utf8_lossy(&line));
    }

    // The fake daemon -------------------------------------------------------

    /// `<exe> daemon --detach`: `setsid` first (the real daemon's first
    /// act), records its facts, binds, echoes every connection after a
    /// first line describing its start (`PRE <addr>` after a valid bridge
    /// preamble, `BADPRE` for a broken one, `RAW` otherwise).
    fn fake_daemon() -> ! {
        let detached = crabitty_session_transport::detach();
        let path = PathBuf::from(std::env::var_os(ENDPOINT).expect("endpoint"));
        let log = PathBuf::from(std::env::var_os(LOG).expect("log"));
        let stop = PathBuf::from(std::env::var_os(STOP).expect("stop"));
        let pid = std::process::id();
        let sid = rustix::process::getsid(None).map(|p| p.as_raw_nonzero().get());
        let ppid = rustix::process::getppid().map(|p| p.as_raw_nonzero().get());
        let cwd = std::env::current_dir().unwrap_or_default();
        let listener = Listener::bind(&Endpoint { path });
        let outcome = match &listener {
            Ok(_) => "bound".to_owned(),
            Err(e) => format!("refused {e}"),
        };
        let line = format!(
            "pid={pid} sid={} ppid={} cwd={} setsid={} {outcome}\n",
            sid.map_or(-1, i64::from),
            ppid.map_or(-1, i64::from),
            cwd.display(),
            detached.is_ok()
        );
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        f.write_all(line.as_bytes()).unwrap();
        drop(f);
        let Ok(mut listener) = listener else {
            std::process::exit(3);
        };
        let started = Instant::now();
        std::thread::spawn(move || {
            while !stop.exists() && started.elapsed() < Duration::from_secs(120) {
                std::thread::sleep(Duration::from_millis(25));
            }
            std::process::exit(0);
        });
        loop {
            let Ok(mut t) = listener.accept() else {
                std::process::exit(0);
            };
            std::thread::spawn(move || {
                let mut first = [0u8; 8];
                if t.read_exact(&mut first).is_err() {
                    return;
                }
                if preamble::is_preamble_magic(&first) {
                    let mut p = [0u8; preamble::PREAMBLE_LEN];
                    p[..8].copy_from_slice(&first);
                    if t.read_exact(&mut p[8..]).is_err() {
                        return;
                    }
                    match preamble::parse(&p) {
                        Some(pre) => {
                            let _ = t.write_all(format!("PRE {}\n", pre.addr).as_bytes());
                        }
                        None => {
                            let _ = t.write_all(b"BADPRE\n");
                            return;
                        }
                    }
                } else {
                    let _ = t.write_all(b"RAW\n");
                    let _ = t.write_all(&first);
                }
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = t.read(&mut buf) {
                    if t.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    }

    /// `TE_ROLE=starter`: one starter process; prints the daemon's pid.
    fn starter() -> ! {
        let e = Endpoint {
            path: std::env::var_os(ENDPOINT).expect("endpoint").into(),
        };
        let bin = PathBuf::from(std::env::var_os(SCRIPT).expect("script"));
        match connect_local(
            &e,
            Autostart::Spawn {
                session_binary: bin,
            },
        ) {
            Ok(t) => println!("STARTER ok {}", t.peer().pid.unwrap_or(0)),
            Err(err) => println!("STARTER err {err}"),
        }
        std::process::exit(0);
    }

    /// The single spawn line, checked: `setsid` worked (the daemon leads
    /// its own session), it is a direct child of the starter (`fork` was
    /// never used: the spawned process is the daemon), its directory is
    /// `/`.
    fn check_single_spawn(f: &Fixture, daemon_pid: u32, parent: u32) {
        let log = f.spawn_log();
        assert_eq!(log.len(), 1, "exactly one daemon was started: {log:?}");
        let l = &log[0];
        assert!(l.ends_with(" bound"), "{l}");
        assert!(l.contains(&format!("pid={daemon_pid} ")), "{l}");
        assert!(l.contains(&format!("sid={daemon_pid} ")), "setsid: {l}");
        assert!(l.contains("setsid=true"), "{l}");
        assert!(
            l.contains(&format!("ppid={parent} ")),
            "spawned directly: {l}"
        );
        assert!(l.contains(" cwd=/ "), "{l}");
    }

    // Tests -----------------------------------------------------------------

    fn autostart_race_threads() {
        let f = Fixture::new("race");
        let bin = f.session_binary();
        let barrier = Arc::new(Barrier::new(2));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let (b, e, bin) = (Arc::clone(&barrier), f.endpoint.clone(), bin.clone());
                std::thread::spawn(move || {
                    b.wait();
                    connect_local(
                        &e,
                        Autostart::Spawn {
                            session_binary: bin,
                        },
                    )
                })
            })
            .collect();
        let mut conns: Vec<Box<dyn Transport>> = threads
            .into_iter()
            .map(|t| t.join().unwrap().expect("both starters connect"))
            .collect();
        let pid = conns[0].peer().pid.expect("daemon pid");
        assert_eq!(conns[1].peer().pid, Some(pid), "one daemon serves both");
        assert_eq!(conns[0].peer().kind, PeerKind::Local);
        check_single_spawn(&f, pid, std::process::id());
        // The connections work.
        for c in &mut conns {
            c.write_all(b"hello world\n").unwrap();
            assert_eq!(expect_line(c.as_mut()), "RAW");
            assert_eq!(expect_line(c.as_mut()), "hello world");
        }
        // Later connects find it running and start nothing.
        drop(
            connect_local(
                &f.endpoint,
                Autostart::Spawn {
                    session_binary: bin,
                },
            )
            .unwrap(),
        );
        assert_eq!(f.spawn_log().len(), 1);
    }

    fn autostart_race_processes() {
        let f = Fixture::new("prace");
        let bin = f.session_binary();
        let mut children: Vec<_> = (0..2)
            .map(|_| {
                Command::new(std::env::current_exe().unwrap())
                    .env(ROLE, "starter")
                    .env(ENDPOINT, &f.endpoint.path)
                    .env(SCRIPT, &bin)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let lines: Vec<String> = children
            .iter_mut()
            .map(|c| {
                let mut s = String::new();
                c.stdout.take().unwrap().read_to_string(&mut s).unwrap();
                let _ = c.wait();
                s.lines()
                    .find(|l| l.starts_with("STARTER"))
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        assert!(
            lines.iter().all(|l| l.starts_with("STARTER ok ")),
            "{lines:?}"
        );
        assert_eq!(lines[0], lines[1], "one daemon serves both: {lines:?}");
        let log = f.spawn_log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].ends_with(" bound") && log[0].contains("setsid=true"),
            "{log:?}"
        );
        let pid: u32 = lines[0].rsplit(' ').next().unwrap().parse().unwrap();
        assert!(log[0].contains(&format!("sid={pid} ")), "{log:?}");
    }

    fn autostart_never_and_failed_start() {
        let f = Fixture::new("never");
        assert!(matches!(
            connect_local(&f.endpoint, Autostart::Never),
            Err(TransportError::NotRunning)
        ));
        assert!(f.spawn_log().is_empty());
        // A daemon that exits at once: an error well before the 2 s wait.
        let bin = f.script("exits.sh", "exit 3\n");
        let t = Instant::now();
        let r = connect_local(
            &f.endpoint,
            Autostart::Spawn {
                session_binary: bin,
            },
        );
        assert!(matches!(r, Err(TransportError::Io(_))), "{:?}", r.err());
        assert!(
            t.elapsed() < Duration::from_millis(1900),
            "{:?}",
            t.elapsed()
        );
        // A relative session executable is refused before anything runs.
        assert!(matches!(
            connect_local(
                &f.endpoint,
                Autostart::Spawn {
                    session_binary: "session.sh".into()
                }
            ),
            Err(TransportError::Io(_))
        ));
        // A daemon that never binds: NotRunning after the wait.
        let bin = f.script("sleeps.sh", "exec sleep 5\n");
        let t = Instant::now();
        let r = connect_local(
            &f.endpoint,
            Autostart::Spawn {
                session_binary: bin,
            },
        );
        assert!(
            matches!(r, Err(TransportError::NotRunning)),
            "{:?}",
            r.err()
        );
        assert!(t.elapsed() >= Duration::from_secs(2), "{:?}", t.elapsed());
    }

    /// The bridge as the session executable's `stdio` runs it: autostarts
    /// the daemon (itself as `daemon --detach`), sends the preamble with
    /// the `SSH_CONNECTION` address, splices both ways, and exits 0 when
    /// its standard input closes.
    fn bridge_process_end_to_end() {
        let f = Fixture::new("bridge");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .envs(f.env())
            .env(ROLE, "bridge")
            .env("SSH_CONNECTION", "203.0.113.5 40000 192.0.2.1 22")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line, "PRE 203.0.113.5\n");
        let payload: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
        let p = payload.clone();
        let w = std::thread::spawn(move || {
            stdin.write_all(&p).unwrap();
            stdin
        });
        let mut back = vec![0u8; payload.len()];
        stdout.read_exact(&mut back).unwrap();
        assert!(back == payload, "spliced unchanged");
        drop(w.join().unwrap()); // standard input closes
        let t = Instant::now();
        let st = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "the bridge exits");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(st.success(), "{st}");
        let mut rest = Vec::new();
        stdout.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty(), "nothing else on standard output");
        let log = f.spawn_log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].contains("setsid=true") && log[0].ends_with(" bound"),
            "{log:?}"
        );
    }

    fn bridge_refuses_unsafe() {
        let f = Fixture::new("bunsafe");
        std::fs::set_permissions(f.path("rt"), std::fs::Permissions::from_mode(0o777)).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .envs(f.env())
            .env(ROLE, "bridge")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        std::fs::set_permissions(f.path("rt"), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("unsafe path"), "{err}");
        assert!(f.spawn_log().is_empty());
    }

    // SSH -------------------------------------------------------------------

    struct Sshd {
        child: std::process::Child,
    }

    impl Sshd {
        fn start(dir: &Path, port: u16) -> Result<Self, String> {
            let sshd = Path::new("/usr/bin/sshd");
            if !sshd.is_file() {
                return Err("/usr/bin/sshd is not installed".into());
            }
            let cfg = dir.join("sshd_config");
            std::fs::write(
                &cfg,
                format!(
                    "ListenAddress 127.0.0.1:{port}\nHostKey {}\nAuthorizedKeysFile {}\nUsePAM no\nStrictModes no\nPidFile none\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPermitUserRC no\nPermitUserEnvironment no\nLogLevel ERROR\n",
                    dir.join("host").display(),
                    dir.join("authorized_keys").display()
                ),
            )
            .map_err(|e| e.to_string())?;
            let mut last = String::new();
            for _ in 0..5 {
                let child = Command::new(sshd)
                    .arg("-f")
                    .arg(&cfg)
                    .args(["-D", "-e"])
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("sshd did not start: {e}"))?;
                let mut s = Self { child };
                let t = Instant::now();
                while t.elapsed() < Duration::from_secs(5) {
                    if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                        return Ok(s);
                    }
                    if let Ok(Some(st)) = s.child.try_wait() {
                        last = format!("sshd exited: {st}");
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                let _ = s.child.kill();
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(last)
        }
    }

    impl Drop for Sshd {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn keygen(dir: &Path, name: &str) -> bool {
        Command::new("/usr/bin/ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", name, "-f"])
            .arg(dir.join(name))
            .env_clear()
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port()
    }

    struct Askpass(PathBuf);

    impl AskpassEnv for Askpass {
        fn env(&self) -> Vec<(OsString, OsString)> {
            vec![("TE_ASKPASS_LOG".into(), self.0.clone().into_os_string())]
        }
    }

    fn target(alias: &str, remote: &Path) -> SshTarget {
        SshTarget {
            alias: alias.into(),
            remote_command: Some(remote.display().to_string()),
            askpass: None,
            tool: PathBuf::from("/nonexistent/askpass"),
            extra: Vec::new(),
            connect_timeout: None,
        }
    }

    /// Reads until the transport fails; the SSH failure it carries.
    fn failure(mut t: Box<dyn Transport>) -> SshFailure {
        let mut buf = [0u8; 1024];
        loop {
            match t.read(&mut buf) {
                Ok(0) => panic!("ssh ended cleanly"),
                Ok(_) => {}
                Err(e) => {
                    return ssh_failure(&e)
                        .cloned()
                        .unwrap_or_else(|| panic!("not an ssh failure: {e}"));
                }
            }
        }
    }

    /// `ssh` (a fake that never reads or writes) is running; the reader
    /// thread owns the transport and is blocked in `read`, a writer is
    /// blocked on the full pipe. The shutdown handle, from a third thread,
    /// ends both promptly, kills `ssh` and reaps it (no zombie); a second
    /// shutdown and one after the transport is gone are harmless.
    fn ssh_shutdown_handle() {
        let f = Fixture::new("sshshut");
        let fake = f.script("fake-ssh.sh", "exec sleep 600\n");
        let opts = SshOptions {
            program: Some(fake),
            config_file: None,
        };
        let t = connect_ssh_with(&target("h", Path::new("/opt/x/app")), &opts).expect("starts");
        let pid = t.peer().pid.expect("ssh pid");
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        assert!(proc_dir.exists());
        let handle = t.shutdown_handle();
        let mut w = t.split_writer().unwrap();
        let mut t = t;
        let reader = std::thread::spawn(move || {
            let mut b = [0u8; 16];
            let r = t.read(&mut b).map_err(|e| e.to_string());
            (r, t)
        });
        let writer = std::thread::spawn(move || {
            let chunk = [0u8; 64 * 1024];
            loop {
                if let Err(e) = w.write_all(&chunk) {
                    return e;
                }
            }
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(!reader.is_finished() && !writer.is_finished());
        let at = Instant::now();
        let h = handle.clone();
        std::thread::spawn(move || h.shutdown()).join().unwrap();
        handle.shutdown();
        let (r, t) = reader.join().unwrap();
        assert_eq!(r, Ok(0), "end of file, not an ssh failure");
        let e = writer.join().unwrap();
        assert!(ssh_failure(&e).is_none(), "{e}");
        assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());
        // Reaped: no process of that pid is our child any more (running
        // or zombie); a reused pid would have another parent.
        if let Ok(stat) = std::fs::read_to_string(proc_dir.join("stat")) {
            let fields: Vec<&str> = stat
                .rsplit_once(')')
                .map(|(_, rest)| rest.split_whitespace().collect())
                .unwrap_or_default();
            assert_ne!(
                fields.get(1).copied(),
                Some(std::process::id().to_string().as_str()),
                "ssh {pid} is still our child: {stat}"
            );
        }
        drop(t);
        handle.shutdown();
    }

    fn ssh_end_to_end() {
        let f = Fixture::new("ssh");
        let dir = f.path("sshd");
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        if !Path::new("/usr/bin/ssh").is_file()
            || !(keygen(&dir, "host") && keygen(&dir, "other_host") && keygen(&dir, "user"))
        {
            println!("SKIPPED (not verified here): ssh or ssh-keygen is not installed");
            return;
        }
        keygen(&dir, "stranger");
        std::fs::copy(dir.join("user.pub"), dir.join("authorized_keys")).unwrap();
        let port = free_port();
        let _sshd = match Sshd::start(&dir, port) {
            Ok(s) => s,
            Err(why) => {
                println!("SKIPPED (not verified here): an unprivileged sshd could not run: {why}");
                return;
            }
        };
        let closed_port = free_port();
        let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned();
        let key_line = |name: &str| {
            let k = std::fs::read_to_string(dir.join(format!("{name}.pub"))).unwrap();
            let w: Vec<&str> = k.split_whitespace().take(2).collect();
            format!("[127.0.0.1]:{port} {} {}\n", w[0], w[1])
        };
        std::fs::write(dir.join("known_hosts"), key_line("host")).unwrap();
        std::fs::write(dir.join("known_hosts_other"), key_line("other_host")).unwrap();
        std::fs::write(dir.join("known_hosts_empty"), "").unwrap();
        let host = |alias: &str, port: u16, key: &str, known: &str| {
            format!(
                "Host {alias}\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  IdentityAgent none\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n  UpdateHostKeys no\n  ConnectTimeout 10\n",
                dir.join(key).display(),
                dir.join(known).display()
            )
        };
        let config = f.path("ssh_config");
        std::fs::write(
            &config,
            [
                host("e2e", port, "user", "known_hosts"),
                host("unknown", port, "user", "known_hosts_empty"),
                host("changed", port, "user", "known_hosts_other"),
                host("stranger", port, "stranger", "known_hosts"),
                host("closed", closed_port, "user", "known_hosts"),
            ]
            .concat(),
        )
        .unwrap();
        let opts = SshOptions {
            program: Some("/usr/bin/ssh".into()),
            config_file: Some(config),
        };
        let exe = std::env::current_exe().unwrap();
        let bridge = f.script(
            "remote-bridge.sh",
            &format!(
                "[ \"$#\" -eq 2 ] && [ \"$1\" = sessiond ] && [ \"$2\" = --stdio ] || {{ echo \"bad remote words: $*\" >&2; exit 64; }}\n{}export {ROLE}=bridge\nexec '{}'\n",
                f.exports(),
                exe.display()
            ),
        );

        // Through ssh, the remote bridge, the autostarted daemon, and back.
        let mut t = connect_ssh_with(&target("e2e", &bridge), &opts).expect("ssh starts");
        assert_eq!(t.peer().kind, PeerKind::Ssh);
        assert!(t.peer().admin && t.peer().pid.is_some());
        t.write_all(b"ping\n").unwrap();
        let first = expect_line(t.as_mut());
        assert_eq!(
            first, "PRE 127.0.0.1",
            "the preamble carried SSH_CONNECTION"
        );
        assert_eq!(expect_line(t.as_mut()), "ping");
        let mut w = t.split_writer().unwrap();
        std::thread::spawn(move || w.write_all(b"from another thread\n").unwrap())
            .join()
            .unwrap();
        assert_eq!(expect_line(t.as_mut()), "from another thread");
        t.shutdown();
        drop(t);
        let log = f.spawn_log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].contains("setsid=true"), "{log:?}");

        // The classifier's rows against a real ssh (BatchMode=yes without
        // askpass).
        assert_eq!(
            failure(connect_ssh_with(&target("unknown", &bridge), &opts).unwrap()),
            SshFailure::HostKeyUnknown
        );
        assert_eq!(
            failure(connect_ssh_with(&target("changed", &bridge), &opts).unwrap()),
            SshFailure::HostKeyChanged
        );
        assert_eq!(
            failure(connect_ssh_with(&target("stranger", &bridge), &opts).unwrap()),
            SshFailure::PermissionDenied
        );
        assert_eq!(
            failure(connect_ssh_with(&target("closed", &bridge), &opts).unwrap()),
            SshFailure::Refused
        );
        assert_eq!(
            failure(
                connect_ssh_with(&target("e2e", Path::new("/nonexistent/app-missing")), &opts)
                    .unwrap()
            ),
            SshFailure::CommandNotFound
        );

        // Askpass: the host-key question reaches the helper named by
        // SSH_ASKPASS (forced), with the per-run variables; declining it
        // fails as an unknown host key (never auto-accepted).
        let asked = f.path("askpass.log");
        let helper = f.script(
            "askpass.sh",
            "printf '%s\\n' \"$1\" >> \"$TE_ASKPASS_LOG\"\nexit 1\n",
        );
        let mut t = target("unknown", &bridge);
        t.askpass = Some(Arc::new(Askpass(asked.clone())));
        t.tool = helper;
        assert_eq!(
            failure(connect_ssh_with(&t, &opts).unwrap()),
            SshFailure::HostKeyUnknown
        );
        let prompts = std::fs::read_to_string(&asked).unwrap_or_default();
        assert!(prompts.contains("authenticity of host"), "{prompts:?}");
        assert!(
            std::fs::read_to_string(dir.join("known_hosts_empty"))
                .unwrap()
                .is_empty(),
            "nothing was accepted"
        );

        // Hostile strings never start ssh.
        let mut t = target("-oProxyCommand=touch /tmp/pwned", &bridge);
        assert!(matches!(
            connect_ssh_with(&t, &opts).map(|_| ()),
            Err(TransportError::BadAlias(_))
        ));
        t.alias = "e2e".into();
        t.remote_command = Some(format!("{};touch /tmp/pwned", bridge.display()));
        assert!(matches!(
            connect_ssh_with(&t, &opts).map(|_| ()),
            Err(TransportError::BadAlias(_))
        ));
    }
}
