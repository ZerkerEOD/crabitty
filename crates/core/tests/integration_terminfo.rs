//! Our terminfo entry (daily-driver spec section 14.1): it compiles with
//! `tic`, `infocmp` shows the capabilities the spec lists, and once
//! compiled where ncurses looks, an unset `shell.term` picks it.
//! Skipped with a visible message when `tic` or `infocmp` is missing.

#![cfg(unix)]

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

fn which(prog: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_string_lossy()
        .split(':')
        .map(|d| PathBuf::from(d).join(prog))
        .find(|p| p.is_file())
}

#[test]
fn source_is_the_file_in_the_repository() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../terminfo")
        .join(format!("{}.terminfo", hermitty_brand::TERM_NAME));
    assert_eq!(
        std::fs::read_to_string(file).unwrap(),
        hermitty_core::env::TERMINFO_SOURCE
    );
    let first = hermitty_core::env::TERMINFO_SOURCE
        .lines()
        .find(|l| !l.starts_with('#') && !l.trim().is_empty())
        .unwrap();
    let names: Vec<&str> = first.trim_end_matches(',').split('|').collect();
    assert_eq!(names[0], hermitty_brand::TERM_NAME);
    assert!(names.contains(&hermitty_brand::DIR_NAME), "alias {names:?}");
}

#[test]
fn compiles_and_has_the_spec_capabilities() {
    let (Some(tic), Some(infocmp)) = (which("tic"), which("infocmp")) else {
        eprintln!("SKIP: tic or infocmp is not installed");
        return;
    };
    let dir = std::env::temp_dir().join(format!("core-terminfo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("entry.terminfo");
    std::fs::write(&src, hermitty_core::env::TERMINFO_SOURCE).unwrap();
    let out = Command::new(tic)
        .arg("-x")
        .arg("-o")
        .arg(&dir)
        .arg(&src)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tic: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    for name in [hermitty_brand::TERM_NAME, hermitty_brand::DIR_NAME] {
        let out = Command::new(&infocmp)
            .args(["-x", "-1", name])
            .env("TERMINFO", &dir)
            .env_remove("TERMINFO_DIRS")
            .output()
            .unwrap();
        assert!(out.status.success(), "infocmp {name}");
        let text = String::from_utf8_lossy(&out.stdout);
        let caps: Vec<&str> = text
            .lines()
            .skip(1)
            .map(|l| l.trim().trim_end_matches(','))
            .collect();
        let has = |c: &str| {
            caps.iter()
                .any(|l| *l == c || l.starts_with(&format!("{c}=")))
        };
        for cap in [
            "Tc", "RGB", "Smulx", "Setulc", "Ss", "Se", "Sync", "BE", "BD", "PS", "PE", "fullkbd",
            "XT",
        ] {
            assert!(has(cap), "{name} lacks {cap}:\n{text}");
        }
        // Inherited from xterm-256color.
        assert!(
            has("colors#256") || caps.contains(&"colors#0x100"),
            "{text}"
        );
        assert!(has("Smulx=\\E[4:%p1%dm"), "{text}");
        assert!(has("BE=\\E[?2004h") && has("BD=\\E[?2004l"), "{text}");
        assert!(has("Sync=\\E[?2026%?%p1%{1}%-%tl%eh%;"), "{text}");
    }
    // Found where ncurses looks, so it becomes the default TERM.
    let tdir = OsString::from(&dir);
    let var = move |k: &str| (k == "TERMINFO").then(|| tdir.clone());
    assert_eq!(
        hermitty_core::env::default_term(false, &var),
        hermitty_brand::TERM_NAME
    );
    // `install_terminfo` into a scratch HOME.
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let target = hermitty_core::env::install_terminfo_with(
        &dir.join("shell-integration"),
        &home,
        &which("tic").unwrap(),
    )
    .unwrap();
    assert_eq!(target, home.join(".terminfo"));
    let home_os = OsString::from(&home);
    let var = move |k: &str| (k == "HOME").then(|| home_os.clone());
    assert!(hermitty_core::env::terminfo_installed(
        hermitty_brand::TERM_NAME,
        &var,
        &|p| p.is_file()
    ));
    let _ = std::fs::remove_dir_all(&dir);
}
