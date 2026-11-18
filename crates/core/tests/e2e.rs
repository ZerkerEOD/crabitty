//! Pane end-to-end, headless (renderer spec section 13.4): a real PTY, the
//! pane's threads, vt-core, the renderer and the soft backend, no window.
//!
//! Programs that are not installed are skipped with a visible message
//! (`SKIP:` on standard error), so CI images without them still pass.
//! Image goldens are kept only for content that is deterministic (our own
//! `printf`); vim, htop and btop get structural checks on engine state.

#![cfg(unix)]

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_core::render::{Image, Renderer, SoftBackend};
use hermitty_core::{InputEvent, KeyInput, LaunchOptions, Pane, PaneOptions, TerminalWindow};
use hermitty_pty::WinSize;
use hermitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};
use hermitty_vt_core::{Screen, Size};
use support::{RecordingHost, TestWaker, config, fonts, surface_for};

fn which(prog: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_string_lossy()
        .split(':')
        .map(|d| PathBuf::from(d).join(prog))
        .find(|p| p.is_file())
}

macro_rules! require {
    ($prog:expr) => {
        if which($prog).is_none() {
            eprintln!("SKIP: {} is not installed", $prog);
            return;
        }
    };
}

struct Live {
    window: TerminalWindow,
    waker: Arc<TestWaker>,
    host: RecordingHost,
    backend: SoftBackend,
    img: Image,
    seen: u64,
    last_render: Instant,
}

impl Live {
    fn spawn(argv: &[&str], cols: u16, rows: u16, cfg: hermitty_config::Config) -> Self {
        let launch = LaunchOptions {
            command: argv.iter().map(Into::into).collect(),
            ..LaunchOptions::default()
        };
        let size = Size::new(cols, rows);
        let opts = PaneOptions {
            command: hermitty_core::env::child_command(&cfg.shell, &launch, &[]),
            size: WinSize {
                cols,
                rows,
                pixel_width: 0,
                pixel_height: 0,
            },
            engine: hermitty_core::apply::engine_config(&cfg, size),
        };
        let waker = Arc::new(TestWaker::default());
        let pane = Pane::spawn_local(opts, waker.clone()).expect("spawn");
        let renderer = Renderer::new(
            fonts(),
            hermitty_core::apply::render_options(&cfg),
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
            last_render: Instant::now() - Duration::from_secs(1),
        }
    }

    /// Waits for one wake (or `timeout`), handles it, and renders at most
    /// every 16 ms like a display would.
    fn pump(&mut self, timeout: Duration) -> bool {
        let n = self.waker.wait_past(self.seen, timeout);
        let woke = n > self.seen;
        self.seen = n;
        self.window.on_wake(&mut self.host, Instant::now());
        if self.last_render.elapsed() >= Duration::from_millis(16) || !woke {
            self.render();
        }
        woke
    }

    fn render(&mut self) {
        self.window
            .render(&mut self.backend, &mut self.img, Instant::now())
            .expect("soft render");
        self.last_render = Instant::now();
    }

