//! The in-terminal client's console layer on Windows, run inside a
//! pseudoconsole of our own (this test is the outer terminal): raw mode
//! turns on virtual-terminal input and line editing off, a key typed into
//! the pseudoconsole reaches the client as its byte, a resize of the
//! pseudoconsole reaches the client as a size change, the modes come back
//! on detach, and the guardian puts them back after the client was killed;
//! the pointer, a paste, the focus and an arrow key reach the client's
//! decoder as what they are, and the start-up probe gets its answer.
//!
//! The program inside the pseudoconsole is this test executable again,
//! run with `--exact console_child` and a role in [`ROLE`]; it prints
//! `MARK:<name>:<value>;` lines, which the outside reads from the
//! pseudoconsole's output (re-rendered by it, so matched as text with the
//! terminal sequences taken out). Every wait has its own deadline, and
//! every finding is printed as an `OBSERVED:` line before it is asserted,
//! so that one run says what the system did.

#![cfg(windows)]

use std::ffi::OsString;
use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crabitty_pty::console;
use crabitty_tui::app::term;
use crabitty_tui::probe::ProbeContext;
use crabitty_tui::{InputDecoder, OuterCaps, OuterInput, Probe, ProbeState};
use crabitty_vt_core::input::{Key, MouseButton, MouseEventKind};

/// The role of the child run (unset: the ordinary test run, where the
/// child entry does nothing).
const ROLE: &str = "TUI_CONSOLE_TEST_ROLE";

/// How long any one step may take.
const STEP: Duration = Duration::from_secs(60);

fn mark(name: &str, value: &str) {
    // Each mark on a line of its own, from its first column (raw mode
    // turns off the carriage return of a line feed).
    let mut out = std::io::stdout();
    let _ = write!(out, "\r\nMARK:{name}:{value};\r\n");
    let _ = out.flush();
}

fn modes_text(m: &console::ConsoleModes) -> String {
    format!("in={:#06x}/out={:#06x}", m.input, m.output)
}

fn child_args() -> Vec<OsString> {
    [
        "--exact",
        "console_child",
        "--nocapture",
        "--test-threads=1",
    ]
    .iter()
    .map(OsString::from)
    .collect()
}

/// The child: what the role asks, inside the pseudoconsole.
#[test]
fn console_child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    match role.as_str() {
        "raw" => child_raw(),
        "guard" => child_guard(),
        "victim" => child_victim(),
        "input" => child_input(),
        "probe" => child_probe(),
        other => mark("unknown-role", other),
    }
}

fn child_raw() {
    let before = match console::save() {
        Ok(m) => m,
        Err(e) => return mark("no-console", &e.to_string()),
    };
    mark("before", &modes_text(&before));
    let restorer = match term::Restorer::raw() {
        Ok(r) => r,
        Err(e) => return mark("raw-failed", &e.to_string()),
    };
    let now = console::save().unwrap_or(before);
    mark(
        "raw",
        &format!(
            "vt={}/line={}/{}",
            u8::from(now.vt_input()),
            u8::from(now.line_editing()),
            modes_text(&now)
        ),
    );
    let (resized_tx, resized) = mpsc::channel();
    term::on_resize(Box::new(move || {
        let _ = resized_tx.send(());
    }));
    let (keys_tx, keys) = mpsc::channel::<Vec<u8>>();
    let _ = std::thread::Builder::new()
        .name("console-input".into())
        .spawn(move || {
            let mut input = term::input();
            let mut buf = [0u8; 256];
            while let Ok(n) = input.read(&mut buf) {
                if n == 0 || keys_tx.send(buf[..n].to_vec()).is_err() {
                    return;
                }
            }
        });
    mark("waiting-key", "q");
    match keys.recv_timeout(STEP) {
        Ok(b) => mark("key", &hex(&b)),
        Err(_) => mark("key", "none"),
    }
    mark("waiting-resize", "100x30");
    match resized.recv_timeout(STEP) {
        Ok(()) => {
            let (c, r) = term::size().unwrap_or((0, 0));
            mark("resized", &format!("{c}x{r}"));
        }
        Err(_) => mark("resized", "none"),
    }
    restorer.restore(&[]);
    let after = console::save().unwrap_or(now);
    mark(
        "restored",
        &format!("{}/{}", u8::from(after == before), modes_text(&after)),
    );
}

