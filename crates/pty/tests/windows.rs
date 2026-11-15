//! Windows ConPTY integration tests (renderer spec section 13.3), written
//! for the GitHub Windows runner's inbox ConPTY with `cmd.exe` and Windows
//! PowerShell. ConPTY re-renders the console screen, so output carries VT
//! sequences and is matched by substring, not byte for byte.
//!
//! On Windows the output pipe reaches EOF only after the pseudoconsole is
//! closed, which `Child::wait` does once the process exits (spec section
//! 8.3); every test therefore waits on the child before expecting EOF.

#![cfg(windows)]

mod common;

use common::{Collector, command, options, send, with_timeout};
use hermitty_pty::{ConptySource, ExitStatus, PtyBackend, PtyError, WinSize, spawn};

fn cmd(script: &str) -> hermitty_pty::Command {
    command("cmd.exe", &["/d", "/c", script])
}

fn wait(child: hermitty_pty::Child) -> ExitStatus {
    with_timeout("child wait", move || {
        let mut child = child;
        child.wait().unwrap()
    })
}

/// Text with VT sequences and line breaks removed, for matching words that
/// ConPTY may have split with cursor moves.
fn plain(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.peek() == Some(&'\\')) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if c != '\r' && c != '\n' {
            out.push(c);
        }
    }
    out
}

#[test]
fn inbox_backend_selected_and_output_read() {
    let mut options = options(cmd("echo hello-conpty"));
    options.conpty = ConptySource::Inbox;
    let pty = spawn(&options).unwrap();
    assert_eq!(pty.control.backend(), PtyBackend::ConptyInbox);
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let bytes = out.wait_eof();
    assert!(plain(&bytes).contains("hello-conpty"), "{bytes:?}");
}

#[test]
fn auto_falls_back_to_inbox_without_bundled_files() {
    // CI has no conpty.dll next to the test executable.
    let pty = spawn(&options(cmd("exit 0"))).unwrap();
    assert_eq!(pty.control.backend(), PtyBackend::ConptyInbox);
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    out.wait_eof();
}

#[test]
fn bundled_missing_is_an_open_error() {
    let mut options = options(cmd("exit 0"));
    options.conpty = ConptySource::Bundled(env!("CARGO_TARGET_TMPDIR").into());
    let err = spawn(&options).unwrap_err();
    assert!(matches!(err, PtyError::Open(_)), "{err:?}");
}

#[test]
fn echo_round_trip() {
    let mut pty = spawn(&options(command(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$l = [Console]::ReadLine(); Write-Output ('got:' + $l)",
        ],
    )))
    .unwrap();
    let out = Collector::start(pty.reader);
    send(&mut pty.writer, b"abc\r");
    let status = wait(pty.child);
    let bytes = out.wait_eof();
    assert!(status.success(), "{status:?}");
    assert!(plain(&bytes).contains("got:abc"), "{bytes:?}");
}

#[test]
fn large_output_reaches_the_last_line() {
    let pty = spawn(&options(cmd("for /L %i in (1,1,5000) do @echo line%i"))).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let bytes = out.wait_eof();
    let text = plain(&bytes);
    assert!(
        text.contains("line4999line5000"),
        "tail: {:?}",
        &text[text.len().saturating_sub(200)..]
    );
}

#[test]
fn resize_seen_by_child() {
    let mut pty = spawn(&options(command(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Write-Output ('size1:' + $Host.UI.RawUI.WindowSize.Width + 'x' + $Host.UI.RawUI.WindowSize.Height); \
             [void][Console]::ReadLine(); \
             Write-Output ('size2:' + $Host.UI.RawUI.WindowSize.Width + 'x' + $Host.UI.RawUI.WindowSize.Height)",
        ],
    )))
    .unwrap();
    let out = Collector::start(pty.reader);
    out.wait_for("size1", |b| plain(b).contains("size1:80x24"));
    pty.control
        .resize(WinSize {
            cols: 100,
            rows: 30,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    send(&mut pty.writer, b"\r");
    out.wait_for("size2", |b| plain(b).contains("size2:100x30"));
    assert!(wait(pty.child).success());
    out.wait_eof();
}

#[test]
fn mode_con_reports_the_size() {
    let pty = spawn(&options(cmd("mode con"))).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let text = plain(&out.wait_eof());
    let squeezed: String = text.split_whitespace().collect();
    assert!(squeezed.contains("Lines:24"), "{text}");
    assert!(squeezed.contains("Columns:80"), "{text}");
}

#[test]
fn exit_code() {
    let pty = spawn(&options(cmd("exit 7"))).unwrap();
    let out = Collector::start(pty.reader);
    let status = wait(pty.child);
    assert_eq!(
        status,
        ExitStatus {
            code: Some(7),
            signal: None
        }
    );
    out.wait_eof();
}

#[test]
fn terminate_ends_the_session() {
    let pty = spawn(&options(command(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-Command",
            "Start-Sleep -Seconds 1000",
        ],
    )))
    .unwrap();
    let out = Collector::start(pty.reader);
    pty.control.terminate();
    pty.control.terminate();
    let status = wait(pty.child);
    assert!(status.code.is_some());
    assert!(!status.success());
    out.wait_eof();
}

