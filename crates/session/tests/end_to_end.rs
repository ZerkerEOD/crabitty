//! End to end against the real daemon (I2c): the session executable runs
//! as the daemon (`daemon --foreground`) in a private root, as the
//! in-terminal client on private pseudoterminals whose other end is an
//! outer vt-core engine, and as the control commands. Exit statuses are
//! spec 8.4's; after every client run the outer terminal is checked to be
//! restored (modes and `stty -a`).
//!
//! The SSH runs use a fake `ssh` on the private `PATH` that checks spec
//! 7.2's arguments and runs the stdio bridge locally (`support.rs`).
//!
//! Unix only: the roots are Unix environments (XDG directories, a socket
//! path, `/bin/sh`, a cleared environment without Windows' system
//! variables) and the client runs on pseudoterminals; on Windows the
//! in-terminal client refuses to start and the daemon is a checklist-verified
//! preview (remote-sessions spec 20).
#![cfg(unix)]

#[macro_use]
mod support;

use std::time::Duration;

use support::Root;

/// Exit statuses (spec 8.4).
const OK: i32 = 0;
const FAILURE: i32 = 1;
const USAGE: i32 = 2;
const NO_SESSION: i32 = 3;
const NOT_RUNNING: i32 = 4;
const TRANSPORT: i32 = 6;

/// The pane area of a screen: every row but the status line (the last).
fn pane_rows(screen: &[String]) -> Vec<String> {
    screen[..screen.len() - 1].to_vec()
}

#[test]
fn local_client_new_split_detach_reattach_share_and_kill() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();

    // `new -s work` from a plain shell.
    let a = root.client(&["new", "-s", "work"], 80, 24);
    a.attached("work");
    a.shows("$");
    a.type_line("echo out-$((6*7))");
    a.shows("out-42");

    // Split right: two panes, a border between them.
    a.prefix('%');
    root.wait_until("two panes", || {
        root.session("work").is_some_and(|s| s["panes"] == 2)
    });
    a.shows("│");
    a.type_line("echo right-$((2*3))");
    a.shows("right-6");
    std::thread::sleep(Duration::from_millis(300));
    let before = pane_rows(&a.screen());

    // Detach with the prefix key.
    a.prefix('d');
    assert_eq!(a.restored(), OK, "detach exits 0");
    let ls = root.ctl(&["ls"]);
    assert_eq!(ls.code, OK, "{ls}");
    assert!(ls.stdout.contains("work"), "{ls}");
    let s = root.session("work").expect("work listed");
    assert_eq!(s["clients"], 0, "{s}");
    assert_eq!(s["tabs"], 1, "{s}");
    assert_eq!(
        (s["cols"].clone(), s["rows"].clone()),
        (80.into(), 23.into())
    );

    // Reattach at the same size: the same screen.
    let b = root.client(&["attach", "-t", "work"], 80, 24);
    b.attached("work");
    b.shows("right-6");
    root.wait_until("the same screen after reattach", || {
        pane_rows(&b.screen()) == before
    });

    // A second client, smaller: `smallest` shrinks the session to it and
    // the first client letterboxes.
    let c = root.client(&["attach", "-t", "work"], 60, 16);
    c.attached("work");
    root.wait_until("the session at the smaller client's area", || {
        root.session("work")
            .is_some_and(|s| s["cols"] == 60 && s["rows"] == 15 && s["clients"] == 2)
    });
    b.wait("letterbox fill right of and below the session", |t| {
        let r = support::rows(t);
        r[0].chars().skip(60).any(|ch| ch == '·') && r[20].contains('·')
    });

    // The smaller client detaches: the session grows back.
    c.prefix('d');
    assert_eq!(c.restored(), OK);
    root.wait_until("the session back at 80x23", || {
        root.session("work")
            .is_some_and(|s| s["cols"] == 80 && s["rows"] == 23 && s["clients"] == 1)
    });

    // `kill` ends the session under the attached client.
    let k = root.ctl(&["kill", "-t", "work", "-y"]);
    assert_eq!(k.code, OK, "{k}");
    // Killed panes report no exit before the session's `Bye`: the client
    // has no last exit code and exits 0 (spec 8.4).
    assert_eq!(b.restored(), OK);
    assert!(root.sessions(&["--all"]).is_empty());
}

