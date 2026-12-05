//! The terminal's echo settings as our side of a real PTY reads them
//! (`PtyWriter::echo_modes`), and the count of output not read yet
//! (`PtyWriter::unread_output`). Written to run on Linux and macOS; not
//! run anywhere yet.
//!
//! The program in the pane is `sh -c` with a script, not an interactive
//! shell: a line editor sets its own terminal modes while it waits for a
//! line, which would hide what `stty` set. Each step of the script prints
//! a marker and then waits in `read`, which does not touch the modes.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod common;

use std::io::Read;
use std::time::{Duration, Instant};

use common::{Collector, command, options, send};
use crabitty_pty::EchoModes;

/// Waits until the writer reads modes that satisfy `ok`, so that a step's
/// `stty` has surely been applied (its marker is printed after it, but the
/// check does not rely on that alone); panics with the last modes read.
fn wait_modes(
    writer: &crabitty_pty::PtyWriter,
    what: &str,
    ok: impl Fn(&EchoModes) -> bool,
) -> EchoModes {
    let until = Instant::now() + common::TIMEOUT;
    let mut last = None;
    while Instant::now() < until {
        last = writer.echo_modes();
        if let Some(m) = last
            && ok(&m)
        {
            return m;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{what}: the master never reported it; last read {last:?}");
}

/// Broken, the flags read from the master would not follow what the
/// program set on its terminal (`stty -echo`, `-icanon`, `-echoctl`, then
/// all three back on), and the typed-echo filter would hide or keep the
/// wrong text.
#[test]
fn the_master_reports_the_flags_the_program_sets() {
    let script = "echo step-zero; read x; \
                  stty -echo; echo step-one; read x; \
                  stty -icanon; echo step-two; read x; \
                  stty -echoctl; echo step-three; read x; \
                  stty echo icanon echoctl; echo step-four; read x";
    let pty = crabitty_pty::spawn(&options(command("sh", &["-c", script]))).unwrap();
    let mut writer = pty.writer;
    let out = Collector::start(pty.reader);

    out.wait_contains("step-zero");
    let m = wait_modes(&writer, "the defaults", |m| m.echo && m.icanon);
    assert!(m.echoctl && m.isig && m.iexten, "{m:?}");
    assert!(m.opost && m.onlcr && m.icrnl, "{m:?}");
    assert_eq!(m.vintr, Some(0x03), "{m:?}");
    assert_eq!(m.veof, Some(0x04), "{m:?}");

    send(&mut writer, b"\n");
    out.wait_contains("step-one");
    let m = wait_modes(&writer, "-echo", |m| !m.echo);
    assert!(m.icanon && m.echoctl, "only echo changed: {m:?}");

    send(&mut writer, b"\n");
    out.wait_contains("step-two");
    let m = wait_modes(&writer, "-icanon", |m| !m.icanon);
    assert!(!m.echo && m.echoctl, "{m:?}");

    send(&mut writer, b"\n");
    out.wait_contains("step-three");
    let m = wait_modes(&writer, "-echoctl", |m| !m.echoctl);
    assert!(!m.echo && !m.icanon, "{m:?}");

    send(&mut writer, b"\n");
    out.wait_contains("step-four");
    wait_modes(&writer, "all back on", |m| m.echo && m.icanon && m.echoctl);

    send(&mut writer, b"\n");
    let mut child = pty.child;
    assert!(child.wait().unwrap().success());
    drop(out);
    drop(pty.control);
}

/// Linux: `FIONREAD` on the master counts output the program wrote and
/// nobody read, and the count falls to 0 once it is read. macOS: no
/// count (two runs showed its `FIONREAD` on a master answers 0 while
/// output waits). Broken, the stream position of typed input would be guessed
/// wrongly and program output could be taken for an echo.
#[test]
fn unread_output_is_counted_where_the_system_tells_it() {
    let pty = crabitty_pty::spawn(&options(command(
        "sh",
        &["-c", "printf 0123456789; read x"],
    )))
    .unwrap();
    let mut writer = pty.writer;
    let mut reader = pty.reader;
    #[cfg(target_os = "macos")]
    {
        assert_eq!(writer.unread_output(), None);
        let mut got = Vec::new();
        let mut buf = [0u8; 64];
        while got.len() < 10 {
            let n = reader.read(&mut buf).unwrap();
            assert!(n > 0, "output ended early: {got:?}");
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, b"0123456789");
        assert_eq!(writer.unread_output(), None);
    }
    #[cfg(target_os = "linux")]
    {
        let until = Instant::now() + common::TIMEOUT;
        while writer.unread_output() != Some(10) {
            assert!(
                Instant::now() < until,
                "never 10 bytes unread: {:?}",
                writer.unread_output()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut buf = [0u8; 64];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"0123456789");
        assert_eq!(writer.unread_output(), Some(0));
    }
    // The echo of the line that ends the program is read too: on macOS a
    // program does not end while output it caused waits unread (a run
    // showed the exit held back until the echo was read).
    let out = Collector::start(reader);
    send(&mut writer, b"\n");
    let mut child = pty.child;
    assert!(child.wait().unwrap().success());
    drop(out);
    drop(pty.control);
}