    fn until(&mut self, timeout: Duration, mut cond: impl FnMut(&Self) -> bool) -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if cond(self) {
                return true;
            }
            self.pump(Duration::from_millis(20));
        }
        cond(self)
    }

    /// Waits until no output arrived for `quiet`.
    fn quiesce(&mut self, quiet: Duration, max: Duration) {
        let end = Instant::now() + max;
        while Instant::now() < end {
            if !self.pump(quiet) {
                break;
            }
        }
        self.render();
    }

    fn key(&mut self, key: Key, mods: Modifiers, text: &str) {
        for kind in [KeyEventKind::Press, KeyEventKind::Release] {
            self.window.handle_input(
                &mut self.host,
                InputEvent::Key(KeyInput {
                    event: KeyEvent {
                        key,
                        mods,
                        kind,
                        shifted: None,
                        base_layout: None,
                        text: text.into(),
                    },
                    physical: None,
                }),
            );
        }
    }

    fn type_str(&mut self, s: &str) {
        for c in s.chars() {
            match c {
                '\r' | '\n' => self.key(Key::Named(NamedKey::Enter), Modifiers::NONE, ""),
                '\u{1b}' => self.key(Key::Named(NamedKey::Escape), Modifiers::NONE, ""),
                c => {
                    let lower = c.to_lowercase().next().unwrap_or(c);
                    let mods = if c.is_uppercase() {
                        Modifiers::SHIFT
                    } else {
                        Modifiers::NONE
                    };
                    self.key(Key::Char(lower), mods, &c.to_string());
                }
            }
        }
    }

    fn rows(&self) -> Vec<String> {
        let t = self.window.pane().lock();
        let n = t.size().rows;
        (0..n)
            .map(|r| {
                t.grid()
                    .active_row(r)
                    .map(|x| x.text().trim_end().to_owned())
                    .unwrap_or_default()
            })
            .collect()
    }

    fn screen(&self) -> Screen {
        self.window.pane().lock().active_screen()
    }

    fn resize_to(&mut self, cols: u16, rows: u16) {
        let cfg = self.window.config().clone();
        let s = surface_for(Size::new(cols, rows), &cfg);
        self.window.surface_changed(&mut self.host, s);
    }

    fn dump(&self) -> String {
        self.rows().join("\n")
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.window.shutdown();
    }
}

fn quiet_config() -> hermitty_config::Config {
    let mut c = config();
    c.shell.env.insert("PS1".into(), "e2e$ ".into());
    c.shell.env.insert("ENV".into(), String::new());
    c
}

#[test]
fn shell_prompt_echo_and_exit_status() {
    require!("sh");
    let mut l = Live::spawn(&["sh", "-i"], 80, 24, quiet_config());
    assert!(
        l.until(Duration::from_secs(10), |l| l
            .rows()
            .iter()
            .any(|r| r.contains("e2e$"))),
        "no prompt:\n{}",
        l.dump()
    );
    l.type_str("echo hel''lo\r");
    assert!(
        l.until(Duration::from_secs(10), |l| l
            .rows()
            .iter()
            .any(|r| r == "hello")),
        "no echo:\n{}",
        l.dump()
    );
    // The typed command line is echoed back by the TTY.
    assert!(l.rows().iter().any(|r| r.ends_with("echo hel''lo")));
    l.type_str("exit 7\r");
    assert!(
        l.until(Duration::from_secs(10), |l| l.host.closed.is_some()),
        "exit not reported"
    );
    assert_eq!(
        l.host.closed,
        Some(Some(hermitty_pty::ExitStatus {
            code: Some(7),
            signal: None
        }))
    );
}

#[test]
fn environment_reaches_the_child() {
    require!("sh");
    let mut l = Live::spawn(
        &[
            "sh",
            "-c",
            "printf '%s|%s|%s|%s\\n' \"$TERM\" \"$COLORTERM\" \"$TERM_PROGRAM\" \"${LINES-unset}\"; sleep 5",
        ],
        80,
        24,
        quiet_config(),
    );
    let want = format!(
        "xterm-256color|truecolor|{}|unset",
        hermitty_brand::BINARY_NAME
    );
    assert!(
        l.until(Duration::from_secs(10), |l| l.rows().contains(&want)),
        "{}",
        l.dump()
    );
}

#[test]
fn resize_propagates_to_the_child() {
    require!("sh");
    require!("stty");
    let mut l = Live::spawn(&["sh", "-i"], 80, 24, quiet_config());
    assert!(l.until(Duration::from_secs(10), |l| {
        l.rows().iter().any(|r| r.contains("e2e$"))
    }));
    l.resize_to(100, 30);
    l.type_str("stty size\r");
    assert!(
        l.until(Duration::from_secs(10), |l| l
            .rows()
            .iter()
            .any(|r| r == "30 100")),
        "{}",
        l.dump()
    );
    assert_eq!(l.window.pane().lock().size(), Size::new(100, 30));
}