#[test]
fn client_over_the_stdio_bridge_through_a_fake_ssh() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();

    let a = root.client(&["new", "-s", "far", "-H", "testhost"], 80, 24);
    a.attached("far");
    a.shows("$");
    a.type_line("echo far-$((5*5))");
    a.shows("far-25");
    let log = std::fs::read_to_string(root.dir.join("ssh.log")).unwrap_or_default();
    for want in [
        "-T",
        "-a",
        "-x",
        "ClearAllForwardings=yes",
        "RemoteCommand=none",
        "PermitLocalCommand=no",
        "-- testhost",
    ] {
        assert!(log.contains(want), "ssh lacks {want}: {log}");
    }
    std::thread::sleep(Duration::from_millis(300));
    let before = pane_rows(&a.screen());

    // `ls -H` through the bridge sees the attached client.
    let s: Vec<_> = {
        let out = root.ctl(&["ls", "-H", "testhost", "--json"]);
        assert_eq!(out.code, OK, "{out}");
        support::validate_ls_json(&out.stdout)["sessions"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    assert!(
        s.iter().any(|x| x["name"] == "far" && x["clients"] == 1),
        "{s:?}"
    );

    // `detach -s` from a control command ends the remote client with 0.
    let d = root.ctl(&["detach", "-s", "far"]);
    assert_eq!(d.code, OK, "{d}");
    assert_eq!(a.restored(), OK, "a detached client exits 0");

    // Reattach over SSH: the same screen.
    let b = root.client(&["attach", "-t", "far", "-H", "testhost"], 80, 24);
    b.attached("far");
    root.wait_until("the same screen after reattach", || {
        pane_rows(&b.screen()) == before
    });
    let k = root.ctl(&["kill", "-t", "far", "-y", "-H", "testhost"]);
    assert_eq!(k.code, OK, "{k}");
    assert_eq!(b.restored(), OK);

    // A host that refuses: transport failure.
    let a = root.client(&["attach", "-H", "down"], 80, 24);
    assert_eq!(a.restored(), TRANSPORT);
}

#[test]
fn control_commands_against_the_daemon() {
    let mut root = Root::new("");
    // No daemon: `ls` and `sessiond --status` never start one.
    let ls = root.ctl(&["ls", "--json"]);
    assert_eq!(ls.code, NOT_RUNNING, "{ls}");
    assert!(ls.stdout.is_empty(), "{ls}");
    let st = root.ctl(&["sessiond", "--status"]);
    assert_eq!(st.code, NOT_RUNNING, "{st}");
    assert!(st.stdout.contains("not running"), "{st}");
    assert_eq!(root.ctl(&["kill", "-t", "x", "-y"]).code, NOT_RUNNING);
    assert_eq!(root.ctl(&["ls", "--bogus"]).code, USAGE);

    root.start_daemon();
    let st = root.ctl(&["sessiond", "--status"]);
    assert_eq!(st.code, OK, "{st}");
    assert!(st.stdout.contains("running at"), "{st}");
    assert!(root.sessions(&[]).is_empty());

    // `events tail` receives an event raised meanwhile.
    let tail = root.tail(&["--json"]);
    std::thread::sleep(Duration::from_millis(500));
    let n = root.ctl(&["new", "-d", "-s", "alpha"]);
    assert_eq!(n.code, OK, "{n}");
    let line = tail.expect("session.created of alpha", |l| {
        l.contains("session.created") && l.contains("alpha")
    });
    serde_json::from_str::<serde_json::Value>(&line).expect("an event is JSON");
    let dup = root.ctl(&["new", "-d", "-s", "alpha"]);
    assert_eq!(dup.code, FAILURE, "{dup}");

    // `ls --json` against its schema.
    let s = root.session("alpha").expect("alpha");
    assert_eq!(s["policy"], "smallest", "{s}");
    assert_eq!(s["dormant"], false, "{s}");
    assert_eq!(s["panes"], 1, "{s}");

    // rename
    let r = root.ctl(&["rename", "-t", "alpha", "beta"]);
    assert_eq!(r.code, OK, "{r}");
    assert!(root.session("alpha").is_none());
    assert!(root.session("beta").is_some());
    assert_eq!(root.ctl(&["rename", "-t", "nosuch", "x"]).code, NO_SESSION);
    // Prefix targets (spec 8.2).
    assert_eq!(root.ctl(&["rename", "-t", "be", "beta2"]).code, OK);

    // resize-policy
    let p = root.ctl(&["resize-policy", "-t", "beta2", "fixed:100x30"]);
    assert_eq!(p.code, OK, "{p}");
    root.wait_until("the fixed size", || {
        root.session("beta2")
            .is_some_and(|s| s["policy"] == "fixed:100x30" && s["cols"] == 100 && s["rows"] == 30)
    });

    // detach (no client attached: still done)
    assert_eq!(root.ctl(&["detach", "-s", "beta2"]).code, OK);
    assert_eq!(root.ctl(&["detach", "-s", "nosuch"]).code, NO_SESSION);
    assert_eq!(root.ctl(&["detach"]).code, USAGE, "outside a session pane");

    // notify test through the `test` channel.
    let t = root.ctl(&["notify", "test", "t"]);
    assert_eq!(t.code, OK, "{t}");
    root.wait_until("the test channel's line", || {
        root.find("t.jsonl")
            .iter()
            .any(|f| std::fs::read_to_string(f).is_ok_and(|s| s.contains("Test notification")))
    });
    let bad = root.ctl(&["notify", "test", "nosuch"]);
    assert_eq!(bad.code, FAILURE, "{bad}");

    // verify-log
    let v = root.ctl(&["sessiond", "--verify-log"]);
    assert_eq!(v.code, OK, "{v}");
    assert!(v.stdout.starts_with("ok:"), "{v}");

    // kill: refused without a terminal unless -y; unknown target.
    let k = root.ctl(&["kill", "-t", "beta2"]);
    assert_eq!(k.code, FAILURE, "{k}");
    assert!(root.session("beta2").is_some());
    assert_eq!(root.ctl(&["kill", "-t", "nosuch", "-y"]).code, NO_SESSION);
    assert_eq!(root.ctl(&["kill", "-t", "beta2", "-y"]).code, OK);
    assert!(root.session("beta2").is_none());

    // A transport failure over SSH keeps its own status.
    let down = root.ctl(&["ls", "-H", "down"]);
    assert_eq!(down.code, TRANSPORT, "{down}");
    assert!(down.stderr.contains("refused"), "{down}");

    // kill-server ends the daemon; the tail sees the end and exits 0.
    let ks = root.ctl(&["kill-server", "-y"]);
    assert_eq!(ks.code, OK, "{ks}");
    assert_eq!(tail.wait(), OK);
    root.wait_until("the daemon gone", || root.ctl(&["ls"]).code == NOT_RUNNING);
}

#[cfg(unix)]
#[test]
fn resurrect_after_a_daemon_restart() {
    let mut root = Root::new("");
    root.start_daemon();
    assert_eq!(root.ctl(&["new", "-d", "-s", "keep"]).code, OK);
    assert_eq!(root.ctl(&["new", "-d", "-s", "live"]).code, OK);
    // Let the layout writer save it.
    std::thread::sleep(Duration::from_millis(500));
    root.term_daemon();
    let ls = root.ctl(&["ls"]);
    assert_eq!(ls.code, NOT_RUNNING, "{ls}");

    // `resurrect` starts the daemon on demand and revives the session.
    let r = root.ctl(&["resurrect", "-t", "keep"]);
    assert_eq!(r.code, OK, "{r}\n{}", root.daemon_log());
    let s = root.session("keep").expect("keep listed");
    assert_eq!(s["dormant"], false, "{s}");
    let other = root.session("live").expect("live stays dormant");
    assert_eq!(other["dormant"], true, "{other}");
    // Running, not dormant; no such dormant session.
    assert_eq!(root.ctl(&["resurrect", "-t", "keep"]).code, FAILURE);
    assert_eq!(root.ctl(&["resurrect", "-t", "nosuch"]).code, NO_SESSION);
    assert_eq!(root.ctl(&["kill-server", "-y"]).code, OK);
    root.wait_until("the daemon gone", || root.ctl(&["ls"]).code == NOT_RUNNING);
}

// ------------------------------------------------------------ private sshd

/// A tool's absolute path, if present.
fn tool(name: &str) -> Option<std::path::PathBuf> {
    ["/usr/bin", "/usr/sbin", "/bin", "/sbin"]
        .iter()
        .map(|d| std::path::Path::new(d).join(name))
        .find(|p| p.is_file())
}

/// A private `sshd` (throwaway keys, its own configuration, 127.0.0.1,
/// this user) runs only inside a CI container, or with `<P>_TEST_SSHD=1`:
/// the real `ssh` client also looks at the account's home (from the
/// password database, not `HOME`), which must never be the owner's.
fn sshd_allowed() -> bool {
    let opted =
        std::env::var(format!("{}_TEST_SSHD", crabitty_brand::ENV_PREFIX)).is_ok_and(|v| v == "1");
    opted
        || std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
}

struct Sshd(std::process::Child);

impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
#[test]
fn client_over_a_private_sshd() {
    use std::process::{Command, Stdio};
    needs_tools!();
    let (Some(sshd), Some(ssh), Some(keygen)) = (tool("sshd"), tool("ssh"), tool("ssh-keygen"))
    else {
        eprintln!("skipped: no sshd, ssh or ssh-keygen");
        return;
    };
    if !sshd_allowed() {
        eprintln!("skipped: a private sshd runs only in a CI container (or with <P>_TEST_SSHD=1)");
        return;
    }
    let mut root = Root::new("");
    let d = root.dir.join("sshd");
    std::fs::create_dir(&d).expect("sshd dir");
    for k in ["hostkey", "userkey"] {
        let ok = Command::new(&keygen)
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(d.join(k))
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ssh-keygen {k}");
    }
    std::fs::copy(d.join("userkey.pub"), d.join("authorized_keys")).expect("keys");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("a free port")
        .port();
    let user = Command::new("id")
        .arg("-un")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .expect("id -un");
    let p = |n: &str| d.join(n).display().to_string();
    std::fs::write(
        d.join("sshd_config"),
        format!(
            "ListenAddress 127.0.0.1\nPort {port}\nHostKey {}\nPidFile {}\n\
             AuthorizedKeysFile {}\nUsePAM no\nStrictModes no\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nPubkeyAuthentication yes\n\
             PermitUserEnvironment no\nAllowTcpForwarding no\nX11Forwarding no\n",
            p("hostkey"),
            p("sshd.pid"),
            p("authorized_keys"),
        ),
    )
    .expect("sshd_config");
    let hostkey = std::fs::read_to_string(d.join("hostkey.pub")).expect("host key");
    let hostkey: Vec<&str> = hostkey.split_whitespace().take(2).collect();
    std::fs::write(
        d.join("known_hosts"),
        format!("[127.0.0.1]:{port} {}\n", hostkey.join(" ")),
    )
    .expect("known_hosts");
    std::fs::write(
        d.join("ssh_config"),
        format!(
            "Host sshtest\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n\
             \x20 IdentityFile {}\n  IdentitiesOnly yes\n  IdentityAgent none\n\
             \x20 UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n\
             \x20 StrictHostKeyChecking yes\n",
            p("userkey"),
            p("known_hosts"),
        ),
    )
    .expect("ssh_config");
    // `ssh` on the private PATH: the real one with the private
    // configuration (never ~/.ssh/config).
    let ssh_wrapper = root.dir.join("bin").join("ssh");
    root.script(
        &ssh_wrapper,
        &format!(
            "#!/bin/sh\nexec {} -F {} \"$@\"\n",
            support::quote(&ssh.display().to_string()),
            support::quote(&p("ssh_config"))
        ),
    );
    // The remote launcher (`<binary> sessiond --stdio` runs the bridge),
    // in the root's environment: sshd gives the account's own.
    let rbin = root.dir.join("rbin");
    std::fs::create_dir(&rbin).expect("rbin");
    let launcher = rbin.join(crabitty_brand::BINARY_NAME);
    let mut env = String::from("env -i");
    for (k, v) in root.env() {
        env.push(' ');
        env.push_str(&support::quote(&format!("{k}={v}")));
    }
    root.script(
        &launcher,
        &format!(
            "#!/bin/sh\n[ \"$1 $2\" = \"sessiond --stdio\" ] || exit 2\nexec {env} {} stdio\n",
            support::quote(&root.bin.display().to_string())
        ),
    );
    root.append_config(&format!(
        "[session.host.sshtest]\nremote_command = \"{}\"",
        launcher.display()
    ));
    let log = std::fs::File::create(d.join("sshd.log")).expect("sshd log");
    let _sshd = Sshd(
        Command::new(&sshd)
            .args(["-D", "-e", "-f"])
            .arg(d.join("sshd_config"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("start sshd"),
    );
    let reachable = (0..25).any(|_| {
        std::thread::sleep(Duration::from_millis(200));
        Command::new(&ssh_wrapper)
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=2",
                "sshtest",
                "true",
            ])
            .env_clear()
            .envs(root.env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    });
    if !reachable {
        eprintln!(
            "skipped: the private sshd cannot run unprivileged here:\n{}",
            std::fs::read_to_string(d.join("sshd.log")).unwrap_or_default()
        );
        return;
    }
    root.start_daemon();

    let a = root.client(&["new", "-s", "viassh", "-H", "sshtest"], 80, 24);
    a.attached("viassh");
    a.shows("$");
    a.type_line("echo ssh-$((3*4))");
    a.shows("ssh-12");
    let out = root.ctl(&["ls", "-H", "sshtest", "--json"]);
    assert_eq!(out.code, OK, "{out}");
    let v = support::validate_ls_json(&out.stdout);
    assert!(
        v["sessions"]
            .as_array()
            .is_some_and(|s| s.iter().any(|x| x["name"] == "viassh" && x["clients"] == 1)),
        "{v}"
    );
    a.prefix('d');
    assert_eq!(a.restored(), OK);
    let k = root.ctl(&["kill", "-t", "viassh", "-y", "-H", "sshtest"]);
    assert_eq!(k.code, OK, "{k}");
    assert!(root.sessions(&[]).is_empty());
}

/// Idle time in `ls` and `ls --json`, and `kill --idle`: it ends a
/// detached session whose shell waits at its prompt, and leaves one that
/// runs `sleep 300` and one with a client attached.
#[test]
fn ls_shows_idle_time_and_kill_idle_ends_only_idle_detached_sessions() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    assert_eq!(root.ctl(&["new", "-d", "-s", "quiet"]).code, OK);
    let busy = root.ctl(&["new", "-d", "-s", "busy", "--", "sleep", "300"]);
    assert_eq!(busy.code, OK, "{busy}");
    assert_eq!(root.ctl(&["new", "-d", "-s", "seen"]).code, OK);
    let a = root.client(&["attach", "-t", "seen"], 80, 24);
    a.attached("seen");
    a.shows("$");

    // `ls --json` against its schema, with the new fields.
    root.wait_until("quiet waits at its prompt", || {
        root.session("quiet")
            .is_some_and(|s| s["running"] == false && s["last_active_ms"].is_u64())
    });
    let b = root.session("busy").expect("busy");
    assert_eq!(b["running"], true, "{b}");
    // The table: the IDLE column, and the flag of a running program.
    let ls = root.ctl(&["ls"]);
    assert_eq!(ls.code, OK, "{ls}");
    let header = ls.stdout.lines().next().unwrap_or_default();
    assert!(header.contains("ATTACHED  IDLE"), "{ls}");
    let line = |name: &str| {
        ls.stdout
            .lines()
            .find(|l| l.starts_with(name))
            .unwrap_or_default()
            .to_owned()
    };
    assert!(line("busy").ends_with("running"), "{ls}");
    assert!(!line("quiet").contains("running"), "{ls}");

    // Without a terminal and without -y it refuses and ends nothing.
    let r = root.ctl(&["kill", "--idle"]);
    assert_eq!(r.code, FAILURE, "{r}");
    assert!(r.stderr.contains("-y"), "{r}");
    assert!(root.session("quiet").is_some());

    // With -y: only the idle detached session goes.
    let r = root.ctl(&["kill", "--idle", "-y"]);
    assert_eq!(r.code, OK, "{r}");
    assert!(r.stdout.contains("ended quiet"), "{r}");
    assert!(
        !r.stdout.contains("busy") && !r.stdout.contains("seen"),
        "{r}"
    );
    assert!(root.session("quiet").is_none());
    assert!(root.session("busy").is_some());
    assert!(root.session("seen").is_some());
    let r = root.ctl(&["kill", "--idle", "-y"]);
    assert_eq!(r.code, OK, "{r}");
    assert!(r.stdout.contains("nothing was ended"), "{r}");

    a.prefix('d');
    assert_eq!(a.restored(), OK, "detach exits 0");
    assert_eq!(root.ctl(&["kill", "-t", "busy", "-y"]).code, OK);
}
