//! Profile detection parsers and detection from fake sources
//! (daily-driver spec sections 8.3 and 21): `/etc/shells` samples,
//! `/etc/passwd`, `wsl --list --quiet` UTF-16 samples, Windows locations,
//! and the detection cache.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crabitty_core::profile::{
    Detected, ShellKind, UnixSources, WindowsSources, decode_cache, detect_unix, detect_windows,
    encode_cache, is_wsl_name, load_cache, parse_etc_shells, parse_wsl_list, passwd_shell,
    store_cache,
};

const ARCH_SHELLS: &str = "# Pathnames of valid login shells.\n# See shells(5) for details.\n\n/bin/sh\n/bin/bash\n/bin/rbash\n/usr/bin/sh\n/usr/bin/bash\n/usr/bin/rbash\n/usr/bin/git-shell\n/bin/zsh\n/usr/bin/zsh\n/usr/bin/systemd-home-fallback-shell\n/usr/bin/fish\n/bin/fish\n";

const DEBIAN_SHELLS: &str = "# /etc/shells: valid login shells\n/bin/sh\n/usr/bin/sh\n/bin/bash\n/usr/bin/bash\n/bin/rbash\n/usr/bin/rbash\n/bin/dash\n/usr/bin/dash\n/usr/bin/tmux\n/usr/sbin/nologin\n/bin/false\n";

#[test]
fn etc_shells_parsing() {
    assert_eq!(parse_etc_shells(ARCH_SHELLS).len(), 12);
    let cases: &[(&str, &[&str])] = &[
        ("", &[]),
        ("# only a comment\n", &[]),
        ("/bin/sh\r\n/bin/zsh # trailing\n", &["/bin/sh", "/bin/zsh"]),
        ("relative/sh\n  /bin/ksh  \n", &["/bin/ksh"]),
        ("/bin/a b\n/bin/\u{7}x\n/bin/ok\n", &["/bin/ok"]),
    ];
    for (text, want) in cases {
        assert_eq!(parse_etc_shells(text), *want, "{text:?}");
    }
    let flood = "/bin/x\n".repeat(10_000);
    assert_eq!(parse_etc_shells(&flood).len(), 256);
    let long = format!("/{}\n", "a".repeat(5000));
    assert!(parse_etc_shells(&long).is_empty());
}

#[test]
fn passwd_parsing() {
    let text = "root:x:0:0::/root:/usr/bin/bash\nme:x:1000:1000:Me,,,:/home/me:/usr/bin/fish\nbad:x:1001\nx:x:1002:1002::/h:relative\n";
    assert_eq!(passwd_shell(text, 0).as_deref(), Some("/usr/bin/bash"));
    assert_eq!(passwd_shell(text, 1000).as_deref(), Some("/usr/bin/fish"));
    assert_eq!(passwd_shell(text, 1001), None);
    assert_eq!(passwd_shell(text, 1002), None);
    assert_eq!(passwd_shell(text, 4242), None);
}

/// A fake file system: `links` maps a path to its canonical target.
fn unix(
    etc: &str,
    login: Option<&str>,
    present: &'static [&'static str],
    links: &'static [(&'static str, &'static str)],
) -> Vec<Detected> {
    let canonical = move |p: &Path| -> Option<PathBuf> {
        let s = p.to_str()?;
        let s = s
            .strip_prefix("/bin/")
            .map_or(s.to_owned(), |r| format!("/usr/bin/{r}"));
        let s = links
            .iter()
            .find(|(from, _)| *from == s)
            .map_or(s.clone(), |(_, to)| (*to).to_owned());
        Some(PathBuf::from(s))
    };
    let is_exec = move |p: &Path| {
        let s = p.to_str().unwrap_or("");
        let s = s
            .strip_prefix("/bin/")
            .map_or(s.to_owned(), |r| format!("/usr/bin/{r}"));
        present.contains(&s.as_str())
    };
    detect_unix(&UnixSources {
        etc_shells: Some(etc),
        login_shell: login.map(str::to_owned),
        canonical: &canonical,
        is_executable: &is_exec,
    })
}

fn ids(d: &[Detected]) -> Vec<&str> {
    d.iter().map(|d| d.id.as_str()).collect()
}