fn child_guard() {
    let before = match console::save() {
        Ok(m) => m,
        Err(e) => return mark("no-console", &e.to_string()),
    };
    mark("guard-before", &modes_text(&before));
    let exe = std::env::current_exe().expect("own path");
    let mut cmd = std::process::Command::new(exe);
    cmd.args(child_args()).env(ROLE, "victim");
    match term::guard(cmd) {
        Ok(status) => mark(
            "guard-status",
            &format!(
                "{}/killed={}",
                status
                    .code()
                    .map_or_else(|| "none".into(), |c| c.to_string()),
                u8::from(term::killed(&status))
            ),
        ),
        Err(e) => mark("guard-failed", &e.to_string()),
    }
    let after = console::save().unwrap_or(before);
    mark(
        "guard-restored",
        &format!("{}/{}", u8::from(after == before), modes_text(&after)),
    );
}

fn child_victim() {
    let _restorer = match term::Restorer::raw() {
        Ok(r) => r,
        Err(e) => return mark("victim-failed", &e.to_string()),
    };
    let raw = console::save().map_or_else(|e| e.to_string(), |m| modes_text(&m));
    mark("victim-raw", &raw);
    mark("victim", &std::process::id().to_string());
    // Waits to be killed; ends by itself (without restoring) after a
    // bound, so that a broken kill cannot hang the run.
    let end = Instant::now() + STEP;
    while Instant::now() < end {
        std::thread::park_timeout(end.saturating_duration_since(Instant::now()));
    }
}

/// The bytes the client reads, from a thread of their own.
fn typed() -> Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let _ = std::thread::Builder::new()
        .name("console-input".into())
        .spawn(move || {
            let mut input = term::input();
            let mut buf = [0u8; 1024];
            while let Ok(n) = input.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    return;
                }
            }
        });
    rx
}

/// One event in few characters (a mark must fit on a row).
fn short(e: &OuterInput) -> String {
    match e {
        OuterInput::Key(k) => format!("key {:?}", k.key),
        OuterInput::Mouse(m) => {
            let button = match m.button {
                Some(MouseButton::Left) => "left",
                Some(_) => "other",
                None => "none",
            };
            let kind = match m.kind {
                MouseEventKind::Press => "press",
                MouseEventKind::Release => "release",
                _ => "motion",
            };
            format!("mouse {kind} {button} {} {}", m.col, m.row)
        }
        OuterInput::Paste(t) => format!("paste {t}"),
        OuterInput::Focus(on) => format!("focus {on}"),
        OuterInput::Unknown => "unknown".to_owned(),
    }
}

/// Decodes what is typed, one mark an event, until the key `z`.
fn child_input() {
    let restorer = match term::Restorer::raw() {
        Ok(r) => r,
        Err(e) => return mark("raw-failed", &e.to_string()),
    };
    restorer.enter(&OuterCaps {
        bracketed_paste: true,
        focus_events: true,
        ..OuterCaps::default()
    });
    let keys = typed();
    let mut decoder = InputDecoder::default();
    let mut n = 0;
    mark("ready", "1");
    let end = Instant::now() + STEP;
    'all: while Instant::now() < end {
        let now = Instant::now();
        let mut events = match keys.recv_timeout(Duration::from_millis(20)) {
            Ok(b) => decoder.feed(&b, now),
            Err(_) => Vec::new(),
        };
        events.extend(decoder.timeout(Instant::now()));
        for e in &events {
            mark(&format!("event{n}"), &short(e));
            n += 1;
            if matches!(e, OuterInput::Key(k) if k.key == Key::Char('z')) {
                break 'all;
            }
        }
    }
    // The pseudoconsole paints at its own pace; leaving the alternate
    // screen at once would take the last marks along.
    std::thread::sleep(Duration::from_millis(500));
    restorer.restore(&[]);
    mark("events", &n.to_string());
}

