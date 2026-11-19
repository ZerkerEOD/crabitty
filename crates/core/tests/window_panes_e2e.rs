//! Several panes of one window on real PTYs, headless
//! (`docs/specs/daily-driver.md` sections 3 and 21): the window's own
//! spawner starts `sh` for splits and tabs, each pane keeps its own engine
//! and size, a new split starts in the focused pane's directory, and
//! closing a pane with a running program asks first (Linux: the PTY's
//! foreground process group).

#![cfg(unix)]

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::layout::PaneId;
use crabitty_core::render::{Image, Renderer, SoftBackend};
use crabitty_core::{LaunchOptions, Pane, PaneOptions, TerminalWindow};
use crabitty_pty::WinSize;
use crabitty_vt_core::Size;
use support::{RecordingHost, TestWaker, config, fonts, surface_for};

fn have_sh() -> bool {
    std::path::Path::new("/bin/sh").is_file()
}

struct Live {
    window: TerminalWindow,
    waker: Arc<TestWaker>,
    host: RecordingHost,
    backend: SoftBackend,
    img: Image,
    seen: u64,
}

impl Live {
    fn new(cols: u16, rows: u16) -> Self {
        let mut cfg = config();
        cfg.shell.program = Some("/bin/sh".into());
        cfg.shell.args = Vec::new();
        cfg.shell.login = false;
        // A predictable prompt.
        cfg.shell.env.insert("PS1".into(), "$ ".into());
        let size = Size::new(cols, rows);
        let opts = PaneOptions {
            command: crabitty_core::env::child_command(&cfg.shell, &LaunchOptions::default(), &[]),
            size: WinSize {
                cols,
                rows,
                pixel_width: 0,
                pixel_height: 0,
            },
            engine: crabitty_core::apply::engine_config(&cfg, size),
        };
        let waker = Arc::new(TestWaker::default());
        let pane = Pane::spawn_local(opts, waker.clone()).expect("spawn sh");
        let renderer = Renderer::new(
            fonts(),
            crabitty_core::apply::render_options(&cfg),
            surface_for(size, &cfg),
        );
        let mut window = TerminalWindow::new(cfg, pane, renderer);
        window.disable_discovery();
        // Sizes reach the PTY at once: these tests read them back.
        window.set_pty_resize_debounce(std::time::Duration::ZERO);
        Self {
            window,
            waker,
            host: RecordingHost::default(),
            backend: SoftBackend::new(),
            img: Image::new(1, 1),
            seen: 0,
        }
    }

    fn pump(&mut self) {
        self.seen = self.waker.wait_past(self.seen, Duration::from_millis(20));
        self.window.on_wake(&mut self.host, Instant::now());
        self.window
            .render(&mut self.backend, &mut self.img, Instant::now())
            .expect("soft render");
    }

    fn until(&mut self, what: &str, mut cond: impl FnMut(&Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if cond(self) {
                // The engine already shows it; let the window handle the
                // events of the same output too.
                self.window.on_wake(&mut self.host, Instant::now());
                return;
            }
            self.pump();
        }
        let screens: Vec<String> = self
            .window
            .pane_ids()
            .into_iter()
            .map(|p| format!("--- {p:?}\n{}", self.text(p)))
            .collect();
        assert!(
            cond(self),
            "timed out waiting for {what}:\n{}",
            screens.join("\n")
        );
    }

    fn act(&mut self, action: &str) {
        let a = ActionRef::parse(action).unwrap();
        self.window.perform(&mut self.host, &a).expect(action);
    }