#[test]
fn unix_detection_from_samples() {
    let present: &'static [&'static str] = &[
        "/usr/bin/sh",
        "/usr/bin/bash",
        "/usr/bin/rbash",
        "/usr/bin/git-shell",
        "/usr/bin/zsh",
        "/usr/bin/systemd-home-fallback-shell",
        "/usr/bin/fish",
    ];
    let links: &'static [(&'static str, &'static str)] = &[
        ("/usr/bin/sh", "/usr/bin/bash"),
        ("/usr/bin/rbash", "/usr/bin/bash"),
    ];
    let d = unix(ARCH_SHELLS, Some("/usr/bin/fish"), present, links);
    assert_eq!(
        ids(&d),
        [
            "auto:shell:/usr/bin/fish",
            "auto:shell:/bin/sh",
            "auto:shell:/bin/bash",
            "auto:shell:/bin/rbash",
            "auto:shell:/bin/zsh",
        ],
        "login shell first; one entry per program and name; non-shells skipped"
    );
    assert_eq!(d[0].kind, ShellKind::Fish);
    assert_eq!(d[0].profile.title.as_deref(), Some("fish"));
    assert_eq!(d[0].profile.program.as_deref(), Some("/usr/bin/fish"));
    assert_eq!(d[2].kind, ShellKind::Bash);
    assert_eq!(d[1].kind, ShellKind::Other);

    // Debian: nologin, false and missing programs are skipped.
    let d = unix(
        DEBIAN_SHELLS,
        None,
        &[
            "/usr/bin/sh",
            "/usr/bin/bash",
            "/usr/bin/dash",
            "/usr/sbin/nologin",
            "/usr/bin/false",
        ],
        &[("/usr/bin/sh", "/usr/bin/dash")],
    );
    assert_eq!(
        ids(&d),
        [
            "auto:shell:/bin/sh",
            "auto:shell:/bin/bash",
            "auto:shell:/bin/dash"
        ]
    );

    // A login shell that is not executable, and no /etc/shells.
    let none = detect_unix(&UnixSources {
        etc_shells: None,
        login_shell: Some("/nope/zsh".into()),
        canonical: &|_| None,
        is_executable: &|_| false,
    });
    assert!(none.is_empty());

    // Same file name in two places: titles show the path.
    let d = unix(
        "/usr/bin/zsh\n/usr/local/bin/zsh\n",
        None,
        &["/usr/bin/zsh", "/usr/local/bin/zsh"],
        &[],
    );
    assert_eq!(d.len(), 2);
    assert_eq!(d[0].profile.title.as_deref(), Some("/usr/bin/zsh"));
    assert_eq!(d[1].profile.title.as_deref(), Some("/usr/local/bin/zsh"));
}

fn utf16le(s: &str, bom: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if bom {
        out.extend_from_slice(&[0xff, 0xfe]);
    }
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

#[test]
fn wsl_list_parsing() {
    // What `wsl.exe --list --quiet` prints: UTF-16LE, CRLF line ends.
    let sample = "Ubuntu-24.04\r\ndocker-desktop\r\nkali-linux\r\n";
    let want = ["Ubuntu-24.04", "docker-desktop", "kali-linux"];
    assert_eq!(parse_wsl_list(&utf16le(sample, false)), want);
    assert_eq!(parse_wsl_list(&utf16le(sample, true)), want);
    // With WSL_UTF8=1 the output is UTF-8.
    assert_eq!(parse_wsl_list(sample.as_bytes()), want);
    // Trailing NULs, blank lines, duplicates, hostile names.
    let messy =
        "\u{feff}Debian\r\n\r\n  Arch \r\nDebian\r\nbad name\r\n$(x)\r\n\u{1b}[31m\r\nOk.1_2\0\0";
    assert_eq!(
        parse_wsl_list(&utf16le(messy, false)),
        ["Debian", "Arch", "Ok.1_2"]
    );
    // Nothing installed / odd bytes.
    assert!(parse_wsl_list(&[]).is_empty());
    assert!(parse_wsl_list(&[0xff]).is_empty());
    assert!(parse_wsl_list(&utf16le("\r\n", false)).is_empty());
    // An error message (not names) in UTF-16: words with spaces dropped.
    let err = utf16le(
        "Windows Subsystem for Linux has no installed distributions.\r\n",
        false,
    );
    assert!(parse_wsl_list(&err).is_empty());
    // Bounded.
    let many: String = (0..1000).map(|i| format!("d{i}\r\n")).collect();
    assert_eq!(parse_wsl_list(&utf16le(&many, false)).len(), 64);
    for (name, ok) in [
        ("Ubuntu", true),
        ("Ubuntu-24.04", true),
        ("a_b.c-d", true),
        ("", false),
        ("a b", false),
        ("a/b", false),
        ("-", true),
        (&"x".repeat(65), false),
    ] {
        assert_eq!(is_wsl_name(name), ok, "{name:?}");
    }
}

fn win_env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
    move |k: &str| {
        pairs
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| OsString::from(v))
    }
}