/// The start-up probe as the client runs it, then a moment more for
/// answers that come late.
fn child_probe() {
    let restorer = match term::Restorer::raw() {
        Ok(r) => r,
        Err(e) => return mark("raw-failed", &e.to_string()),
    };
    let answers = typed();
    let started = Instant::now();
    let mut probe = Probe::with_context(started, ProbeContext::default());
    restorer.write(&probe.request_bytes());
    let caps = loop {
        let left = probe.deadline().saturating_duration_since(Instant::now());
        let state = match answers.recv_timeout(left) {
            Ok(b) => probe.feed(&b, Instant::now()),
            Err(_) => probe.poll(Instant::now()),
        };
        if let ProbeState::Done(c) = state {
            break c;
        }
    };
    let took = started.elapsed();
    let mut decoder = InputDecoder::default();
    let mut late = decoder.feed(&probe.take_unconsumed(), Instant::now());
    let end = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end {
        if let Ok(b) = answers.recv_timeout(Duration::from_millis(20)) {
            late.extend(decoder.feed(&b, Instant::now()));
        }
        late.extend(decoder.timeout(Instant::now()));
    }
    let taken = late
        .iter()
        .filter(|e| !matches!(e, OuterInput::Unknown))
        .count();
    restorer.restore(&[]);
    mark("probe-took", &took.as_millis().to_string());
    mark(
        "probe-caps",
        &format!(
            "colours {:?} paste {} focus {} mouse {}",
            caps.color, caps.bracketed_paste, caps.focus_events, caps.sgr_mouse
        ),
    );
    mark(
        "probe-more",
        &format!(
            "sync {} keyboard {} pictures {} cell {}x{}",
            caps.sync_output,
            caps.kitty_keyboard,
            caps.kitty_graphics,
            caps.cell_px.0,
            caps.cell_px.1
        ),
    );
    for (i, e) in late.iter().take(4).enumerate() {
        mark(&format!("probe-late{i}"), &short(e));
    }
    mark("probe-taken", &taken.to_string());
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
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

/// The child in a pseudoconsole, and what it printed so far.
struct Inside {
    pty: Option<(
        crabitty_pty::PtyWriter,
        crabitty_pty::PtyControl,
        crabitty_pty::Child,
    )>,
    output: Receiver<Vec<u8>>,
    seen: Vec<u8>,
}

impl Inside {
    fn start(role: &str) -> Self {
        let exe = std::env::current_exe().expect("own path");
        let pty = crabitty_pty::spawn(&crabitty_pty::SpawnOptions {
            command: crabitty_pty::Command {
                program: exe.into_os_string(),
                args: child_args(),
                inherit_env: true,
                env: vec![(ROLE.into(), Some(role.into()))],
                ..crabitty_pty::Command::default()
            },
            size: crabitty_pty::WinSize {
                cols: 80,
                rows: 24,
                ..crabitty_pty::WinSize::default()
            },
            conpty: crabitty_pty::ConptySource::Auto,
        })
        .expect("a pseudoconsole");
        let (tx, output) = mpsc::channel();
        let mut reader = pty.reader;
        let _ = std::thread::Builder::new()
            .name("pty-output".into())
            .spawn(move || {
                let mut buf = vec![0u8; 16 << 10];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                        return;
                    }
                }
            });
        Self {
            pty: Some((pty.writer, pty.control, pty.child)),
            output,
            seen: Vec::new(),
        }
    }

    /// The value of the first `MARK:<name>:<value>;`, waiting for it.
    fn value(&mut self, name: &str) -> Option<String> {
        let key = format!("MARK:{name}:");
        let end = Instant::now() + STEP;
        loop {
            let text = plain(&self.seen);
            if let Some(i) = text.find(&key) {
                let rest = &text[i + key.len()..];
                if let Some(j) = rest.find(';') {
                    return Some(rest[..j].to_owned());
                }
            }
            let left = end.saturating_duration_since(Instant::now());
            match self.output.recv_timeout(left) {
                Ok(b) => self.seen.extend_from_slice(&b),
                Err(_) => {
                    eprintln!(
                        "OBSERVED: no {key} within {STEP:?}; the pseudoconsole showed: {:?}",
                        plain(&self.seen)
                    );
                    return None;
                }
            }
        }
    }

    fn writer(&mut self) -> &mut crabitty_pty::PtyWriter {
        &mut self.pty.as_mut().expect("running").0
    }

    fn control(&self) -> &crabitty_pty::PtyControl {
        &self.pty.as_ref().expect("running").1
    }

    /// Waits for the child to end (bounded), then lets the pseudoconsole
    /// go.
    fn finish(mut self) -> Option<i32> {
        let (_writer, control, mut child) = self.pty.take()?;
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::spawn(move || {
            let _ = tx.send(child.wait().ok().and_then(|s| s.code));
        });
        let code = rx.recv_timeout(STEP).ok().flatten();
        if code.is_none() {
            control.terminate();
        }
        code
    }
}