    fn text(&self, pane: PaneId) -> String {
        let t = self.window.pane_by_id(pane).unwrap().lock();
        (0..t.size().rows)
            .filter_map(|r| {
                t.grid()
                    .active_row(r)
                    .map(|row| row.text().trim_end().to_owned())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn type_in(&self, pane: PaneId, s: &str) {
        self.window
            .pane_by_id(pane)
            .unwrap()
            .write(s.as_bytes().to_vec());
    }
}

#[test]
fn panes_on_real_ptys_keep_their_own_engines_and_sizes() {
    if !have_sh() {
        eprintln!("SKIP: /bin/sh is not installed");
        return;
    }
    let mut l = Live::new(80, 24);
    let first = l.window.focused_pane();
    l.type_in(first, "echo LEFT-$((40+2))\r");
    l.until("the first pane's output", |l| {
        l.text(first).contains("LEFT-42")
    });
    l.act("split_right");
    let second = l.window.focused_pane();
    assert_ne!(first, second);
    l.type_in(second, "echo RIGHT-$((40+3)); stty size\r");
    l.until("the second pane's output", |l| {
        l.text(second).contains("RIGHT-43") && l.text(second).contains("24 39")
    });
    assert!(!l.text(first).contains("RIGHT"), "outputs stay apart");
    // The first pane was resized to its half; the program sees it.
    l.type_in(first, "stty size\r");
    l.until("the first pane's new size", |l| {
        l.text(first).contains("24 39")
    });
    // A new tab gets the area below the strip.
    l.act("new_tab");
    let third = l.window.focused_pane();
    l.type_in(third, "stty size\r");
    l.until("the tab's size", |l| l.text(third).contains("22 80"));
    // Closing the shell closes its tab only.
    l.type_in(third, "exit\r");
    l.until("the tab to close", |l| l.window.tabs().len() == 1);
    assert!(l.host.closed.is_none());
    l.window.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn split_inherits_the_directory_and_close_asks_while_a_program_runs() {
    if !have_sh() {
        eprintln!("SKIP: /bin/sh is not installed");
        return;
    }
    let mut l = Live::new(80, 24);
    let first = l.window.focused_pane();
    // No OSC 7 from plain sh: the shell's own directory (/proc) is used.
    l.type_in(first, "cd / && echo READY-$((1+1))\r");
    l.until("cd", |l| l.text(first).contains("READY-2"));
    l.act("split_down");
    let second = l.window.focused_pane();
    l.type_in(second, "echo \"CWD=$(pwd)\"\r");
    l.until("the split's directory", |l| {
        l.text(second).contains("CWD=/\n") || l.text(second).ends_with("CWD=/")
    });
    // With OSC 7 from the shell, that directory wins.
    // A short path, so the echo fits one row of the narrow pane.
    let tmp = std::path::PathBuf::from("/usr").canonicalize().unwrap();
    l.type_in(
        second,
        &format!(
            "printf '\\033]7;file://localhost{}\\007'; echo OSC-$((3+4))\r",
            tmp.display()
        ),
    );
    l.until("osc 7", |l| l.text(second).contains("OSC-7"));
    assert_eq!(
        l.window
            .pane_working_directory(second)
            .map(|w| w.path.as_str()),
        Some("/usr"),
        "engine: {:?}",
        l.window
            .pane_by_id(second)
            .unwrap()
            .lock()
            .working_directory()
            .cloned()
    );
    l.act("split_right");
    let third = l.window.focused_pane();
    l.type_in(third, "echo \"CWD=$(pwd)\"\r");
    let want = format!("CWD={}", tmp.display());
    l.until("the inherited OSC 7 directory", |l| {
        l.text(third).contains(&want)
    });
    // A running program: closing asks (the recording host says no).
    l.type_in(third, "sleep 30\r");
    l.until("sleep in the foreground", |l| {
        l.window.pane_by_id(third).unwrap().program_running() == Some(true)
    });
    l.act("close_pane");
    assert_eq!(l.host.confirms.len(), 1, "asked");
    assert!(l.window.pane_by_id(third).is_some(), "kept");
    // Back at the prompt: closes at once.
    l.type_in(third, "\x03");
    l.until("the prompt", |l| {
        l.window.pane_by_id(third).unwrap().program_running() == Some(false)
    });
    l.act("close_pane");
    assert_eq!(l.host.confirms.len(), 1);
    assert!(l.window.pane_by_id(third).is_none());
    l.window.shutdown();
}
