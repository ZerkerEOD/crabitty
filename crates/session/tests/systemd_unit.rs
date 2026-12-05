//! The shipped systemd user unit (`packaging/systemd/`, remote-sessions
//! spec 4.2): its name, `Type=exec` running `daemon --foreground`,
//! `Restart=no`, no `KillMode=process`, and the live-upgrade setting
//! (`ExitType=cgroup`, systemd 250 or newer) with the variable the daemon
//! checks before an upgrade under systemd
//! (`upgrade::systemd_unit_allows_upgrade`). Where `systemd-analyze` is
//! installed, `systemd-analyze verify` (an offline check that never talks
//! to a running manager) must know every key. It sets no private `/tmp`.
//! The transient unit a starter uses when no unit file is installed runs
//! the daemon the same way, with the same setting and variable.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn unit_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/systemd")
        .join(crabitty_brand::SESSIOND_UNIT_NAME)
}

fn service_keys(text: &str) -> Vec<(String, String)> {
    let mut section = String::new();
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            section = line.to_owned();
            continue;
        }
        if section == "[Service]"
            && let Some((k, v)) = line.split_once('=')
        {
            out.push((k.to_owned(), v.to_owned()));
        }
    }
    out
}

#[test]
fn the_unit_file_has_the_keys_the_daemon_and_a_live_upgrade_need() {
    let text = std::fs::read_to_string(unit_path()).expect("the unit file is shipped");
    let keys = service_keys(&text);
    let get = |k: &str| {
        keys.iter()
            .filter(|(key, _)| key == k)
            .map(|(_, v)| v.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(get("Type"), ["exec"]);
    let exec = get("ExecStart");
    assert_eq!(exec.len(), 1);
    // Where a default install puts the session executable and the
    // launcher looks for it (`<prefix>/lib/<DIR_NAME>/`, prefix `/usr`).
    assert_eq!(
        exec[0],
        format!(
            "/usr/lib/{}/{} daemon --foreground",
            crabitty_brand::DIR_NAME,
            crabitty_brand::SESSION_BINARY_NAME
        ),
        "{exec:?}"
    );
    assert_eq!(get("Restart"), ["no"]);
    assert!(
        get("KillMode").is_empty(),
        "stopping the unit ends the sessions"
    );
    assert_eq!(get("ExitType"), ["cgroup"]);
    assert_eq!(
        get("Environment"),
        [format!(
            "{}=cgroup",
            crabitty_sessiond::upgrade::unit_exit_type_var()
        )]
    );
    // The daemon started by this unit (foreground, under systemd) allows
    // the upgrade; the same daemon under a unit without the setting does
    // not.
    let env = |k: &str| match k {
        "INVOCATION_ID" => Some("x".into()),
        k if k == crabitty_sessiond::upgrade::unit_exit_type_var() => Some("cgroup".into()),
        _ => None,
    };
    assert!(crabitty_sessiond::upgrade::systemd_unit_allows_upgrade(true, &env).is_ok());
    let plain = |k: &str| (k == "INVOCATION_ID").then(|| "x".into());
    assert!(crabitty_sessiond::upgrade::systemd_unit_allows_upgrade(true, &plain).is_err());
}

/// When the unit file is not installed, a starter with a user manager
/// runs the daemon as a transient unit (`systemd-run`): the same command
/// in the foreground, the same `ExitType=` and variable (a live upgrade
/// works under it), named as the shipped unit, unloaded once it ends even
/// when it failed.
#[test]
fn the_transient_unit_runs_the_daemon_as_the_shipped_unit_does() {
    let text = std::fs::read_to_string(unit_path()).expect("the unit file is shipped");
    let keys = service_keys(&text);
    let get = |k: &str| {
        keys.iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let args: Vec<String> =
        crabitty_session_transport::transient_unit_args(Path::new("/opt/x/session"))
            .into_iter()
            .map(|a| a.into_string().expect("text"))
            .collect();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "-p" && w[1] == format!("ExitType={}", get("ExitType"))),
        "{args:?}"
    );
    assert!(
        args.contains(&format!("--setenv={}", get("Environment"))),
        "{args:?}"
    );
    assert!(args.contains(&"--collect".to_owned()), "{args:?}");
    assert!(args.contains(&"--user".to_owned()), "{args:?}");
    let stem = crabitty_brand::SESSIOND_UNIT_NAME
        .strip_suffix(".service")
        .expect("a service unit");
    assert!(args.contains(&format!("--unit={stem}")), "{args:?}");
    // The command after `--`: the session executable and the arguments of
    // ExecStart.
    let dash = args.iter().position(|a| a == "--").expect("--");
    let exec = get("ExecStart");
    let words: Vec<&str> = exec.split_whitespace().skip(1).collect();
    assert_eq!(args[dash + 1], "/opt/x/session");
    assert_eq!(&args[dash + 2..], words.as_slice());
}

/// Session sharing puts its socket in the machine's `/tmp`, where other
/// accounts find it. A private `/tmp` for the unit (systemd.exec(5):
/// `PrivateTmp=`, which `DynamicUser=` implies; `TemporaryFileSystem=`
/// over `/tmp`) would hide it from them.
#[test]
fn the_unit_file_keeps_the_machines_tmp() {
    let text = std::fs::read_to_string(unit_path()).expect("the unit file is shipped");
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let key = line.split_once('=').map_or("", |(k, _)| k.trim());
        assert!(
            !matches!(key, "PrivateTmp" | "DynamicUser" | "TemporaryFileSystem"),
            "{line}"
        );
    }
    assert!(
        !service_keys(&text).is_empty(),
        "the [Service] section is read"
    );
}