#[test]
fn deterministic_output_matches_image_golden() {
    require!("sh");
    let script = "printf '\\033[1mBold\\033[0m \\033[31mred\\033[0m \\033[4munder\\033[0m e\\314\\201 ->\\n\\342\\224\\214\\342\\224\\200\\342\\224\\200\\342\\224\\220\\n\\342\\224\\202  \\342\\224\\202\\n\\342\\224\\224\\342\\224\\200\\342\\224\\200\\342\\224\\230\\n'; exec sleep 10";
    let mut l = Live::spawn(&["sh", "-c", script], 24, 6, quiet_config());
    assert!(l.until(Duration::from_secs(10), |l| l.rows()[3].starts_with('└')));
    l.quiesce(Duration::from_millis(200), Duration::from_secs(5));
    assert_eq!(l.rows()[0], "Bold red under e\u{301} ->");
    assert_eq!(l.rows()[1], "┌──┐");
    support::check_golden("e2e_printf", &l.img);
}

/// Waits for a TUI to settle: on the alternate screen, with content.
fn settle_tui(l: &mut Live, name: &str) {
    assert!(
        l.until(Duration::from_secs(15), |l| l.screen() == Screen::Alternate
            && l.rows().iter().filter(|r| !r.is_empty()).count() > 3),
        "{name} did not draw:\n{}",
        l.dump()
    );
    l.quiesce(Duration::from_millis(400), Duration::from_secs(5));
}

fn wait_exit(l: &mut Live, name: &str) {
    assert!(
        l.until(Duration::from_secs(15), |l| l.host.closed.is_some()),
        "{name} did not exit:\n{}",
        l.dump()
    );
    assert_eq!(
        l.screen(),
        Screen::Primary,
        "{name} left the alternate screen"
    );
    let status = l.host.closed.unwrap().unwrap();
    assert!(status.success(), "{name}: {status:?}");
}

#[test]
fn vim_starts_draws_and_quits() {
    require!("vim");
    let mut l = Live::spawn(
        &["vim", "-u", "NONE", "-i", "NONE", "-N"],
        80,
        24,
        quiet_config(),
    );
    settle_tui(&mut l, "vim");
    let rows = l.rows();
    // Empty buffer: tildes down the left edge.
    assert!(
        rows[1..20].iter().all(|r| r.starts_with('~')),
        "{}",
        l.dump()
    );
    l.type_str("ihello vim\u{1b}");
    assert!(l.until(Duration::from_secs(5), |l| l.rows()[0] == "hello vim"));
    // Resize while running: vim redraws at the new size.
    l.resize_to(90, 30);
    assert!(
        l.until(Duration::from_secs(5), |l| {
            let r = l.rows();
            r.len() == 30 && r[0] == "hello vim" && r[28].starts_with('~')
        }),
        "{}",
        l.dump()
    );
    l.type_str(":q!\r");
    wait_exit(&mut l, "vim");
}

#[test]
fn htop_starts_draws_resizes_and_quits() {
    require!("htop");
    let mut l = Live::spawn(&["htop"], 80, 24, quiet_config());
    settle_tui(&mut l, "htop");
    // The function-key bar on the last row.
    let last = l.rows()[23].clone();
    assert!(last.contains("F1") && last.contains("F10"), "{}", l.dump());
    l.resize_to(100, 30);
    assert!(
        l.until(Duration::from_secs(10), |l| {
            let r = l.rows();
            r.len() == 30 && r[29].contains("F10")
        }),
        "{}",
        l.dump()
    );
    l.type_str("q");
    wait_exit(&mut l, "htop");
}