/// Broken, the client inside a console would see keys only after Enter
/// and echoed (no raw mode), would never learn of a new size (so it would
/// draw for the old one), or would leave the console changed after a
/// detach (the shell would then read keys as escape sequences).
#[test]
fn raw_mode_keys_resize_and_restore_inside_a_pseudoconsole() {
    let mut inside = Inside::start("raw");
    let before = inside.value("before");
    eprintln!("OBSERVED: modes before raw mode: {before:?}");
    let raw = inside.value("raw");
    eprintln!("OBSERVED: modes in raw mode: {raw:?}");
    let raw = raw.unwrap_or_else(|| panic!("raw mode: {:?}", inside.value("raw-failed")));
    assert!(raw.starts_with("vt=1/line=0/"), "{raw}");
    assert!(inside.value("waiting-key").is_some());
    inside
        .writer()
        .write_all(b"q")
        .expect("type into the pseudoconsole");
    let _ = inside.writer().flush();
    let key = inside.value("key");
    eprintln!("OBSERVED: the key q reached the client as {key:?}");
    assert_eq!(key.as_deref(), Some("71"));
    assert!(inside.value("waiting-resize").is_some());
    inside
        .control()
        .resize(crabitty_pty::WinSize {
            cols: 100,
            rows: 30,
            ..crabitty_pty::WinSize::default()
        })
        .expect("resize the pseudoconsole");
    let resized = inside.value("resized");
    eprintln!("OBSERVED: after a resize to 100x30 the client read {resized:?}");
    let restored = inside.value("restored");
    eprintln!("OBSERVED: modes after the restore: {restored:?}");
    let code = inside.finish();
    eprintln!("OBSERVED: the child ended with {code:?}");
    assert_eq!(resized.as_deref(), Some("100x30"));
    assert!(
        restored.as_deref().is_some_and(|r| r.starts_with("1/")),
        "{restored:?}"
    );
}