#[test]
fn systemd_analyze_knows_every_key() {
    let Some(tool) = ["/usr/bin/systemd-analyze", "/bin/systemd-analyze"]
        .iter()
        .map(Path::new)
        .find(|p| p.is_file())
    else {
        eprintln!("skipping: systemd-analyze is not installed");
        return;
    };
    let dir = std::env::temp_dir().join(format!("unit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // The installed executable is not here: verify the unit with a program
    // that exists (verify checks that ExecStart is executable).
    let text = std::fs::read_to_string(unit_path()).unwrap();
    let text: String = text
        .lines()
        .map(|l| {
            if l.starts_with("ExecStart=") {
                "ExecStart=/bin/true".to_owned()
            } else {
                l.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let file = dir.join(crabitty_brand::SESSIOND_UNIT_NAME);
    std::fs::write(&file, text).unwrap();
    let out = Command::new(tool)
        .args(["verify", "--man=no"])
        .arg(&file)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .output();
    let _ = std::fs::remove_dir_all(&dir);
    let Ok(out) = out else {
        eprintln!("skipping: systemd-analyze did not run");
        return;
    };
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let ours: Vec<&str> = report
        .lines()
        .filter(|l| l.contains(crabitty_brand::SESSIOND_UNIT_NAME))
        .collect();
    if !out.status.success() && ours.is_empty() {
        // A container without a usable systemd: nothing about our unit.
        eprintln!("skipping: systemd-analyze cannot verify here: {report}");
        return;
    }
    assert!(ours.is_empty(), "{ours:?}");
    assert!(out.status.success(), "{report}");
}

/// Every `[section] key=value` line outside comments, in order.
fn all_keys(text: &str) -> Vec<(String, String, String)> {
    let mut section = String::new();
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            section = line.to_owned();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.push((section.clone(), k.to_owned(), v.to_owned()));
        }
    }
    out
}

/// The unit `sessiond --at-login on` writes when none is installed has
/// every key of the shipped unit with the same value, and runs the given
/// session executable with the shipped unit's words. Broken, this shows
/// the two drifting apart (a unit at login without the live-upgrade
/// setting, another `Restart=`, another target).
#[test]
fn the_unit_written_for_login_is_the_shipped_unit_with_the_program_put_in() {
    let shipped = std::fs::read_to_string(unit_path()).expect("the unit file is shipped");
    let written =
        crabitty_session_transport::at_login::linux::unit_text(Path::new("/opt/x y/session"))
            .expect("a unit for a plain path");
    let shipped = all_keys(&shipped);
    let written = all_keys(&written);
    assert_eq!(shipped.len(), written.len(), "{shipped:?}\n{written:?}");
    for ((s_sec, s_key, s_val), (w_sec, w_key, w_val)) in shipped.iter().zip(&written) {
        assert_eq!((s_sec, s_key), (w_sec, w_key));
        if s_key == "ExecStart" {
            let words: Vec<&str> = s_val.split_whitespace().skip(1).collect();
            assert_eq!(
                w_val,
                &format!("\"/opt/x y/session\" {}", words.join(" ")),
                "{w_val}"
            );
        } else {
            assert_eq!(s_val, w_val, "{s_key}");
        }
    }
}

/// The real `sessiond --at-login on|status|off` in a private home: the
/// HOME and every XDG folder are the test's own, the user manager's socket
/// is a file of the test's, and `systemctl` on `PATH` is a script that
/// records its words and keeps the enabled state in a file (never the
/// machine's user manager). Broken, this shows the unit not written
/// where the user manager reads it, written without the session
/// executable, the manager not told, the status not following what the
/// manager says, the setting not recorded, or a word going ahead without
/// a user manager.
#[test]
fn at_login_writes_and_enables_the_unit_through_the_user_manager() {
    let unit = crabitty_brand::SESSIOND_UNIT_NAME;
    // The fixed folders of the user load path are the machine's: a unit
    // installed there would rightly not be written again.
    for d in [
        "/etc/systemd/user",
        "/usr/local/lib/systemd/user",
        "/usr/lib/systemd/user",
    ] {
        if Path::new(d).join(unit).exists() {
            eprintln!("skipping: the machine has the unit installed in {d}");
            return;
        }
    }
    let root = std::env::temp_dir().join(format!("at-login-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for sub in [
        "home", "config", "data", "state", "cache", "run", "bin", "xdg", "share",
    ] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(root.join("run"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(root.join("run/systemd")).unwrap();
    std::fs::write(root.join("run/systemd/private"), "").unwrap();
    let log = root.join("calls");
    let state = root.join("state-of-unit");
    let fake = root.join("bin/systemctl");
    std::fs::write(
        &fake,
        "#!/bin/sh\n\
         echo \"$*\" >> \"$FAKE_LOG\"\n\
         case \"$2\" in\n\
         is-enabled) s=$(cat \"$FAKE_STATE\" 2>/dev/null || echo disabled); echo \"$s\"; [ \"$s\" = enabled ] ;;\n\
         enable) echo enabled > \"$FAKE_STATE\" ;;\n\
         disable) echo disabled > \"$FAKE_STATE\" ;;\n\
         daemon-reload) ;;\n\
         *) echo \"unknown: $*\" >&2; exit 1 ;;\n\
         esac\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let session = {
        let exe = std::env::current_exe().unwrap();
        exe.parent()
            .and_then(Path::parent)
            .unwrap()
            .join(crabitty_brand::SESSION_BINARY_NAME)
    };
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
            .env("XDG_CONFIG_DIRS", root.join("xdg"))
            .env("XDG_DATA_DIRS", root.join("share"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .env("FAKE_LOG", &log)
            .env("FAKE_STATE", &state)
            .output()
            .expect("the session executable runs");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let calls = || std::fs::read_to_string(&log).unwrap_or_default();

    let (code, out, err) = run("on");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("The daemon will start when you log in."),
        "{out}"
    );
    let file = root.join("config/systemd/user").join(unit);
    let text = std::fs::read_to_string(&file).expect("the unit is written");
    assert!(
        text.contains(&format!(
            "\nExecStart=\"{}\" daemon --foreground\n",
            session.display()
        )),
        "{text}"
    );
    assert_eq!(
        calls()
            .lines()
            .filter(|l| !l.contains("is-enabled"))
            .collect::<Vec<_>>(),
        [
            "--user daemon-reload".to_owned(),
            format!("--user enable -- {unit}")
        ]
    );
    let config = root
        .join("config")
        .join(crabitty_brand::DIR_NAME)
        .join("config.toml");
    let saved = std::fs::read_to_string(&config).expect("the setting is saved");
    assert!(saved.contains("start_at_login = true"), "{saved}");

    let (code, out, err) = run("status");
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, "The daemon starts when you log in.\n");

    let (code, out, err) = run("off");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("The daemon will no longer start when you log in."),
        "{out}"
    );
    assert!(
        calls().contains(&format!("--user disable -- {unit}")),
        "{}",
        calls()
    );
    assert!(file.exists(), "off leaves the unit file");
    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains("start_at_login = false"), "{saved}");
    let (_, out, _) = run("status");
    assert_eq!(out, "The daemon does not start when you log in.\n");

    // The setting asks for the other: status says so.
    std::fs::write(&config, "[sessiond]\nstart_at_login = true\n").unwrap();
    let (_, out, _) = run("status");
    assert!(out.contains("start_at_login = true"), "{out}");

    // No user manager: refused (7), nothing run.
    std::fs::remove_file(root.join("run/systemd/private")).unwrap();
    let before = calls();
    let (code, out, err) = run("on");
    assert_eq!(code, Some(7), "{out}{err}");
    assert!(
        err.contains("No systemd user manager runs for this account"),
        "{err}"
    );
    assert_eq!(calls(), before);

    let _ = std::fs::remove_dir_all(&root);
}
