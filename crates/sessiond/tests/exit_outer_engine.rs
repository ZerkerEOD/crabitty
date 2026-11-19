//! Exit test 1 through the in-terminal client, compared in an outer
//! engine (spec 23.5 item 1, 23.3): the real daemon (`TestDaemon` on its
//! private socket) and the session executable's `client attach` running on
//! a private pseudoterminal whose other end is a vt-core engine (a core
//! `Pane`) acting as the outer terminal (`xterm-256color`, the engine's
//! own answers to the client's probe). After every step the outer
//! engine's grid must show exactly the daemon pane's active screen in the
//! pane area (each cell's text and style: colours, attributes, underline)
//! and the session's name in the status line; with two panes, both panes
//! and the one-cell divider between them.
//!
//! Not covered here: the 16-colour and truecolor capability sets and Kitty
//! graphics (the compositor's own tests, `crates/tui/tests`, run all three
//! against an outer engine); the alternate screen of a pane.
//!
//! Needs the session executable (`cargo build --workspace --bins`), else it
//! skips with a `skipping:` line.

#![cfg(unix)]

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::{Pane, PaneOptions};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
use crabitty_session_proto::msg::ClientKind;
use crabitty_sessiond::testing::{TestDaemon, TestOptions, built_binary};
use crabitty_vt_core::Terminal;
use support::{Client, NoWake, T, corpus_lines};

const COLS: u16 = 80;
const ROWS: u16 = 24;

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn private(p: &Path) {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .expect("private directory");
}

/// The outer terminal running `client attach -t NAME` in a cleared
/// environment that names only the test daemon's socket and private
/// directories.
fn outer(td: &TestDaemon, exe: &Path, name: &str) -> Pane {
    let home = td.root.join("outer-home");
    let run = td.root.join("outer-run");
    private(&home);
    private(&run);
    let env: Vec<(String, String)> = vec![
        ("HOME".into(), home.display().to_string()),
        (
            "XDG_CONFIG_HOME".into(),
            home.join("config").display().to_string(),
        ),
        (
            "XDG_STATE_HOME".into(),
            home.join("state").display().to_string(),
        ),
        (
            "XDG_DATA_HOME".into(),
            home.join("data").display().to_string(),
        ),
        (
            "XDG_CACHE_HOME".into(),
            home.join("cache").display().to_string(),
        ),
        ("XDG_RUNTIME_DIR".into(), run.display().to_string()),
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("TERM".into(), "xterm-256color".into()),
        ("LANG".into(), "C.UTF-8".into()),
        (
            format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX),
            td.socket.display().to_string(),
        ),
    ];
    let mut line = String::from("exec env -i");
    for (k, v) in env {
        line.push(' ');
        line.push_str(&quote(&format!("{k}={v}")));
    }
    line.push(' ');
    line.push_str(&quote(&exe.display().to_string()));
    line.push_str(" client attach -t ");
    line.push_str(&quote(name));
    let mut shell = crabitty_config::model::Shell {
        program: Some("/bin/sh".into()),
        args: vec!["-c".into(), line],
        ..crabitty_config::model::Shell::default()
    };
    shell.term = Some("xterm-256color".into());
    let mut command =
        crabitty_core::env::child_command(&shell, &crabitty_core::LaunchOptions::default(), &[]);
    command.cwd = Some(home);
    let mut opts = PaneOptions {
        command,
        size: Default::default(),
        engine: crabitty_vt_core::Config::default(),
    };
    opts.size.cols = COLS;
    opts.size.rows = ROWS;
    Pane::spawn_local(opts, Arc::new(NoWake)).expect("spawn the client on a pty")
}

/// Text and style of one cell (the cluster; a space for an empty cell or
/// a spacer).
type CellView = (String, String);

fn cells(t: &Terminal, row: u16, cols: std::ops::Range<u16>) -> Vec<CellView> {
    let Some(r) = t.grid().active_row(row) else {
        return Vec::new();
    };
    cols.filter_map(|c| r.cell(c))
        .map(|c| {
            // A cell never written and one the client cleared or wrote a
            // space into look the same: compare them as a space.
            let t = c.text();
            let t = if t.is_empty() { " ".to_owned() } else { t };
            (t, format!("{:?}", c.style()))
        })
        .collect()
}

fn row_text(t: &Terminal, row: u16) -> String {
    t.grid()
        .active_row(row)
        .map(|r| r.text())
        .unwrap_or_default()
}