/// Broken, a client killed while in raw mode (Task Manager, `taskkill`,
/// a crash) would leave the console in raw mode for the shell after it.
#[test]
fn the_guardian_restores_the_console_after_the_client_is_killed() {
    let mut inside = Inside::start("guard");
    let before = inside.value("guard-before");
    let victim_raw = inside.value("victim-raw");
    eprintln!("OBSERVED: guardian modes {before:?}; client in raw mode {victim_raw:?}");
    let pid = inside
        .value("victim")
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or_else(|| {
            panic!(
                "the client did not start: {:?}",
                inside.value("victim-failed")
            )
        });
    let kill = std::process::Command::new("taskkill.exe")
        .args(["/F", "/PID", &pid.to_string()])
        .output()
        .expect("taskkill");
    eprintln!(
        "OBSERVED: taskkill of the client: {} {}",
        kill.status,
        String::from_utf8_lossy(&kill.stdout).trim()
    );
    let status = inside.value("guard-status");
    let restored = inside.value("guard-restored");
    eprintln!("OBSERVED: guardian saw {status:?}; modes afterwards {restored:?}");
    let code = inside.finish();
    eprintln!("OBSERVED: the guardian ended with {code:?}");
    assert!(
        status.as_deref().is_some_and(|s| s.starts_with("1/")),
        "taskkill ends a process with status 1: {status:?}"
    );
    assert!(
        restored.as_deref().is_some_and(|r| r.starts_with("1/")),
        "{restored:?}"
    );
}

/// Broken, a press with the pointer, a paste or the terminal losing the
/// focus would do nothing in a console, or worse, the letters of its
/// sequence would be typed into the pane.
#[test]
fn pointer_paste_and_focus_inside_a_pseudoconsole() {
    let mut inside = Inside::start("input");
    let ready = inside.value("ready");
    assert!(ready.is_some(), "{:?}", inside.value("raw-failed"));
    for sent in [
        "\x1b[<0;5;3M",
        "\x1b[<0;5;3m",
        "\x1b[200~two words\x1b[201~",
        "\x1b[O",
        "\x1b[I",
        "\x1b[A",
        "z",
    ] {
        inside
            .writer()
            .write_all(sent.as_bytes())
            .expect("type into the pseudoconsole");
        let _ = inside.writer().flush();
        std::thread::sleep(Duration::from_millis(200));
    }
    let n: usize = inside
        .value("events")
        .and_then(|n| n.parse().ok())
        .expect("the client counted its events");
    let events: Vec<String> = (0..n)
        .filter_map(|i| inside.value(&format!("event{i}")))
        .collect();
    eprintln!("OBSERVED: the client decoded {events:#?}");
    let code = inside.finish();
    eprintln!("OBSERVED: the child ended with {code:?}");
    let missing: Vec<&str> = [
        "mouse press left 4 2",
        "mouse release left 4 2",
        "paste two words",
        "focus false",
        "focus true",
        "key Named(Up)",
        "key Char('z')",
    ]
    .into_iter()
    .filter(|want| !events.iter().any(|e| e == want))
    .collect();
    let typed: Vec<&String> = events
        .iter()
        .filter(|e| e.starts_with("key Char(") && *e != "key Char('z')")
        .collect();
    assert!(typed.is_empty(), "sequences came as typed keys: {typed:?}");
    assert!(missing.is_empty(), "did not arrive: {missing:?}");
}

/// Broken, the client and the Repositories screen would wait half a second
/// at every start on Windows (no answer to the last question), or an
/// answer would be taken for keys the person typed.
#[test]
fn the_probe_is_answered_inside_a_pseudoconsole() {
    let mut inside = Inside::start("probe");
    let taken = inside.value("probe-taken");
    let took = inside.value("probe-took");
    eprintln!("OBSERVED: the probe ended after {took:?} ms");
    eprintln!("OBSERVED: it found {:?}", inside.value("probe-caps"));
    eprintln!("OBSERVED: it found {:?}", inside.value("probe-more"));
    eprintln!(
        "OBSERVED: all the outer terminal was asked and shown: {:?}",
        String::from_utf8_lossy(&inside.seen)
    );
    let code = inside.finish();
    eprintln!("OBSERVED: the child ended with {code:?}");
    assert_eq!(taken.as_deref(), Some("0"), "answers taken for input");
    let took: u64 = took.and_then(|t| t.parse().ok()).expect("a time");
    assert!(took < 500, "nobody answered: the probe ran into its limit");
}
