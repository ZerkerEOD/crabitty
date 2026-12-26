//! `agents runs` and `agents list` through the session executable, in
//! private folders (never the person's configuration, session daemon, agent
//! files or `~/.ssh`): the plugin switched off, no session daemon, a
//! computer that wants a password, usage errors and refusals have their
//! states and exit statuses, nothing starts the session daemon, and every
//! JSON line keeps its schema. On Linux and macOS also the whole way: the
//! agents plugin in a real test daemon, a program named as an agent in a
//! real pane, and the command that finds it.
//!
//! Unix only, as the other end-to-end tests of `ctl` (the fake `ssh` is a
//! shell script).
#![cfg(unix)]

#[macro_use]
mod support;

use std::time::{Duration, Instant};

use support::{Ctl, Root, validate_json};

const SCHEMA: &str = include_str!("../src/ctl/agents-schema.json");

fn json_lines(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| validate_json(SCHEMA, l))
        .collect()
}

/// The answer is this state with nothing after it.
fn only_state(r: &Ctl, code: i32, state: &str) {
    assert_eq!(r.code, code, "{r}");
    let l = json_lines(&r.stdout);
    assert_eq!(l.len(), 2, "{r}");
    assert_eq!(l[0]["type"], "status", "{r}");
    assert_eq!(l[0]["state"], state, "{r}");
    assert!(l[0]["message"].is_string(), "{r}");
    assert_eq!(l[1]["type"], "end", "{r}");
    assert_eq!(l[1]["count"], 0, "{r}");
}

#[test]
fn without_a_daemon_and_switched_off_the_state_says_which() {
    // Broken, the command would start the session daemon, or a plugin that
    // was switched off would look like one that failed.
    needs_tools!();
    let root = Root::new("");
    only_state(&root.ctl(&["agents", "runs", "--json"]), 4, "no-daemon");
    only_state(&root.ctl(&["agents", "list", "--json"]), 4, "no-daemon");
    let r = root.ctl(&["agents", "runs"]);
    assert_eq!((r.code, r.stdout.as_str()), (4, ""), "{r}");
    assert!(r.stderr.contains("session daemon is not running"), "{r}");
    assert!(!root.socket.exists(), "asking never starts the daemon");
    for off in [
        "plugins.disabled = [\"io.zerkersec.agents\"]",
        "plugins.enabled = false",
        "sessiond.plugins = false",
    ] {
        let root = Root::new(off);
        only_state(&root.ctl(&["agents", "runs", "--json"]), 4, "off");
        only_state(&root.ctl(&["agents", "list", "--json"]), 4, "off");
        assert!(!root.socket.exists(), "{off}");
    }
}

#[test]
fn usage_refusals_and_a_computer_that_wants_a_password() {
    // Broken, a script could not tell a typing mistake, a refusal and a
    // computer that cannot be reached apart, or the command would wait for
    // a password that nobody types.
    needs_tools!();
    let root = Root::new("");
    let r = root.ctl(&["agents", "runs", "--limit", "0", "--json"]);
    assert_eq!(r.code, 2, "{r}");
    assert_eq!(json_lines(&r.stdout)[0]["error"]["name"], "usage", "{r}");
    let r = root.ctl(&["agents", "find"]);
    assert_eq!(r.code, 2, "{r}");
    assert!(r.stderr.contains("agents runs ["), "{r}");
    let r = root.ctl(&["agents", "runs", "--of", "dana", "--json"]);
    assert_eq!(r.code, 7, "{r}");
    assert_eq!(json_lines(&r.stdout)[0]["error"]["name"], "refused", "{r}");
    for help in [&["agents"][..], &["agents", "help"], &["agents", "--help"]] {
        let r = root.ctl(help);
        assert_eq!(r.code, 0, "{r}");
        assert!(r.stdout.contains("--under DIR") && r.stdout.ends_with(".\n"));
    }
    let r = root.ctl(&["features"]);
    for f in ["agents.runs", "agents.list"] {
        assert!(r.stdout.lines().any(|l| l == f), "{r}");
    }
    let started = Instant::now();
    let r = root.ctl(&["agents", "runs", "-H", "needpw", "--json"]);
    assert!(started.elapsed() < Duration::from_secs(20));
    only_state(&r, 6, "not-reachable");
    let log = std::fs::read_to_string(root.dir.join("ssh.log")).unwrap_or_default();
    assert!(log.contains("BatchMode=yes"), "{log}");
    assert!(log.contains("ConnectTimeout=4"), "{log}");
}

