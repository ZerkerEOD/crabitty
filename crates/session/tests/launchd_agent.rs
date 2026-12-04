//! The shipped launchd agent of the background session service
//! (`packaging/launchd/`, macOS): its file name and label are the ones a
//! start looks for, it runs `daemon --foreground`, it is not started when
//! launchd reads it at login and not restarted when it stops, and the
//! install script points it at its own prefix. On macOS `plutil -lint`
//! (which only reads the file) must accept it. The file is plain data, so
//! every system checks it.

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
