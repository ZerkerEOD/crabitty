//! The event loop on the process's terminal (spec 9.1, 9.2, 7.2).
//!
//! 1. Raw mode, then the capability probe on the primary screen (one
//!    write; DA1 or 500 ms ends it).
//! 2. Connecting runs on its own thread; askpass prompts that arrive
//!    meanwhile are asked here, on the primary screen, line by line (echo
//!    off for secrets). Ctrl+C cancels.
//! 3. The alternate screen: outer input, link updates and prompts in, frames
//!    out (at most 60 per second; an unchanged frame writes nothing).
//! 4. Every exit restores the terminal ([`Restorer`]).

use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::Waker;
use crabitty_vt_core::input::{Key, KeyEventKind, Modifiers};

use super::Exit;
use super::link::ClientLink;
use super::prompt::{AskKind, AskTicket, EditOutcome, LineEdit, PromptBroker, prompt_channel};
use super::state::{App, AppConfig};
use super::term::{ResizeHook, Restorer};
use crate::caps::CapsOverrides;
use crate::input::{InputDecoder, OuterInput};
use crate::probe::{Probe, ProbeContext, ProbeState};

/// Shortest time between two frames (60 per second).
pub const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// Connects; runs on its own thread. The broker asks the user (askpass);
/// the waker wakes the event loop when the link has updates.
pub type Connect =
    Box<dyn FnOnce(PromptBroker, Arc<dyn Waker>) -> Result<Box<dyn ClientLink>, String> + Send>;

/// How the client runs.
#[derive(Debug, Default)]
pub struct RunOptions {
    /// The loaded configuration (defaults when none).
    pub config: crabitty_config::Config,
    /// The config files `config` came from: watched while the client
    /// runs, and a change applied at once ([`App::reload`]). `None`: the
    /// settings stay as they are.
    pub watch: Option<crabitty_config::Sources>,
    /// A line shown before attaching (the nesting warning).
    pub warning: Option<String>,
    /// This process is a guardian's child: watch the guardian
    /// ([`super::term::watch_guardian`]).
    pub guarded: bool,
}

/// `[client.caps]` as probe overrides.
#[must_use]
pub fn caps_overrides(c: &crabitty_config::remote::ClientCaps) -> CapsOverrides {
    let mut o = CapsOverrides::default();
    for (name, cap) in [
        ("truecolor", c.truecolor.forced()),
        ("kitty_keyboard", c.kitty_keyboard.forced()),
        ("kitty_graphics", c.kitty_graphics.forced()),
        ("hyperlinks", c.hyperlinks.forced()),
        ("osc52", c.osc52.forced()),
    ] {
        let _ = o.set(name, cap);
    }
    o
}

/// What the loop waits for.
enum Ev {
    Input(Vec<u8>),
    InputClosed,
    Wake,
    /// The outer terminal changed size (`SIGWINCH`; on Windows a size
    /// record of the console).
    Resized,
    Connected(Result<Box<dyn ClientLink>, String>),
    /// The config files changed.
    Config(crabitty_config::ReloadEvent),
}

/// What the status line says when the config file cannot be watched.
pub const CONFIG_NOT_WATCHED: &str = "The terminal client cannot watch your config file; \
     changes to it apply when you attach again.";

/// Where the client stands with the config files before the screen is
/// entered: the settings to start with, and what to say about them then.
struct BeforeScreen {
    config: crabitty_config::Config,
    /// The last change could not be read (its first problem).
    refused: Option<Option<crabitty_config::Diagnostic>>,
    /// The files are not watched.
    unwatched: bool,
}

impl BeforeScreen {
    /// Takes a change that came before the screen was entered.
    fn take(&mut self, ev: crabitty_config::ReloadEvent) {
        match ev {
            crabitty_config::ReloadEvent::Applied { config, .. } => {
                self.config = *config;
                self.refused = None;
            }
            crabitty_config::ReloadEvent::Rejected { diagnostics } => {
                self.refused = Some(first_problem(&diagnostics));
            }
        }
    }
}

/// The first error of a rejected load (errors come first), else its first
/// diagnostic.
fn first_problem(d: &[crabitty_config::Diagnostic]) -> Option<crabitty_config::Diagnostic> {
    d.iter()
        .find(|d| d.severity == crabitty_config::Severity::Error)
        .or_else(|| d.first())
        .cloned()
}