#[test]
fn btop_starts_draws_boxes_and_quits() {
    require!("btop");
    let home = std::env::temp_dir().join(format!("core-e2e-btop-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&home);
    let mut cfg = quiet_config();
    // btop writes its config under $HOME/.config; keep it out of the user's.
    cfg.shell
        .env
        .insert("HOME".into(), home.display().to_string());
    cfg.shell
        .env
        .insert("XDG_CONFIG_HOME".into(), home.display().to_string());
    let mut l = Live::spawn(&["btop"], 100, 30, cfg);
    settle_tui(&mut l, "btop");
    let rows = l.rows();
    // Box corners and continuous horizontal borders.
    let boxes = rows
        .iter()
        .filter(|r| r.contains('┌') || r.contains('╭'))
        .count();
    assert!(boxes >= 1, "no box tops:\n{}", l.dump());
    assert!(
        rows.iter().any(|r| r.contains("──────────")),
        "no continuous border:\n{}",
        l.dump()
    );
    l.type_str("q");
    wait_exit(&mut l, "btop");
    let _ = std::fs::remove_dir_all(&home);
}

/// A flood keeps the UI responsive and loses nothing: `seq` prints every
/// number; the end of scrollback must hold the last 5000 numbers in order,
/// and the UI thread's lock wait stays short throughout.
#[test]
fn flood_stays_responsive_and_loses_nothing() {
    require!("seq");
    // Debug builds parse far slower than release; 200k lines (~1.3 MB) is
    // enough to keep the IO thread saturated for the whole test.
    let n: u64 = std::env::var("CORE_FLOOD_LINES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200_000);
    let script = format!("seq 1 {n}; printf 'FLOOD-END\\n'; exec sleep 30");
    let mut l = Live::spawn(&["sh", "-c", &script], 80, 24, quiet_config());
    let start = Instant::now();
    let mut worst_lock = Duration::ZERO;
    let mut worst_frame = Duration::ZERO;
    let mut frames = 0u32;
    loop {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "flood did not finish"
        );
        l.waker.wait_past(l.seen, Duration::from_millis(16));
        l.seen = l.waker.count();
        l.window.on_wake(&mut l.host, Instant::now());
        // Input while flooding: the write never blocks.
        let t = Instant::now();
        l.window.pane().write(b"".to_vec());
        let lock_t = Instant::now();
        let done = {
            let g = l.window.pane().lock();
            worst_lock = worst_lock.max(lock_t.elapsed());
            (0..g.size().rows).any(|r| {
                g.grid()
                    .active_row(r)
                    .is_some_and(|x| x.text().starts_with("FLOOD-END"))
            })
        };
        let f = Instant::now();
        l.render();
        worst_frame = worst_frame.max(f.elapsed());
        frames += 1;
        assert!(t.elapsed() < Duration::from_secs(1));
        if done {
            break;
        }
    }
    let elapsed = start.elapsed();
    // Check the tail of scrollback plus the screen: consecutive numbers
    // ending at n.
    let t = l.window.pane().lock();
    let g = t.grid();
    let mut lines: Vec<String> = (0..g.history_len())
        .filter_map(|i| g.history_row(i).map(|r| r.text().trim_end().to_owned()))
        .collect();
    lines.extend(
        (0..t.size().rows).filter_map(|r| g.active_row(r).map(|x| x.text().trim_end().to_owned())),
    );
    let end = lines
        .iter()
        .position(|s| s == "FLOOD-END")
        .expect("end marker");
    let tail = &lines[end.saturating_sub(5000)..end];
    for (i, s) in tail.iter().enumerate() {
        let want = n - (tail.len() - i) as u64 + 1;
        assert_eq!(s, &want.to_string(), "line {i} of the tail");
    }
    drop(t);
    eprintln!(
        "flood: {n} lines in {elapsed:?}, {frames} frames, worst UI lock wait {worst_lock:?}, worst frame {worst_frame:?}"
    );
    // Debug build on a loaded machine: generous bounds; the point is that
    // the UI thread is never starved for long.
    assert!(
        worst_lock < Duration::from_millis(250),
        "lock wait {worst_lock:?}"
    );
}