#[test]
fn windows_detection_from_fakes() {
    let env = win_env(&[
        ("PATH", r"C:\Windows\system32;C:\Program Files\PowerShell\7"),
        ("ProgramFiles", r"C:\Program Files"),
        ("LOCALAPPDATA", r"C:\Users\u\AppData\Local"),
        ("SystemRoot", r"C:\Windows"),
        ("ComSpec", r"C:\Windows\system32\cmd.exe"),
        ("WSLENV", "FOO/u:TERM"),
    ]);
    let files: Vec<PathBuf> = [
        r"C:\Program Files\PowerShell\7\pwsh.exe",
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        r"C:\Windows\system32\cmd.exe",
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Windows\System32\wsl.exe",
    ]
    .iter()
    .map(|s| win_path(s))
    .collect();
    let exists = |p: &Path| files.iter().any(|f| norm(f) == norm(p));
    let wsl = || Some(utf16le("Ubuntu\r\nDebian\r\n", false));
    let d = detect_windows(&WindowsSources {
        env: &env,
        exists: &exists,
        git_install_path: None,
        wsl_list: &wsl,
    });
    assert_eq!(
        ids(&d),
        [
            "auto:pwsh",
            "auto:powershell",
            "auto:cmd",
            "auto:git-bash",
            "auto:wsl:Ubuntu",
            "auto:wsl:Debian",
        ]
    );
    assert_eq!(d[0].kind, ShellKind::Pwsh);
    assert_eq!(d[1].kind, ShellKind::WindowsPowerShell);
    assert_eq!(d[2].kind, ShellKind::Cmd);
    assert_eq!(d[3].kind, ShellKind::Bash);
    assert_eq!(
        d[3].profile.args.as_deref(),
        Some(&["--login".to_owned(), "-i".to_owned()][..])
    );
    let ubuntu = &d[4];
    assert_eq!(ubuntu.kind, ShellKind::Wsl);
    assert_eq!(
        ubuntu.profile.args.as_deref(),
        Some(
            &[
                "-d".to_owned(),
                "Ubuntu".to_owned(),
                "--cd".to_owned(),
                "~".to_owned()
            ][..]
        )
    );
    let wslenv = &ubuntu.profile.env.as_ref().unwrap()["WSLENV"];
    assert_eq!(
        wslenv,
        "FOO/u:TERM:COLORTERM:TERM_PROGRAM:TERM_PROGRAM_VERSION"
    );

    // Nothing but cmd; WSL listing failed; no wsl.exe means no listing.
    let only_cmd: Vec<PathBuf> = vec![win_path(r"C:\Windows\system32\cmd.exe")];
    let exists = |p: &Path| only_cmd.iter().any(|f| norm(f) == norm(p));
    let called = std::cell::Cell::new(false);
    let wsl = || {
        called.set(true);
        None
    };
    let d = detect_windows(&WindowsSources {
        env: &env,
        exists: &exists,
        git_install_path: None,
        wsl_list: &wsl,
    });
    assert_eq!(ids(&d), ["auto:cmd"]);
    assert!(!called.get(), "wsl.exe is not run when it does not exist");

    // The Store alias of pwsh, and Git from the registry seam.
    let env = win_env(&[("LOCALAPPDATA", r"C:\L"), ("SystemRoot", r"C:\W")]);
    let files = [
        win_path(r"C:\L\Microsoft\WindowsApps\pwsh.exe"),
        win_path(r"D:\Git\bin\bash.exe"),
    ];
    let exists = |p: &Path| files.iter().any(|f| norm(f) == norm(p));
    let d = detect_windows(&WindowsSources {
        env: &env,
        exists: &exists,
        git_install_path: Some(win_path(r"D:\Git")),
        wsl_list: &|| None,
    });
    assert_eq!(ids(&d), ["auto:pwsh", "auto:git-bash"]);
}

