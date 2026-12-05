//! Whether the Windows console shows keys typed ahead of a read: the
//! premise behind leaving nothing out of recordings on Windows. The
//! console documents that it echoes typed keys inside a line-mode read
//! (`ENABLE_ECHO_INPUT`: "Characters read by the ReadFile or ReadConsole
//! function are written to the active screen buffer as they are typed"),
//! so keys typed ahead should wait unseen until a program reads them, and
//! never show when that read has echo off. Nobody has seen it yet; these
//! tests are the first look, on the GitHub Windows runner.
//!
//! As in the other runs that worked, a separate process (the pane host)
//! makes the pseudoconsole and this test holds only the pipe ends; each
//! test is bounded by its own time limits (the collector's and
//! `with_timeout`). The pane host program must be built (see
//! `windows_hosted.rs`).

#![cfg(windows)]

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{Collector, command, options, send, with_timeout};
use crabitty_pty::hosted::spawn_hosted_at;
use crabitty_pty::{Command, Pty};

const SECRET: &str = "Zq7mWx3kPv9Lt";

fn host() -> PathBuf {
    if let Some(p) = std::env::var_os("PTY_TEST_PANE_HOST") {
        return p.into();
    }
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().and_then(|d| d.parent()).unwrap();
    let p = dir.join(format!(
        "{}{}",
        crabitty_brand::PANE_HOST_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ));
    assert!(
        p.is_file(),
        "the pane host program is not built: {} is missing (build the package {} first)",
        p.display(),
        crabitty_brand::PANE_HOST_BINARY_NAME
    );
    p
}

fn hosted(command: Command) -> Pty {
    spawn_hosted_at(&options(command), &host()).unwrap()
}

fn wait(child: crabitty_pty::Child) -> crabitty_pty::ExitStatus {
    with_timeout("child wait", move || {
        let mut child = child;
        child.wait().unwrap()
    })
}

/// Text with VT sequences and line breaks removed.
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

fn powershell(script: &str, interactive: bool) -> Command {
    let mut args = vec!["-NoLogo", "-NoProfile"];
    if !interactive {
        args.push("-NonInteractive");
    }
    args.extend(["-Command", script]);
    command("powershell.exe", &args)
}

/// W-1, first half. Broken (the premise false), this shows text typed
/// while a program sleeps appearing in the output although the program
/// reads it with echo off: the console would echo keys as they arrive,
/// and the echo of a typed-ahead password would reach recordings.
#[test]
fn keys_typed_ahead_of_a_read_without_echo_never_show() {
    let script = "\
        $sig = '[DllImport(\"kernel32.dll\")] public static extern IntPtr GetStdHandle(int n); \
                [DllImport(\"kernel32.dll\")] public static extern bool SetConsoleMode(IntPtr h, uint m); \
                [DllImport(\"kernel32.dll\", CharSet = CharSet.Unicode)] public static extern bool ReadConsoleW(IntPtr h, System.Text.StringBuilder b, uint n, out uint r, IntPtr c);'; \
        $k = Add-Type -MemberDefinition $sig -Name K -Namespace EchoProbe -PassThru; \
        $h = $k::GetStdHandle(-10); \
        Write-Output 'SLEEP-NOW'; \
        Start-Sleep -Seconds 2; \
        [void]$k::SetConsoleMode($h, 3); \
        Write-Output 'READ-NOW'; \
        $b = New-Object System.Text.StringBuilder 256; \
        $r = [uint32]0; \
        [void]$k::ReadConsoleW($h, $b, 256, [ref]$r, [IntPtr]::Zero); \
        Write-Output ('READ-LEN:' + $r)";
    let mut pty = hosted(powershell(script, false));
    let out = Collector::start(pty.reader);
    out.wait_for("SLEEP-NOW", |b| plain(b).contains("SLEEP-NOW"));
    std::thread::sleep(Duration::from_millis(200));
    send(&mut pty.writer, format!("{SECRET}\r").as_bytes());
    out.wait_for("READ-LEN", |b| plain(b).contains("READ-LEN:"));
    let status = wait(pty.child);
    let text = plain(&out.wait_eof());
    let leaked = text.contains(SECRET);
    eprintln!(
        "OBSERVED: W-1 ReadConsoleW without echo, typed ahead: shown in the output: {leaked}; \
         status {status:?}; output {text:?}"
    );
    assert!(!leaked, "typed-ahead text was echoed: {text}");
    assert!(
        text.contains("READ-LEN:15"),
        "the read did not get the line: {text}"
    );
}

/// W-1, second half. Broken (the premise false), this shows text typed
/// ahead of PowerShell's hidden prompt (`Read-Host -AsSecureString`)
/// appearing in the output.
#[test]
fn keys_typed_ahead_of_a_hidden_prompt_never_show() {
    let script = "\
        Write-Output 'SLEEP-NOW'; \
        Start-Sleep -Seconds 2; \
        $s = Read-Host -AsSecureString -Prompt 'SECRET-PROMPT'; \
        Write-Output ('SECURE-LEN:' + $s.Length)";
    let mut pty = hosted(powershell(script, true));
    let out = Collector::start(pty.reader);
    out.wait_for("SLEEP-NOW", |b| plain(b).contains("SLEEP-NOW"));
    std::thread::sleep(Duration::from_millis(200));
    send(&mut pty.writer, format!("{SECRET}\r").as_bytes());
    out.wait_for("SECURE-LEN", |b| plain(b).contains("SECURE-LEN:"));
    let status = wait(pty.child);
    let text = plain(&out.wait_eof());
    let leaked = text.contains(SECRET);
    eprintln!(
        "OBSERVED: W-1 Read-Host -AsSecureString, typed ahead: shown in the output: {leaked}; \
         status {status:?}; output {text:?}"
    );
    assert!(!leaked, "typed-ahead text was echoed: {text}");
    assert!(
        text.contains(&format!("SECURE-LEN:{}", SECRET.len())),
        "the prompt did not get the line: {text}"
    );
}

/// W-2. Broken (the premise false), this shows text typed while `cmd`
/// runs a command appearing before the command that reads it with echo
/// on (`set /p`) has started: the console would echo at arrival, as a
/// Unix terminal does.
#[test]
fn keys_typed_ahead_show_only_when_a_read_with_echo_takes_them() {
    let mut pty = hosted(command(
        "cmd.exe",
        &[
            "/d",
            "/c",
            "echo WAIT-NOW& ping -n 3 127.0.0.1 >nul & echo READ-NOW& set /p x=& echo DONE-NOW",
        ],
    ));
    let out = Collector::start(pty.reader);
    out.wait_for("WAIT-NOW", |b| plain(b).contains("WAIT-NOW"));
    std::thread::sleep(Duration::from_millis(300));
    let typed = "typed-ahead-w2";
    send(&mut pty.writer, format!("{typed}\r").as_bytes());
    out.wait_for("DONE-NOW", |b| plain(b).contains("DONE-NOW"));
    let status = wait(pty.child);
    let text = plain(&out.wait_eof());
    let read_at = text.find("READ-NOW");
    let typed_at = text.find(typed);
    eprintln!(
        "OBSERVED: W-2 typed during ping: first shown at {typed_at:?}, READ-NOW at {read_at:?}; \
         status {status:?}; output {text:?}"
    );
    let (Some(read_at), Some(typed_at)) = (read_at, typed_at) else {
        panic!("missing marks: {text}");
    };
    assert!(
        typed_at > read_at,
        "the typed text showed before the read: {text}"
    );
}
