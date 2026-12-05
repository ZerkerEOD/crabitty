//! The shipped launchd agent of the background session service
//! (`packaging/launchd/`, macOS): its file name and label are the ones a
//! start looks for, it runs `daemon --foreground`, it is not started when
//! launchd reads it at login and not restarted when it stops, its process
//! group is left alone when it ends, and the install script points it at
//! its own prefix. On macOS `plutil -lint` (which only reads the file)
//! must accept it. The file is plain data, so every system checks it. The
//! agent `sessiond --at-login` writes has the same keys; on macOS the real
//! command runs against a private home.

use std::path::{Path, PathBuf};

fn agent() -> (PathBuf, String) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/launchd")
        .join(transport_agent_file());
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    (path, text)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn transport_agent_file() -> String {
    crabitty_session_transport::agent_file_name()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn transport_agent_file() -> String {
    format!(
        "{}.{}.plist",
        crabitty_brand::APP_ID,
        crabitty_brand::SESSION_SOCKET_NAME
    )
}

/// The text after `<key>NAME</key>` up to the next `<key>` or the end of
/// the dictionary, without white space.
fn value_of(text: &str, key: &str) -> String {
    let at = text
        .find(&format!("<key>{key}</key>"))
        .unwrap_or_else(|| panic!("no key {key}"));
    let rest = &text[at + key.len() + 11..];
    let end = rest
        .find("<key>")
        .or_else(|| rest.find("</dict>"))
        .unwrap_or(rest.len());
    rest[..end].split_whitespace().collect()
}

#[test]
fn the_shipped_agent_runs_the_service_in_the_foreground_and_is_not_started_at_login() {
    let (path, text) = agent();
    let label = format!(
        "{}.{}",
        crabitty_brand::APP_ID,
        crabitty_brand::SESSION_SOCKET_NAME
    );
    assert_eq!(
        path.file_name().and_then(|f| f.to_str()),
        Some(format!("{label}.plist").as_str())
    );
    assert!(text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
    assert_eq!(
        value_of(&text, "Label"),
        format!("<string>{label}</string>")
    );
    assert_eq!(
        value_of(&text, "ProgramArguments"),
        format!(
            "<array><string>/usr/local/lib/{}/{}</string><string>daemon</string><string>--foreground</string></array>",
            crabitty_brand::DIR_NAME,
            crabitty_brand::SESSION_BINARY_NAME
        )
    );
    assert_eq!(value_of(&text, "RunAtLoad"), "<false/>");
    assert_eq!(value_of(&text, "KeepAlive"), "<false/>");
    // A live upgrade's new daemon and the panes' programs stay when the
    // job's first process ends.
    assert_eq!(value_of(&text, "AbandonProcessGroup"), "<true/>");
    assert_eq!(value_of(&text, "WorkingDirectory"), "<string>/</string>");
    // Nothing that would start it on its own or hold it to a schedule.
    for key in [
        "StartInterval",
        "StartCalendarInterval",
        "WatchPaths",
        "Sockets",
    ] {
        assert!(!text.contains(&format!("<key>{key}</key>")), "{key}");
    }
    // The install script rewrites exactly the folder of the program.
    let script = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/macos/install.sh"),
    )
    .expect("the install script");
    assert!(
        script.contains("s|<string>/usr/local/lib/$dir/|<string>$lib/|"),
        "the install script points the agent at its prefix"
    );
    if cfg!(target_os = "macos") {
        let out = std::process::Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(&path)
            .output()
            .expect("plutil");
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// macOS reads the agent, its comment included, as the values above
/// (`plutil` converts it to JSON on standard output and writes nothing).
#[cfg(target_os = "macos")]
#[test]
fn plutil_reads_the_agent_as_written() {
    let (path, _) = agent();
    let out = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&path)
        .output()
        .expect("plutil");
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{json}");
    eprintln!("as JSON: {json}");
    assert!(json.contains("\"RunAtLoad\":false"), "{json}");
}

/// Every `<key>` of a property list's top dictionary with its value,
/// white space removed, in order (the comment left out).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn pairs(text: &str) -> Vec<(String, String)> {
    let body = match (text.find("<dict>"), text.rfind("</dict>")) {
        (Some(a), Some(b)) => &text[a + "<dict>".len()..b],
        _ => panic!("no dictionary"),
    };
    body.split("<key>")
        .skip(1)
        .map(|part| {
            let (k, v) = part.split_once("</key>").expect("a closed key");
            (k.to_owned(), v.split_whitespace().collect())
        })
        .collect()
}

/// The agent `sessiond --at-login off` writes is the shipped agent with
/// the program put in, and `on` differs only in `RunAtLoad`. Broken, this
/// shows the two drifting apart (an agent at login that is restarted, or
/// whose children die with its first process).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn the_agent_written_for_login_is_the_shipped_agent_with_the_program_put_in() {
    use crabitty_session_transport::at_login::macos::agent_text;
    let (_, shipped) = agent();
    let program = Path::new("/usr/local/lib/x/session");
    let off = agent_text(program, false, false).expect("an agent for a plain path");
    let on = agent_text(program, true, false).expect("an agent for a plain path");
    let shipped = pairs(&shipped);
    let off = pairs(&off);
    assert_eq!(shipped.len(), off.len(), "{shipped:?}\n{off:?}");
    for ((sk, sv), (wk, wv)) in shipped.iter().zip(&off) {
        assert_eq!(sk, wk);
        if sk == "ProgramArguments" {
            assert_eq!(
                wv,
                "<array><string>/usr/local/lib/x/session</string><string>daemon</string><string>--foreground</string></array>"
            );
        } else {
            assert_eq!(sv, wv, "{sk}");
        }
    }
    for ((ok, ov), (fk, fv)) in pairs(&on).iter().zip(&off) {
        assert_eq!(ok, fk);
        if ok == "RunAtLoad" {
            assert_eq!((ov.as_str(), fv.as_str()), ("<true/>", "<false/>"));
        } else {
            assert_eq!(ov, fv, "{ok}");
        }
    }
}

