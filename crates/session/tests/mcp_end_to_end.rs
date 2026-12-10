//! The MCP server as an MCP host starts it: the real launcher's `mcp`, its
//! standard input and output pipes, against the real daemon in a private
//! root. Standard output carries JSON-RPC lines only, the process opens no
//! listening socket, and it ends with 0 when standard input closes.
//!
//! Linux and macOS: the listening sockets of the process are read from
//! `/proc` on Linux and from `lsof` on macOS. Needs the launcher binary
//! beside the session executable (`cargo build --workspace --bins` builds
//! it); without it the test says `skipping:` and returns.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[macro_use]
mod support;

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

use support::Root;

const META: &str = r#"{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"e2e","version":"1"}}"#;

/// The sockets of `pid` that listen (unix, TCP, both families), as
/// `lsof` lists them: a Unix socket with a name of its own (a connected
/// one is named by its peer, `->0x…`), a TCP socket in state `LISTEN`.
/// UDP is listed as well: an MCP server over standard streams opens none.
#[cfg(target_os = "macos")]
fn listening(pid: u32) -> Vec<String> {
    let lsof = |args: &[&str]| -> String {
        let out = std::process::Command::new("/usr/sbin/lsof")
            .args(["-nP", "-a", "-p", &pid.to_string()])
            .args(args)
            .args(["-F", "n"])
            .output()
            .expect("lsof");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let mut out = Vec::new();
    // `-F n`: one `p` line for the process, then an `f` and an `n` line
    // per descriptor.
    for l in lsof(&["-U"]).lines() {
        if let Some(name) = l.strip_prefix('n')
            && !name.starts_with("->")
            && !name.is_empty()
        {
            out.push(format!("unix {name}"));
        }
    }
    for l in lsof(&["-iTCP", "-sTCP:LISTEN"]).lines() {
        if let Some(name) = l.strip_prefix('n') {
            out.push(format!("tcp {name}"));
        }
    }
    for l in lsof(&["-iUDP"]).lines() {
        if let Some(name) = l.strip_prefix('n') {
            out.push(format!("udp {name}"));
        }
    }
    out
}

/// The socket inodes of `pid` that listen (unix, TCP, both families).
#[cfg(target_os = "linux")]
fn listening(pid: u32) -> Vec<String> {
    let mut inodes = Vec::new();
    for e in std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap() {
        if let Ok(t) = std::fs::read_link(e.unwrap().path()) {
            let t = t.display().to_string();
            if let Some(n) = t.strip_prefix("socket:[").and_then(|r| r.strip_suffix(']')) {
                inodes.push(n.to_owned());
            }
        }
    }
    let mut out = Vec::new();
    let unix = std::fs::read_to_string(format!("/proc/{pid}/net/unix")).unwrap_or_default();
    for l in unix.lines().skip(1) {
        let f: Vec<&str> = l.split_whitespace().collect();
        // Num RefCount Protocol Flags Type St Inode [Path]
        if f.len() >= 7
            && inodes.iter().any(|i| i == f[6])
            && u32::from_str_radix(f[3], 16).is_ok_and(|x| x & 0x0001_0000 != 0)
        {
            out.push(l.to_owned());
        }
    }
    for table in ["tcp", "tcp6"] {
        let t = std::fs::read_to_string(format!("/proc/{pid}/net/{table}")).unwrap_or_default();
        for l in t.lines().skip(1) {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() >= 10 && f[3] == "0A" && inodes.iter().any(|i| i == f[9]) {
                out.push(l.to_owned());
            }
        }
    }
    out
}

#[test]
fn the_launchers_mcp_speaks_json_rpc_only_and_ends_with_its_input() {
    needs_tools!();
    let launcher = support::session_binary()
        .parent()
        .unwrap()
        .join(crabitty_brand::BINARY_NAME);
    if !launcher.is_file() {
        eprintln!("skipping: {} is not built", launcher.display());
        return;
    }
    let mut root = Root::new("");
    root.start_daemon();
    let made = root.ctl(&["new", "-s", "work", "-d"]);
    assert_eq!(made.code, 0, "{made}");

    // A usage error says so on standard error and nothing on output.
    let out = std::process::Command::new(&launcher)
        .env_clear()
        .envs(root.env())
        .args(["mcp", "--rights", "admin"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(out.stdout.is_empty());

    let mut child = std::process::Command::new(&launcher)
        .env_clear()
        .envs(root.env())
        .arg("mcp")
        .current_dir(root.dir.join("home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut r = BufReader::new(stdout);
        loop {
            let mut l = String::new();
            match r.read_line(&mut l) {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    let _ = tx.send(l);
                }
            }
        }
    });
    let mut lines = Vec::new();
    let mut ask = |id: u32, method: &str, params: &str| -> serde_json::Value {
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
        let l = rx.recv_timeout(Duration::from_secs(30)).expect("an answer");
        lines.push(l.clone());
        let v: serde_json::Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["id"], id, "{l}");
        v
    };
    let d = ask(1, "server/discover", &format!(r#"{{"_meta":{META}}}"#));
    assert_eq!(d["result"]["supportedVersions"][0], "2026-07-28");
    let l = ask(2, "tools/list", &format!(r#"{{"_meta":{META}}}"#));
    // `mcp` with no flags reaches this account's own daemon, asks for every
    // right and holds no token: the seven pane tools and the three history
    // tools.
    let names: Vec<&str> = l["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "session_list",
            "pane_capture",
            "pane_read",
            "pane_wait",
            "pane_commands",
            "pane_send",
            "pane_run",
            "history_search",
            "history_show",
            "history_pane"
        ],
        "{l}"
    );
    let s = ask(
        3,
        "tools/call",
        &format!(r#"{{"name":"session_list","arguments":{{}},"_meta":{META}}}"#),
    );
    assert_eq!(s["result"]["isError"], false, "{s}");
    assert_eq!(
        s["result"]["structuredContent"]["sessions"][0]["name"],
        "work"
    );
    let c = ask(
        4,
        "tools/call",
        &format!(r#"{{"name":"pane_capture","arguments":{{"target":"work"}},"_meta":{META}}}"#),
    );
    assert_eq!(c["result"]["isError"], false, "{c}");
    let e = ask(
        5,
        "tools/call",
        &format!(
            r#"{{"name":"pane_send","arguments":{{"target":"work","text":"ls"}},"_meta":{META}}}"#
        ),
    );
    // Typed at once into a session nobody is attached to: no question.
    assert_eq!(e["result"]["isError"], false, "{e}");
    assert_eq!(e["result"]["structuredContent"]["written"], 2, "{e}");
    // The launcher exec'd the session executable: same process.
    let pid = child.id();
    assert_eq!(listening(pid), Vec::<String>::new());
    drop(stdin);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    while let Ok(l) = rx.recv_timeout(Duration::from_millis(200)) {
        lines.push(l);
    }
    for l in &lines {
        let v: serde_json::Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}"));
        assert_eq!(v["jsonrpc"], "2.0");
        assert!(l.ends_with('\n'));
    }
    assert_eq!(lines.len(), 5);
    let mut err = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut err).unwrap();
    assert!(err.contains("standard input ended"), "{err}");
    assert!(err.contains("session_list: ok"), "{err}");
}

/// `mcp -H HOST`: every tool goes over SSH (the tests' stand-in for
/// `ssh` runs the bridge of this root), reads and types, and the access
/// log records the write as one that came over SSH.
#[test]
fn the_launchers_mcp_reaches_a_host_over_ssh() {
    needs_tools!();
    let launcher = support::session_binary()
        .parent()
        .unwrap()
        .join(crabitty_brand::BINARY_NAME);
    if !launcher.is_file() {
        eprintln!("skipping: {} is not built", launcher.display());
        return;
    }
    let mut root = Root::new("");
    root.start_daemon();
    let made = root.ctl(&["new", "-s", "work", "-d"]);
    assert_eq!(made.code, 0, "{made}");
    let mut child = std::process::Command::new(&launcher)
        .env_clear()
        .envs(root.env())
        .args(["mcp", "-H", "testhost"])
        .current_dir(root.dir.join("home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut r = BufReader::new(stdout);
        loop {
            let mut l = String::new();
            match r.read_line(&mut l) {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    let _ = tx.send(l);
                }
            }
        }
    });
    let mut ask = |id: u32, name: &str, args: &str| -> serde_json::Value {
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{name}","arguments":{args},"_meta":{META}}}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
        let l = rx.recv_timeout(Duration::from_secs(30)).expect("an answer");
        let v: serde_json::Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["id"], id, "{l}");
        v
    };
    let c = ask(1, "pane_capture", r#"{"target":"work"}"#);
    assert_eq!(c["result"]["isError"], false, "{c}");
    let e = ask(2, "pane_send", r#"{"target":"work","text":"ls"}"#);
    assert_eq!(e["result"]["isError"], false, "{e}");
    assert_eq!(e["result"]["structuredContent"]["written"], 2, "{e}");
    drop(ask);
    drop(stdin);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let log = std::fs::read_to_string(root.dir.join("ssh.log")).unwrap_or_default();
    assert!(log.contains("-- testhost"), "{log}");
    root.wait_until("the write in the access log", || {
        root.find("access.log").iter().any(|f| {
            std::fs::read_to_string(f).is_ok_and(|s| {
                s.lines().any(|l| {
                    l.contains("\"action\":\"control_send\"") && l.contains("\"transport\":\"ssh\"")
                })
            })
        })
    });
}