#[test]
fn dropping_control_ends_the_session() {
    let pty = spawn(&options(cmd("pause"))).unwrap();
    let out = Collector::start(pty.reader);
    drop(pty.control);
    let status = wait(pty.child);
    assert!(status.code.is_some());
    out.wait_eof();
}

#[test]
fn environment_set_and_removed() {
    let mut command = cmd("echo [%PTY_A%] [%PTY_GONE%] [%USERNAME%]");
    command.env = vec![
        ("PTY_A".into(), Some("x y=z".into())),
        ("PTY_GONE".into(), Some("1".into())),
        ("pty_gone".into(), None),
        ("USERNAME".into(), None),
    ];
    let pty = spawn(&options(command)).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let text = plain(&out.wait_eof());
    // cmd leaves an undefined %VAR% as written.
    assert!(text.contains("[x y=z] [%PTY_GONE%] [%USERNAME%]"), "{text}");
}

#[test]
fn environment_not_inherited() {
    let mut command = cmd("set");
    command.inherit_env = false;
    let system_root = std::env::var_os("SystemRoot").unwrap();
    command.env = vec![
        ("SystemRoot".into(), Some(system_root)),
        ("PTY_ONLY".into(), Some("1".into())),
    ];
    let pty = spawn(&options(command)).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let text = plain(&out.wait_eof());
    assert!(text.contains("PTY_ONLY=1"), "{text}");
    assert!(!text.contains("USERNAME="), "{text}");
}

#[test]
fn arguments_quoted_for_the_c_runtime() {
    // `-Command` would join the arguments into the script; `-File` passes
    // them through as `$args`.
    let script = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("pty-args.ps1");
    std::fs::write(
        &script,
        "foreach ($a in $args) { Write-Output ('<' + $a + '>') }\r\n",
    )
    .unwrap();
    let mut options = options(command(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            script.to_str().unwrap(),
            "a b",
            r"c\\",
            r"d\ e\",
        ],
    ));
    options.size.cols = 200;
    let pty = spawn(&options).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let text = plain(&out.wait_eof());
    assert!(text.contains("<a b>"), "{text}");
    assert!(text.contains(r"<c\\>"), "{text}");
    assert!(text.contains(r"<d\ e\>"), "{text}");
}

#[test]
fn working_directory() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("pty cwd");
    std::fs::create_dir_all(&dir).unwrap();
    let mut command = cmd("cd");
    command.cwd = Some(dir.clone());
    let mut options = options(command);
    options.size.cols = 250;
    let pty = spawn(&options).unwrap();
    let out = Collector::start(pty.reader);
    assert!(wait(pty.child).success());
    let text = plain(&out.wait_eof()).to_lowercase();
    let want = dir.display().to_string().to_lowercase();
    assert!(text.contains(&want), "{text} does not contain {want}");
}

#[test]
fn missing_program_is_a_spawn_error() {
    let err = spawn(&options(command("no-such-program-xyz.exe", &[]))).unwrap_err();
    match err {
        PtyError::Spawn { source, .. } => {
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("unexpected error {other:?}"),
    }
    let err = spawn(&options(command("C:\\nonexistent\\xyz.exe", &[]))).unwrap_err();
    assert!(matches!(err, PtyError::Spawn { .. }), "{err:?}");
}

#[test]
fn missing_working_directory_is_a_spawn_error() {
    let mut command = cmd("exit 0");
    command.cwd = Some("C:\\nonexistent\\dir-xyz".into());
    let err = spawn(&options(command)).unwrap_err();
    assert!(matches!(err, PtyError::Spawn { .. }), "{err:?}");
}

#[test]
fn rapid_spawn_and_terminate() {
    for _ in 0..30 {
        let pty = spawn(&options(cmd("pause"))).unwrap();
        let out = Collector::start(pty.reader);
        pty.control.terminate();
        wait(pty.child);
        out.wait_eof();
    }
}