/// Watches `sources` from `current`; each change reaches the loop as
/// [`Ev::Config`]. `None` when the watcher cannot start.
fn watch(
    sources: crabitty_config::Sources,
    current: crabitty_config::Config,
    tx: Sender<Ev>,
) -> Option<crabitty_config::Watcher> {
    crabitty_config::Watcher::spawn(
        sources,
        current,
        Box::new(move |ev| {
            let _ = tx.send(Ev::Config(ev));
        }),
    )
    .ok()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct LoopWaker {
    tx: Mutex<Sender<Ev>>,
    pending: AtomicBool,
}

impl Waker for LoopWaker {
    fn wake(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = lock(&self.tx).send(Ev::Wake);
        }
    }
}

/// The outer terminal as the loop uses it.
pub struct Io {
    /// Writes and restores.
    pub restorer: Restorer,
    /// Reads the outer size.
    pub size: Box<dyn Fn() -> Option<(u16, u16)> + Send>,
    /// Registers what to call when the outer size changes (the loop then
    /// reads it again); no polling (spec 9.8).
    pub on_resize: Box<dyn FnOnce(ResizeHook) + Send>,
    /// The bytes the outer terminal sends.
    pub input: Box<dyn Read + Send>,
}

/// Runs the client on the process's terminal: raw mode, probe, connect,
/// the alternate screen, and the restore.
#[must_use]
pub fn run(opts: RunOptions, connect: Connect) -> Exit {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Exit::Failed(
            "the terminal client needs a terminal on standard input and output".into(),
        );
    }
    let restorer = match Restorer::raw() {
        Ok(r) => r,
        Err(e) => return Exit::Failed(format!("cannot set up the terminal: {e}")),
    };
    if opts.guarded {
        super::term::watch_guardian();
    }
    run_on(
        Io {
            restorer,
            size: Box::new(super::term::size),
            on_resize: Box::new(super::term::on_resize),
            input: super::term::input(),
        },
        opts,
        connect,
    )
}

/// [`run`] on any terminal.
#[must_use]
pub fn run_on(io: Io, opts: RunOptions, connect: Connect) -> Exit {
    let (tx, rx) = mpsc::channel();
    let Io {
        restorer,
        size,
        on_resize,
        mut input,
    } = io;
    {
        let tx = Mutex::new(tx.clone());
        on_resize(Box::new(move || {
            let _ = lock(&tx).send(Ev::Resized);
        }));
    }
    {
        let tx = tx.clone();
        let _ = std::thread::Builder::new()
            .name("outer-input".into())
            .spawn(move || {
                let mut buf = vec![0u8; 16 << 10];
                loop {
                    match input.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(Ev::InputClosed);
                            return;
                        }
                        Ok(n) => {
                            if tx.send(Ev::Input(buf[..n].to_vec())).is_err() {
                                return;
                            }
                        }
                    }
                }
            });
    }
    let waker = Arc::new(LoopWaker {
        tx: Mutex::new(tx.clone()),
        pending: AtomicBool::new(false),
    });
    // Started before the probe, so that no change made while the client
    // connects is missed; dropped (and stopped) when the client ends.
    let watcher = opts
        .watch
        .clone()
        .map(|w| watch(w, opts.config.clone(), tx.clone()));
    let mut lp = Loop {
        rx,
        waker,
        restorer,
        deferred: VecDeque::new(),
    };
    let unwatched = matches!(watcher, Some(None));
    let exit = lp.main(size.as_ref(), opts, unwatched, connect, tx);
    drop(watcher);
    exit
}

struct Loop {
    rx: Receiver<Ev>,
    waker: Arc<LoopWaker>,
    restorer: Restorer,
    /// Events read while a pre-screen prompt waited for keys.
    deferred: VecDeque<Ev>,
}