/// Paths compared with either separator.
fn norm(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// A Windows path as `Path::join` builds it on this platform. On Windows
/// that is the path itself (pushing onto a bare `C:` would make the
/// drive-relative `C:Windows`); elsewhere `\\` is not a separator, so the
/// parts are pushed one by one, as the detection's joins do.
fn win_path(s: &str) -> PathBuf {
    if cfg!(windows) {
        return PathBuf::from(s);
    }
    let mut parts = s.split('\\');
    let mut p = PathBuf::from(parts.next().unwrap());
    for part in parts {
        p.push(part);
    }
    p
}

fn sample() -> Vec<Detected> {
    unix(
        "/usr/bin/zsh\n/usr/bin/bash\n",
        None,
        &["/usr/bin/zsh", "/usr/bin/bash"],
        &[],
    )
}

#[test]
fn cache_round_trip_and_hostile_input() {
    let d = sample();
    let bytes = encode_cache(7, &d);
    assert_eq!(decode_cache(&bytes, 7), Some(d.clone()));
    assert_eq!(decode_cache(&bytes, 8), None, "fingerprint");
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert_eq!(decode_cache(&trailing, 7), None);
    let mut magic = bytes.clone();
    magic[0] ^= 1;
    assert_eq!(decode_cache(&magic, 7), None);
    // An id outside `auto:` and an invalid profile are refused.
    let mut bad = d.clone();
    bad[0].id = "work".into();
    assert_eq!(decode_cache(&encode_cache(7, &bad), 7), None);
    let mut bad = d.clone();
    bad[0].profile.font_size = Some(1000.0);
    assert_eq!(decode_cache(&encode_cache(7, &bad), 7), None);
    let mut bad = d.clone();
    bad[0].profile.program = Some("a\0b".into());
    assert_eq!(decode_cache(&encode_cache(7, &bad), 7), None);
    // Every truncation and byte flip: no panic.
    for n in 0..bytes.len() {
        let _ = decode_cache(&bytes[..n], 7);
        let mut m = bytes.clone();
        m[n] = m[n].wrapping_add(0x55);
        let _ = decode_cache(&m, 7);
    }
    // Through a file.
    let dir = std::env::temp_dir().join(format!("core-profile-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("profiles-v1.bin");
    store_cache(&path, 9, &d).unwrap();
    assert_eq!(load_cache(&path, 9), Some(d));
    assert_eq!(load_cache(&dir.join("missing"), 9), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn detection_on_this_machine_reports_observations() {
    // Not an assertion about the machine: detection runs and its result is
    // consistent with the rules.
    let d = crabitty_core::profile::detect();
    eprintln!("detected: {:?}", ids(&d));
    for x in &d {
        assert!(x.id.starts_with("auto:shell:/"), "{}", x.id);
        let p = x.profile.program.as_deref().unwrap();
        assert!(Path::new(p).is_file(), "{p}");
    }
    let mut seen = std::collections::HashSet::new();
    assert!(
        d.iter().all(|x| seen.insert(x.id.clone())),
        "ids are unique"
    );
}

#[cfg(windows)]
#[test]
fn detection_on_windows_reports_observations() {
    let started = std::time::Instant::now();
    let d = crabitty_core::profile::detect();
    eprintln!("detected in {:?}: {:?}", started.elapsed(), ids(&d));
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert!(d.iter().any(|x| x.id == "auto:cmd"), "cmd is always there");
    let raw = crabitty_core::profile::wsl_list_output(crabitty_core::profile::WSL_LIST_TIMEOUT);
    eprintln!(
        "wsl --list --quiet: {:?}",
        raw.as_deref().map(parse_wsl_list)
    );
}