/// The whole way, with the real plugin. It needs the plugin's `runs`
/// channel: against a build of the plugin without it this test fails with
/// the daemon's refusal, it does not skip.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod real_plugin {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use crabitty_session_proto::intent::Launch;
    use crabitty_session_proto::msg::ControlMsg;
    use crabitty_sessiond::testing::{
        TestDaemon, TestOptions, attach_params, built_binary, private_root, skip,
    };

    use super::*;

    const ID: &str = "io.zerkersec.agents";
    /// Starting a sandboxed process and a scan on a loaded CI host:
    /// generous, and only ever reached on failure.
    const SLOW: Duration = Duration::from_secs(120);

    /// Lays out the bundled agents plugin as the staging script does.
    fn stage(dir: &Path, exe: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        let manifest =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/agents/plugin.toml");
        let out = dir.join(ID);
        std::fs::create_dir_all(out.join("bin")).unwrap();
        std::fs::copy(manifest, out.join("plugin.toml")).unwrap();
        let entry = out.join("bin/agents");
        std::fs::copy(exe, &entry).unwrap();
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Removes the test's folder when it ends, whatever happened.
    struct Gone(PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The command with an environment of its own, against the test daemon.
    fn ctl(root: &Path, socket: &Path, args: &[&str]) -> Ctl {
        let mut c = Command::new(support::session_binary());
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env(
                format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX),
                socket,
            )
            .current_dir(root.join("w"))
            .stdin(Stdio::null())
            .arg("ctl")
            .args(args);
        for (k, d) in [
            ("HOME", "cli-home"),
            ("XDG_CONFIG_HOME", "cli-config"),
            ("XDG_STATE_HOME", "cli-state"),
            ("XDG_DATA_HOME", "cli-data"),
            ("XDG_CACHE_HOME", "cli-cache"),
            ("XDG_RUNTIME_DIR", "cli-run"),
        ] {
            c.env(k, root.join(d));
        }
        Ctl::from_output(args, c.output().expect("the session executable runs"))
    }

    /// What runs as the agent on macOS: this test program under the
    /// agent's name (see [`agent`]). It ends by itself, also when the pane
    /// did not end it.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "started by another test of this file as the agent in a pane"]
    fn stands_in_for_an_agent() {
        std::thread::sleep(SLOW * 2);
    }

    /// Puts a program with an agent's name that does nothing into `bin` and
    /// returns the command line that runs it.
    ///
    /// Linux: the shell under that name, waiting. macOS may end a copy of
    /// one of the system's own programs at its start, and its `/bin/sh`
    /// hands over to another program: there it is a copy of this test
    /// program, running [`stands_in_for_an_agent`].
    fn agent(bin: &Path) -> String {
        let at = bin.join("claude");
        let quoted = support::quote(at.to_str().unwrap());
        if cfg!(target_os = "macos") {
            std::fs::copy(std::env::current_exe().unwrap(), &at).unwrap();
            format!("{quoted} --ignored --exact real_plugin::stands_in_for_an_agent")
        } else {
            let shell = std::fs::canonicalize("/bin/sh").unwrap();
            std::fs::copy(shell, &at).unwrap();
            format!("{quoted} -c 'while :; do sleep 1; done'")
        }
    }

    #[test]
    fn an_agent_in_a_pane_is_found_by_the_command() {
        // Broken, the command and the plugin would not speak the same
        // channel: the command would report a refusal or no runs while an
        // agent works in a pane, or a run in another folder.
        let (Some(tool), Some(agents)) = (
            built_binary(crabitty_brand::PLUGIN_TOOL_BINARY_NAME),
            built_binary("agents"),
        ) else {
            skip(
                "agents_command",
                "the plugin tool or the agents plugin's executable is not built beside the \
                 tests (`cargo build --workspace --bins`, as `just test` does)",
            );
            return;
        };
        // The real path: `/tmp` is a link on macOS, and the file broker
        // opens no folder through a link.
        let root = private_root().unwrap().canonicalize().unwrap();
        let _gone = Gone(root.clone());
        let bundled = root.join("bundled");
        stage(&bundled, &agents);
        for d in [
            "home",
            "w/elsewhere",
            "cli-home",
            "cli-config",
            "cli-state",
            "cli-data",
            "cli-cache",
            "cli-run",
        ] {
            use std::os::unix::fs::PermissionsExt as _;
            let d = root.join(d);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let bin = root.join("agent-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let agent = agent(&bin);

        let td = TestDaemon::start_with(TestOptions {
            services: true,
            root: Some(root.clone()),
            plugin_tool: Some(tool),
            plugin_service_home: Some(root.join("home")),
            plugin_bundled: Some(bundled),
            ..TestOptions::default()
        })
        .unwrap();
        let c = td.connect();
        c.send(ControlMsg::NewSession {
            name: Some("work".into()),
            launch: Launch::default(),
            size: None,
            attach: Some(attach_params(80, 24)),
        });
        let ControlMsg::Attached { panes, .. } =
            c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
        else {
            unreachable!()
        };
        let quoted = |p: &Path| support::quote(p.to_str().unwrap());
        c.input(
            panes[0].pane,
            format!("cd {} && {agent}\n", quoted(&root.join("w"))).as_bytes(),
        )
        .unwrap();

        let until = Instant::now() + SLOW;
        let run = loop {
            let r = ctl(
                &root,
                &td.socket,
                &["agents", "runs", "--under", ".", "--json"],
            );
            let l = json_lines(&r.stdout);
            let message = l[0]["message"].as_str().unwrap_or_default().to_owned();
            // Never on macOS, where every account has the system sandbox.
            if cfg!(target_os = "linux")
                && ["namespace", "sandbox", "landlock", "seccomp"]
                    .iter()
                    .any(|w| message.to_ascii_lowercase().contains(w))
            {
                skip(
                    "agents_command",
                    &format!("the service plugin cannot start here: {message}"),
                );
                return;
            }
            // A new daemon publishes its plugins, and the plugin starts, a
            // moment after the first question. Any other refusal (a plugin
            // without this channel, say) fails at once.
            if ["no such plugin", "in time"]
                .iter()
                .any(|w| message.contains(w))
                && Instant::now() < until
            {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            assert_eq!(l[0]["state"], "on", "the plugin was not reached: {r}");
            if let Some(run) = l.iter().find(|v| v["type"] == "run") {
                assert_eq!(r.code, 0, "{r}");
                break run.clone();
            }
            assert_eq!(r.code, 1, "{r}");
            assert!(Instant::now() < until, "the agent was never found: {r}");
            std::thread::sleep(Duration::from_millis(500));
        };
        assert_eq!(run["agent"], "claude", "{run}");
        assert_eq!(run["state"], "working", "{run}");
        assert_eq!(run["ended_ms"], serde_json::Value::Null, "{run}");
        let w = std::fs::canonicalize(root.join("w")).unwrap();
        assert_eq!(run["cwd"], w.to_str().unwrap(), "{run}");

        let r = ctl(
            &root,
            &td.socket,
            &["agents", "runs", "--under", "elsewhere", "--json"],
        );
        assert_eq!(r.code, 1, "another folder has none: {r}");
        let r = ctl(&root, &td.socket, &["agents", "list", "--json"]);
        assert_eq!(r.code, 0, "{r}");
        assert!(
            json_lines(&r.stdout)
                .iter()
                .any(|v| v["name"] == "claude" && v["start"][0] == "claude"),
            "{r}"
        );
        // For people: a table that names the folder.
        let r = ctl(&root, &td.socket, &["agents", "runs"]);
        assert_eq!(r.code, 0, "{r}");
        assert!(r.stdout.starts_with("AGENT"), "{r}");
        assert!(r.stdout.contains("working"), "{r}");
    }
}