/// Waits until the outer engine shows daemon pane `w` at `(col, row)`
/// (its whole active screen, cell by cell).
fn assert_composite(td: &TestDaemon, o: &Pane, w: PaneId, at: (u16, u16), what: &str) {
    let until = Instant::now() + T;
    loop {
        let (want, size) = {
            let h = td.handle().panes().get(w).expect("the daemon's pane");
            let p = h.pane();
            let t = p.lock();
            let s = t.size();
            let rows: Vec<Vec<CellView>> = (0..s.rows).map(|r| cells(&t, r, 0..s.cols)).collect();
            (rows, s)
        };
        let got: Vec<Vec<CellView>> = {
            let t = o.lock();
            (0..size.rows)
                .map(|r| cells(&t, at.1 + r, at.0..at.0 + size.cols))
                .collect()
        };
        if got == want {
            return;
        }
        if Instant::now() >= until {
            let r = got.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(0);
            let (g, w2) = (
                got.get(r).cloned().unwrap_or_default(),
                want.get(r).cloned().unwrap_or_default(),
            );
            let c = g.iter().zip(&w2).position(|(a, b)| a != b);
            let t = o.lock();
            let screen: Vec<String> = (0..ROWS).map(|i| row_text(&t, i)).collect();
            panic!(
                "{what}: the outer engine differs from pane {w:?} at its row {r}, column {c:?} \
                 (cells {} outer, {} pane)\nouter: {:?}\npane:  {:?}\nouter screen:\n{}",
                g.len(),
                w2.len(),
                c.and_then(|c| g.get(c)),
                c.and_then(|c| w2.get(c)),
                screen.join("\n")
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_outer(o: &Pane, what: &str, f: impl Fn(&Terminal) -> bool) {
    let until = Instant::now() + T;
    loop {
        if f(&o.lock()) {
            return;
        }
        if Instant::now() >= until {
            let t = o.lock();
            let screen: Vec<String> = (0..ROWS).map(|i| row_text(&t, i)).collect();
            panic!("{what}: not within {T:?}\n{}", screen.join("\n"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn session_exe() -> Option<PathBuf> {
    built_binary(crabitty_brand::SESSION_BINARY_NAME)
}

#[test]
fn the_in_terminal_client_shows_the_daemon_panes_exactly() {
    const NAME: &str = "exit_outer_engine (in-terminal client, outer-engine comparison)";
    let Some(exe) = session_exe() else {
        return support::skip(
            NAME,
            "the session executable is not built (`cargo build --workspace --bins` first)",
        );
    };
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .expect("daemon");
    // The session is created by a library client, which then leaves.
    let c = Client::attach(&td, ClientKind::Gui, "outer", true, COLS, ROWS - 1, |_| {});
    let p1 = *td.scripts().started().last().expect("a pane");
    td.scripts().output(p1, &corpus_lines(0, 40));
    drop(c);

    let o = outer(&td, &exe, "outer");
    wait_outer(&o, "the status line names the session", |t| {
        row_text(t, ROWS - 1).contains("outer")
    });
    assert_composite(&td, &o, p1, (0, 0), "after the attach");

    // More output, then a cursor move and attributes mid-screen.
    td.scripts().output(p1, &corpus_lines(40, 5));
    td.scripts().output(
        p1,
        b"\x1b[3;5H\x1b[1;3;4;38;5;202;48;2;10;20;30mstyled\x1b[m",
    );
    assert_composite(&td, &o, p1, (0, 0), "after more output");

    // A split by another client: two panes side by side and a one-cell
    // divider between them, each pane exact in its own area.
    let mut c = Client::attach(&td, ClientKind::Gui, "outer", false, COLS, ROWS - 1, |_| {});
    let o1 = c.core_of(p1);
    let r = c.intent(Intent::Split {
        pane: PaneId(o1.0),
        axis: Axis::Horizontal,
        launch: Launch::default(),
    });
    assert!(matches!(r, IntentOutcome::Applied { .. }), "{r:?}");
    let p2 = *td.scripts().started().last().expect("the second pane");
    drop(c);
    td.scripts()
        .output(p2, b"\x1b[32mright pane\x1b[m\r\nsecond line\r\n");
    let left = td.handle().panes().get(p1).expect("pane 1").size();
    wait_outer(&o, "two panes", |t| {
        t.grid()
            .active_row(0)
            .and_then(|r| r.cell(left.0))
            .is_some_and(|c| c.text() == "│")
    });
    assert_composite(&td, &o, p1, (0, 0), "the left pane after the split");
    assert_composite(
        &td,
        &o,
        p2,
        (left.0 + 1, 0),
        "the right pane after the split",
    );
    drop(o);
}
