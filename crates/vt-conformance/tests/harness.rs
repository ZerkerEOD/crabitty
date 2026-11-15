//! Tests of the PTY bridge, the esctest2 runner and the vttest replay.
//!
//! The bridge test needs only a Unix `/bin/sh` with `stty`, `dd` and `od`.
//! The suite tests skip (pass with a `SKIP:` line) when esctest2, vttest,
//! python3 or the oracle are not in the user cache, so `cargo test` stays
//! offline-safe. Full runs are commands, not tests (see the README).

use hermitty_vt_conformance::{EngineKind, esctest, externals, ghostty, pty, vttest};
use hermitty_vt_core::{CellState, CursorState, Engine, Mode, NullEngine, Screen, Size};

/// Answers DSR 5 (`CSI 5 n`) with `CSI 0 n` and nothing else, so the bridge's
/// reply path can be tested without the oracle.
struct StatusOnly {
    inner: NullEngine,
    pending: Vec<u8>,
    seen: Vec<u8>,
}

impl Engine for StatusOnly {
    fn name(&self) -> &str {
        "status-only"
    }
    fn reset(&mut self) {}
    fn resize(&mut self, size: Size) {
        self.inner.resize(size);
    }
    fn feed(&mut self, bytes: &[u8]) {
        self.seen.extend_from_slice(bytes);
        while let Some(i) = self.seen.windows(4).position(|w| w == b"\x1b[5n") {
            self.pending.extend_from_slice(b"\x1b[0n");
            self.seen.drain(..i + 4);
        }
    }
    fn at_ground(&self) -> bool {
        true
    }
    fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
    fn size(&self) -> Size {
        self.inner.size()
    }
    fn cursor(&self) -> CursorState {
        self.inner.cursor()
    }
    fn active_screen(&self) -> Screen {
        Screen::Primary
    }
    fn mode(&self, mode: Mode) -> Option<bool> {
        self.inner.mode(mode)
    }
    fn cell(&self, row: u16, col: u16) -> Option<CellState> {
        self.inner.cell(row, col)
    }
    fn row_wrapped(&self, row: u16) -> Option<bool> {
        self.inner.row_wrapped(row)
    }
}

#[test]
fn bridge_pumps_replies_back_to_the_program() {
    if !pty::SUPPORTED {
        eprintln!("SKIP: no PTY bridge on this platform");
        return;
    }
    let size = Size::new(40, 10);
    let mut engine = StatusOnly {
        inner: NullEngine::new(size),
        pending: Vec::new(),
        seen: Vec::new(),
    };
    // The program asks for a status report and prints the 4 reply bytes in
    // hex; it also prints the size it sees.
    let script = "stty raw -echo; printf '\\033[5n'; dd bs=1 count=4 2>/dev/null | od -An -tx1; \
                  stty sane; stty size";
    let prog = pty::Program::new("/bin/sh").arg("-c").arg(script);
    let mut bridge = pty::Bridge::spawn(&prog, size).unwrap();
    let w = bridge
        .run_until_exit(&mut engine, std::time::Duration::from_secs(10))
        .unwrap();
    assert_eq!(w, pty::Wait::Exited);
    let out = String::from_utf8_lossy(bridge.transcript()).into_owned();
    assert!(out.contains("1b 5b 30 6e"), "reply not delivered: {out:?}");
    assert!(out.contains("10 40"), "TIOCSWINSZ not applied: {out:?}");
}

#[test]
fn bridge_detects_idle_and_input() {
    if !pty::SUPPORTED {
        eprintln!("SKIP: no PTY bridge on this platform");
        return;
    }
    let size = Size::new(20, 5);
    let mut engine = NullEngine::new(size);
    let prog = pty::Program::new("/bin/sh")
        .arg("-c")
        .arg("printf 'ready\\n'; read -r line; printf 'got %s\\n' \"$line\"");
    let mut bridge = pty::Bridge::spawn(&prog, size).unwrap();
    let pace = pty::Pace::new(
        std::time::Duration::from_millis(200),
        std::time::Duration::from_secs(10),
    );
    assert_eq!(
        bridge.run_until_idle(&mut engine, pace).unwrap(),
        pty::Wait::Idle
    );
    bridge.send(b"abc\r");
    bridge
        .run_until_exit(&mut engine, std::time::Duration::from_secs(10))
        .unwrap();
    let out = String::from_utf8_lossy(bridge.transcript()).into_owned();
    assert!(out.contains("got abc"), "{out:?}");
}

/// ADR 0118: esctest2 (GPL-2.0) and vttest are never vendored. Fails if a
/// file that only those suites ship appears anywhere in the repository.
#[test]
fn external_suites_are_not_vendored() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let forbidden = [
        "esctest.py",
        "escutil.py",
        "esccmd.py",
        "escio.py",
        "vttest.h",
        "vttest.1",
        "esc.h",
    ];
    let mut stack = vec![root];
    let mut hits = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !matches!(
                    name.as_str(),
                    "target" | ".git" | ".claude" | "node_modules"
                ) {
                    stack.push(e.path());
                }
            } else if forbidden.contains(&name.as_str()) {
                hits.push(e.path());
            }
        }
    }
    assert!(
        hits.is_empty(),
        "external suite files in the tree: {hits:?}"
    );
}

fn esctest_ready() -> bool {
    match externals::esctest().unwrap() {
        externals::Located::Ready(_) => true,
        externals::Located::Absent(msg) => {
            eprintln!("SKIP: {msg}");
            false
        }
    }
}

#[test]
fn esctest_against_null_fails_fast() {
    if !pty::SUPPORTED || !esctest_ready() {
        return;
    }
    let opts = esctest::Options {
        include: Some("CUPTests".into()),
        reply_timeout: 0.1,
        ..esctest::Options::default()
    };
    let r = esctest::run(EngineKind::Null, &opts).unwrap().unwrap();
    assert!(!r.tests.is_empty());
    assert_eq!(r.count(esctest::Outcome::Pass), 0, "{}", r.summary_line());
    assert!(r.elapsed < std::time::Duration::from_secs(60));
}

#[test]
fn esctest_against_oracle_passes_cup() {
    if !pty::SUPPORTED || !esctest_ready() || !ghostty::ready_or_skip() {
        return;
    }
    let opts = esctest::Options {
        include: Some("CUPTests".into()),
        ..esctest::Options::default()
    };
    let r = esctest::run(EngineKind::Oracle, &opts).unwrap().unwrap();
    println!("{}", r.summary_line());
    assert!(r.count(esctest::Outcome::Pass) >= 5, "{}", r.summary_line());
    assert_eq!(
        r.summary.map(|s| s.0),
        Some(r.count(esctest::Outcome::Pass))
    );
}

#[test]
fn vttest_menu_1_matches_goldens_on_oracle() {
    if !pty::SUPPORTED || !ghostty::ready_or_skip() {
        return;
    }
    if let externals::Located::Absent(msg) = externals::vttest().unwrap() {
        eprintln!("SKIP: {msg}");
        return;
    }
    let dir = vttest::default_dir();
    let replay = vttest::replay(EngineKind::Oracle, &dir, &[1], false)
        .unwrap()
        .unwrap();
    assert_eq!(replay.menus.len(), 1);
    assert!(replay.menus[0].pauses.len() >= 5);
    let mism = vttest::check(&dir, &replay).unwrap();
    assert!(mism.is_empty(), "{mism:#?}");
}