/// The real `sessiond --at-login on|status|off` against a private home on
/// a macOS runner: the agent lands in the private
/// `~/Library/LaunchAgents` with `RunAtLoad` true and the session
/// executable, `plutil` reads it, `launchctl enable` (for the agent's
/// label in the runner's login session) is accepted, the status follows,
/// and `off` keeps the file with `RunAtLoad` false. It runs only where
/// `CI` is set: on a person's Mac `launchctl enable` would clear their own
/// choice for the label. Broken, this shows the agent written elsewhere,
/// without the program, refused by `plutil`, the launchd call refused, or
/// the status not following the file.
#[cfg(target_os = "macos")]
#[test]
fn at_login_writes_the_agent_into_a_private_home_and_launchd_takes_it() {
    use std::process::Command;
    if std::env::var_os("CI").is_none() {
        eprintln!("skipping: runs on CI only (it clears launchd's switch for the agent's label)");
        return;
    }
    let root = std::env::temp_dir().join(format!("at-login-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for sub in ["home", "config", "data", "state", "cache", "run"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    let session = {
        let exe = std::env::current_exe().unwrap();
        exe.parent()
            .and_then(Path::parent)
            .unwrap()
            .join(crabitty_brand::SESSION_BINARY_NAME)
    };
    let debug = format!("{}_SESSIOND_START_DEBUG", crabitty_brand::ENV_PREFIX);
    let run = |word: &str| {
        let out = Command::new(&session)
            .args(["ctl", "sessiond", "--at-login", word])
            .env_clear()
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("PATH", "/usr/bin:/bin")
            .env(&debug, "1")
            .output()
            .expect("the session executable runs");
        let said = (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        );
        eprintln!("{word}: {said:?}");
        said
    };
    let file = root
        .join("home/Library/LaunchAgents")
        .join(crabitty_session_transport::agent_file_name());

    let (code, out, err) = run("on");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("The daemon will start when you log in."),
        "{out}"
    );
    let text = std::fs::read_to_string(&file).expect("the agent is written");
    assert_eq!(value_of(&text, "RunAtLoad"), "<true/>");
    assert_eq!(value_of(&text, "AbandonProcessGroup"), "<true/>");
    assert!(
        text.contains(&format!("<string>{}</string>", session.display())),
        "{text}"
    );
    let lint = Command::new("/usr/bin/plutil")
        .arg("-lint")
        .arg(&file)
        .output()
        .expect("plutil");
    assert!(
        lint.status.success(),
        "{}",
        String::from_utf8_lossy(&lint.stdout)
    );

    let (code, out, err) = run("status");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.starts_with("The daemon starts when you log in.\n"),
        "{out}"
    );

    let (code, out, err) = run("off");
    assert_eq!(code, Some(0), "{out}{err}");
    let text = std::fs::read_to_string(&file).expect("off keeps the agent");
    assert_eq!(value_of(&text, "RunAtLoad"), "<false/>");
    let (_, out, _) = run("status");
    assert!(
        out.starts_with("The daemon does not start when you log in.\n"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
