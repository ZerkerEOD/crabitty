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