impl Loop {
    fn next(&mut self, deadline: Option<Instant>) -> Option<Ev> {
        if let Some(e) = self.deferred.pop_front() {
            return Some(e);
        }
        let ev = match deadline {
            None => self.rx.recv().ok(),
            Some(d) => match self
                .rx
                .recv_timeout(d.saturating_duration_since(Instant::now()))
            {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Ev::InputClosed),
            },
        };
        if matches!(ev, Some(Ev::Wake)) {
            self.waker.pending.store(false, Ordering::Release);
        }
        ev
    }

    fn main(
        &mut self,
        size_of: &dyn Fn() -> Option<(u16, u16)>,
        opts: RunOptions,
        unwatched: bool,
        connect: Connect,
        tx: Sender<Ev>,
    ) -> Exit {
        let mut settings = BeforeScreen {
            config: opts.config,
            refused: None,
            unwatched,
        };
        // 1. The probe. `[client.caps]` is applied to what it found when
        // the screen is entered, and again whenever the config file
        // changes.
        let mut probe = Probe::with_context(Instant::now(), ProbeContext::from_env());
        self.restorer.write(&probe.request_bytes());
        let detected = loop {
            let ev = self.next(Some(probe.deadline()));
            let state = match ev {
                Some(Ev::Input(b)) => probe.feed(&b, Instant::now()),
                Some(Ev::InputClosed) => {
                    return self.finish(None, Exit::Failed("the terminal closed".into()));
                }
                Some(e) => {
                    self.deferred.push_back(e);
                    probe.poll(Instant::now())
                }
                None => probe.poll(Instant::now()),
            };
            if let ProbeState::Done(c) = state {
                break c;
            }
        };
        let mut typeahead = probe.take_unconsumed();
        // 2. Connect, asking askpass prompts on the primary screen.
        let (broker, queue) = prompt_channel(self.waker.clone());
        if let Some(w) = &opts.warning {
            self.restorer.write(format!("{w}\r\n").as_bytes());
        }
        {
            let waker: Arc<dyn Waker> = self.waker.clone();
            let _ = std::thread::Builder::new()
                .name("connect".into())
                .spawn(move || {
                    let r = connect(broker, waker);
                    let _ = tx.send(Ev::Connected(r));
                });
        }
        let link = loop {
            match self.next(None) {
                Some(Ev::Wake) => {
                    while let Some(t) = queue.take() {
                        if let Some(exit) = self.ask_on_primary(t) {
                            return self.finish(None, exit);
                        }
                    }
                }
                Some(Ev::Input(b)) => {
                    // Ctrl+C or Ctrl+D while connecting cancels.
                    if b.iter().any(|&c| c == 0x03 || c == 0x04) {
                        return self.finish(None, Exit::Failed("cancelled".into()));
                    }
                    typeahead.extend_from_slice(&b);
                }
                // The size is read when the screen is entered.
                Some(Ev::Resized) => {}
                Some(Ev::Config(c)) => settings.take(c),
                Some(Ev::Connected(Ok(link))) => break link,
                Some(Ev::Connected(Err(e))) => return self.finish(None, Exit::Failed(e)),
                Some(Ev::InputClosed) | None => {
                    return self.finish(None, Exit::Failed("the terminal closed".into()));
                }
            }
        };
        // 3. The alternate screen.
        let mut caps = detected.clone();
        caps_overrides(&settings.config.client.caps).apply(&mut caps);
        let (cfg, warnings) = AppConfig::from_config(&settings.config, &caps);
        let size = size_of().unwrap_or((80, 24));
        let now = Instant::now();
        let mut app = App::new(cfg, link, caps.clone(), size, now);
        app.set_detected_caps(detected);
        app.set_waker(self.waker.clone());
        if let Some(w) = warnings.first() {
            app.notice(w, now);
        }
        if let Some(first) = &settings.refused {
            app.config_refused(first.as_ref(), now);
        } else if settings.unwatched {
            app.notice(CONFIG_NOT_WATCHED, now);
        }
        self.restorer.enter(&caps);
        let mut decoder = InputDecoder::default();
        for e in decoder.feed(&typeahead, now) {
            app.input(e, now);
        }
        app.poll_link(now);
        let mut out = Vec::new();
        app.render(now, &mut out);
        self.restorer.write(&out);
        let mut last_frame = now;
        let mut dirty = false;
        loop {
            if app.exit().is_some() {
                break;
            }
            let mut deadline = None::<Instant>;
            for d in [decoder.deadline(), app.deadline()].into_iter().flatten() {
                deadline = Some(deadline.map_or(d, |x| x.min(d)));
            }
            if dirty {
                let f = last_frame + FRAME_INTERVAL;
                deadline = Some(deadline.map_or(f, |x| x.min(f)));
            }
            let mut resized = false;
            let ev = self.next(deadline);
            let now = Instant::now();
            match ev {
                Some(Ev::Input(b)) => {
                    for e in decoder.feed(&b, now) {
                        app.input(e, now);
                    }
                    dirty = true;
                }
                Some(Ev::Wake) => {
                    app.poll_link(now);
                    while let Some(t) = queue.take() {
                        app.ask(t);
                    }
                    dirty = true;
                }
                Some(Ev::InputClosed) => {
                    app.shutdown();
                    return self.finish(Some(&mut app), Exit::Failed("the terminal closed".into()));
                }
                Some(Ev::Resized) => resized = true,
                Some(Ev::Connected(_)) => {}
                Some(Ev::Config(c)) => {
                    self.reload(&mut app, c, now);
                    dirty = true;
                }
                None => {
                    for e in decoder.timeout(now) {
                        app.input(e, now);
                        dirty = true;
                    }
                    if app.deadline().is_some_and(|d| d <= now) {
                        dirty = true;
                    }
                }
            }
            if (app.take_redraw_request() || resized)
                && let Some((c, r)) = size_of()
                && (c, r) != app.size()
            {
                app.resize(c, r);
                dirty = true;
            }
            if dirty && now >= last_frame + FRAME_INTERVAL && app.exit().is_none() {
                let mut out = Vec::new();
                app.render(now, &mut out);
                self.restorer.write(&out);
                last_frame = now;
                dirty = false;
            }
        }
        let exit = app.exit().cloned().unwrap_or(Exit::Detached);
        app.shutdown();
        self.finish(Some(&mut app), exit)
    }

    /// Applies a change of the config files: the client's settings, and
    /// the outer terminal's modes when a forced capability changed them. A
    /// change that cannot be read keeps everything and says so.
    fn reload(&mut self, app: &mut App, ev: crabitty_config::ReloadEvent, now: Instant) {
        match ev {
            crabitty_config::ReloadEvent::Applied { config, .. } => {
                let (done, warnings) = app.reload(&config, now);
                if let Some((old, new)) = &done.caps {
                    self.restorer.change_modes(old, new);
                }
                if let Some(w) = warnings.first() {
                    app.notice(w, now);
                }
            }
            crabitty_config::ReloadEvent::Rejected { diagnostics } => {
                app.config_refused(first_problem(&diagnostics).as_ref(), now);
            }
        }
    }

    /// Restores the terminal (removing the client's images first).
    fn finish(&mut self, app: Option<&mut App>, exit: Exit) -> Exit {
        let mut out = Vec::new();
        if let Some(app) = app {
            app.cancel_prompts();
            app.release(&mut out);
        }
        self.restorer.restore(&out);
        exit
    }

    /// Asks an askpass prompt on the primary screen; `Some` when the
    /// terminal closed.
    fn ask_on_primary(&mut self, t: AskTicket) -> Option<Exit> {
        let r = &t.request;
        let secret = r.secret();
        let hint = match r.kind {
            AskKind::Text => "",
            AskKind::Confirm => " (y/n)",
            AskKind::Notice => " (Enter)",
        };
        self.restorer
            .write(format!("\r\nssh: {}{hint} ", r.shown()).as_bytes());
        let mut edit = LineEdit::new("", secret);
        let mut decoder = InputDecoder::default();
        loop {
            let deadline = decoder.deadline();
            let ev = match self
                .rx
                .recv_timeout(deadline.map_or(Duration::from_secs(3600), |d| {
                    d.saturating_duration_since(Instant::now())
                })) {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Ev::InputClosed),
            };
            let keys = match ev {
                Some(Ev::Input(b)) => decoder.feed(&b, Instant::now()),
                Some(Ev::InputClosed) => {
                    t.answer(None);
                    return Some(Exit::Failed("the terminal closed".into()));
                }
                Some(other) => {
                    self.deferred.push_back(other);
                    continue;
                }
                None => decoder.timeout(Instant::now()),
            };
            for k in keys {
                let ev = match k {
                    OuterInput::Key(ev) if ev.kind != KeyEventKind::Release => ev,
                    OuterInput::Paste(p) => {
                        edit.insert(&p);
                        if !secret {
                            self.restorer
                                .write(crate::encode::sanitize_text(&p, 4096).as_bytes());
                        }
                        continue;
                    }
                    _ => continue,
                };
                let answer = match r.kind {
                    AskKind::Notice => Some(Some(String::new())),
                    AskKind::Confirm => match (&ev.key, ev.text.as_str()) {
                        (_, "y" | "Y") => Some(Some(String::new())),
                        (_, "n" | "N") => Some(None),
                        (Key::Char('c'), _) if ev.mods.contains(Modifiers::CTRL) => Some(None),
                        _ => None,
                    },
                    AskKind::Text => {
                        let before = edit.text().chars().count();
                        match edit.key(&ev) {
                            EditOutcome::Editing => {
                                if !secret {
                                    let now_n = edit.text().chars().count();
                                    if now_n > before {
                                        let added: String =
                                            edit.text().chars().skip(before).collect();
                                        self.restorer.write(added.as_bytes());
                                    } else {
                                        for _ in now_n..before {
                                            self.restorer.write(b"\x08 \x08");
                                        }
                                    }
                                }
                                None
                            }
                            EditOutcome::Cancel => Some(None),
                            EditOutcome::Submit(s) => Some(Some(s)),
                        }
                    }
                };
                if let Some(a) = answer {
                    self.restorer.write(b"\r\n");
                    t.answer(a);
                    return None;
                }
            }
        }
    }
}
