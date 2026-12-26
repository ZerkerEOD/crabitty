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
//!
//! The process's input has one reader for as long as the process lives
//! ([`SharedInput`]): after the session picker the client runs again, and a
//! reader left behind by the first run would take the first keys of the
//! second. A run that ends gives back what it did not use.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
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

/// How long keys typed before the session's first pane is here are kept for
/// it; after that they go where keys without a pane go.
const HOLD_KEYS: Duration = Duration::from_secs(1);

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

/// What the one reader has read and nobody took yet.
#[derive(Default)]
struct Pending {
    bytes: VecDeque<u8>,
    closed: bool,
    /// Whose turn it is to read: only the newest turn is given anything.
    turn: u64,
}

/// One reader for an input that several runs use one after the other.
#[derive(Clone)]
struct SharedInput(Arc<(Mutex<Pending>, Condvar)>);

/// The reader of the process's terminal, once there is one.
static PROCESS_INPUT: Mutex<Option<SharedInput>> = Mutex::new(None);

impl SharedInput {
    /// Starts the reader over `input`.
    fn over(mut input: Box<dyn Read + Send>) -> std::io::Result<Self> {
        let shared = Self(Arc::default());
        let to = shared.clone();
        std::thread::Builder::new()
            .name("terminal-input".into())
            .spawn(move || {
                let mut buf = vec![0u8; 16 << 10];
                loop {
                    let n = input.read(&mut buf).unwrap_or(0);
                    let mut p = lock(&to.0.0);
                    if n == 0 {
                        p.closed = true;
                    } else {
                        p.bytes.extend(&buf[..n]);
                    }
                    drop(p);
                    to.0.1.notify_all();
                    if n == 0 {
                        return;
                    }
                }
            })?;
        Ok(shared)
    }

    /// The reader of the process's terminal, started at the first call.
    fn of_process() -> std::io::Result<Self> {
        let mut one = lock(&PROCESS_INPUT);
        if let Some(i) = &*one {
            return Ok(i.clone());
        }
        let i = Self::over(super::term::input())?;
        *one = Some(i.clone());
        Ok(i)
    }

    /// The input for one run; every earlier turn is over.
    fn turn(&self) -> Turn {
        let mut p = lock(&self.0.0);
        p.turn += 1;
        let turn = p.turn;
        drop(p);
        self.0.1.notify_all();
        Turn {
            input: self.clone(),
            turn,
        }
    }
}

/// One run's use of a [`SharedInput`]: reads end (as at the end of the
/// input) when the turn is over, and take nothing after that.
#[derive(Clone)]
struct Turn {
    input: SharedInput,
    turn: u64,
}

impl Turn {
    /// Ends the turn: a read that waits ends without a byte.
    fn end(&self) {
        let mut p = lock(&self.input.0.0);
        if p.turn == self.turn {
            p.turn += 1;
        }
        drop(p);
        self.input.0.1.notify_all();
    }

    /// Puts back what was read and not used, for whoever reads next.
    fn give_back(&self, bytes: Vec<u8>) {
        let mut p = lock(&self.input.0.0);
        for b in bytes.into_iter().rev() {
            p.bytes.push_front(b);
        }
        drop(p);
        self.input.0.1.notify_all();
    }
}

impl Read for Turn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut p = lock(&self.input.0.0);
        loop {
            if p.turn != self.turn || buf.is_empty() {
                return Ok(0);
            }
            if !p.bytes.is_empty() {
                let n = buf.len().min(p.bytes.len());
                for (slot, b) in buf.iter_mut().zip(p.bytes.drain(..n)) {
                    *slot = b;
                }
                return Ok(n);
            }
            if p.closed {
                return Ok(0);
            }
            p = self
                .input
                .0
                .1
                .wait(p)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    let turn = match SharedInput::of_process() {
        Ok(i) => i.turn(),
        Err(e) => {
            restorer.restore(&[]);
            return Exit::Failed(format!("cannot read the terminal: {e}"));
        }
    };
    run_turn(
        Io {
            restorer,
            size: Box::new(super::term::size),
            on_resize: Box::new(super::term::on_resize),
            input: Box::new(turn.clone()),
        },
        opts,
        connect,
        Some(&turn),
    )
}

/// [`run`] on any terminal. The input is this run's own: its reader ends
/// when the input does.
#[must_use]
pub fn run_on(io: Io, opts: RunOptions, connect: Connect) -> Exit {
    run_turn(io, opts, connect, None)
}

/// [`run_on`] whose input is `turn` of an input that a later run uses too:
/// at the end the turn is over, and what it read and did not use goes back.
fn run_turn(io: Io, opts: RunOptions, connect: Connect, turn: Option<&Turn>) -> Exit {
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
    let reader = {
        let tx = tx.clone();
        std::thread::Builder::new()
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
            })
    };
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
        unread: Vec::new(),
    };
    let unwatched = matches!(watcher, Some(None));
    let exit = lp.main(size.as_ref(), opts, unwatched, connect, tx);
    drop(watcher);
    if let Some(turn) = turn {
        // The reader hands over what it holds and ends; only then is it
        // known what is left.
        turn.end();
        if let Ok(r) = reader {
            let _ = r.join();
        }
        let mut left = std::mem::take(&mut lp.unread);
        for ev in lp.deferred.drain(..).chain(lp.rx.try_iter()) {
            if let Ev::Input(b) = ev {
                left.extend_from_slice(&b);
            }
        }
        turn.give_back(left);
    }
    exit
}

/// How much of `b` to decode before looking whether the client ended: up to
/// and including the first byte that may end an Enter key (a carriage
/// return, or the last byte of its longer forms, `CSI ... u` and `SS3 M`).
/// Only Enter ends a run that another one follows; what comes after it is
/// for that one.
fn up_to_enter(b: &[u8]) -> usize {
    b.iter()
        .position(|c| matches!(c, b'\r' | b'u' | b'M'))
        .map_or(b.len(), |i| i + 1)
}

struct Loop {
    rx: Receiver<Ev>,
    waker: Arc<LoopWaker>,
    restorer: Restorer,
    /// Events read while a pre-screen prompt waited for keys.
    deferred: VecDeque<Ev>,
    /// Bytes read and not used when the client ended.
    unread: Vec<u8>,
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
        // Keys typed before there is a pane to take them wait for it.
        let mut held = Some(typeahead);
        let hold_until = now + HOLD_KEYS;
        app.poll_link(now);
        let mut out = Vec::new();
        app.render(now, &mut out);
        self.restorer.write(&out);
        let mut last_frame = now;
        let mut dirty = false;
        loop {
            let now = Instant::now();
            if (app.ready_for_keys() || now >= hold_until)
                && let Some(b) = held.take().filter(|b| !b.is_empty())
            {
                self.typed(&mut app, &mut decoder, &b, now);
                dirty = true;
            }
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
            if held.as_ref().is_some_and(|b| !b.is_empty()) {
                deadline = Some(deadline.map_or(hold_until, |x| x.min(hold_until)));
            }
            let mut resized = false;
            let ev = self.next(deadline);
            let now = Instant::now();
            match ev {
                Some(Ev::Input(b)) => {
                    match &mut held {
                        Some(h) => h.extend_from_slice(&b),
                        None => self.typed(&mut app, &mut decoder, &b, now),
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
        self.unread.extend(held.into_iter().flatten());
        let exit = app.exit().cloned().unwrap_or(Exit::Detached);
        app.shutdown();
        self.finish(Some(&mut app), exit)
    }

    /// Gives the client what was typed, up to the key that ends it; the rest
    /// is kept as not used.
    fn typed(&mut self, app: &mut App, decoder: &mut InputDecoder, b: &[u8], now: Instant) {
        let mut rest = b;
        while !rest.is_empty() && app.exit().is_none() {
            let (first, later) = rest.split_at(up_to_enter(rest));
            for e in decoder.feed(first, now) {
                app.input(e, now);
            }
            rest = later;
        }
        self.unread.extend_from_slice(rest);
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

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::thread::JoinHandle;

    use crabitty_core::layout::PaneId;

    use super::super::fake::{self, PaneHandle, Script};
    use super::super::link::Update;
    use super::*;

    const WAIT: Duration = Duration::from_secs(30);

    /// The terminal's side of the input: what is sent is read, in the
    /// pieces it was sent in.
    struct Typed(Receiver<Vec<u8>>);
    impl Read for Typed {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Ok(b) = self.0.recv() else { return Ok(0) };
            buf[..b.len()].copy_from_slice(&b);
            Ok(b.len())
        }
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn until(what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + WAIT;
        while !f() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// One run of the client over a turn of `input`, attached to a scripted
    /// session with one pane.
    struct Client {
        run: JoinHandle<Exit>,
        script: Arc<Mutex<Script>>,
        pane: PaneHandle,
        out: Sink,
        waker: Arc<Mutex<Option<Arc<dyn Waker>>>>,
    }

    impl Client {
        fn start(input: &SharedInput, late: bool) -> Self {
            let turn = input.turn();
            let out = Sink::default();
            let (link, script) = fake::link();
            let (p, pane) = fake::pane(80, 23);
            let updates = vec![
                Update::Size { cols: 80, rows: 23 },
                Update::PaneAdded {
                    pane: PaneId(1),
                    handle: p,
                },
                fake::layout("work", vec![fake::tab(1, 1)], 0),
            ];
            let waker: Arc<Mutex<Option<Arc<dyn Waker>>>> = Arc::default();
            let connect: Connect = {
                let (script, kept) = (script.clone(), waker.clone());
                Box::new(move |_, w| {
                    *lock(&kept) = Some(w.clone());
                    let push = move || {
                        for u in updates {
                            lock(&script).push(u);
                        }
                        w.wake();
                    };
                    if late {
                        // As a real session: attached first, its layout
                        // after that.
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(100));
                            push();
                        });
                    } else {
                        push();
                    }
                    Ok(link)
                })
            };
            let io = Io {
                restorer: Restorer::new(Box::new(out.clone()), None),
                size: Box::new(|| Some((80, 24))),
                on_resize: Box::new(|_| {}),
                input: Box::new(turn.clone()),
            };
            let run = std::thread::spawn(move || {
                run_turn(io, RunOptions::default(), connect, Some(&turn))
            });
            Self {
                run,
                script,
                pane,
                out,
                waker,
            }
        }

        fn written(&self) -> Vec<u8> {
            lock(&self.pane.written).clone()
        }

        fn shows(&self, text: &str) {
            until(text, || {
                String::from_utf8_lossy(&lock(&self.out.0)).contains(text)
            });
        }
    }

    /// Broken, this shows the first keys typed after the session picker
    /// switched going to nobody (the reader of the first run took them),
    /// going to the session that was left, or typed twice.
    #[test]
    fn no_key_is_lost_or_doubled_when_the_picker_switches() {
        let (tx, rx) = mpsc::channel();
        let input = SharedInput::over(Box::new(Typed(rx))).expect("a reader");
        let send = |b: &[u8]| tx.send(b.to_vec()).expect("the reader runs");
        let first = Client::start(&input, false);
        // The answer that ends the probe.
        send(b"\x1b[?62c");
        send(b"one");
        until("the first pane's keys", || first.written() == b"one");
        send(b"\x02s");
        until("the question for sessions", || {
            lock(&first.script).lists == 1
        });
        lock(&first.script).push(Update::Sessions(vec!["work".into(), "play".into()]));
        let waker = lock(&first.waker).clone().expect("connected");
        waker.wake();
        first.shows("session (");
        // In one piece with Enter, right behind it, and after the end.
        send(b"play\rtw");
        send(b"o ");
        let pane = first.pane.clone();
        assert_eq!(first.run.join().expect("run"), Exit::Switch("play".into()));
        send(b"thr");
        let second = Client::start(&input, true);
        send(b"\x1b[?62c");
        send(b"ee");
        until("the second pane's keys", || {
            second.written().len() >= b"two three".len()
        });
        assert_eq!(second.written(), b"two three");
        assert_eq!(*lock(&pane.written), b"one", "nothing more for the first");
        // The terminal closes: the second run hears of it.
        drop(tx);
        assert!(matches!(second.run.join().expect("run"), Exit::Failed(_)));
    }

    /// Broken, this shows a run that ended still taking bytes, or bytes
    /// given back coming out in another order.
    #[test]
    fn a_turn_that_is_over_reads_nothing() {
        let (tx, rx) = mpsc::channel();
        let input = SharedInput::over(Box::new(Typed(rx))).expect("a reader");
        let mut old = input.turn();
        let waiting = {
            let mut old = old.clone();
            std::thread::spawn(move || old.read(&mut [0u8; 8]).expect("read"))
        };
        let mut new = input.turn();
        assert_eq!(waiting.join().expect("the old reader"), 0);
        tx.send(b"cd".to_vec()).expect("send");
        let mut buf = [0u8; 8];
        assert_eq!(new.read(&mut buf).expect("read"), 2);
        assert_eq!(&buf[..2], b"cd");
        new.give_back(b"cd".to_vec());
        new.give_back(b"ab".to_vec());
        assert_eq!(old.read(&mut buf).expect("read"), 0);
        let n = new.read(&mut buf).expect("read");
        assert_eq!(&buf[..n], b"abcd");
        new.end();
        assert_eq!(new.read(&mut buf).expect("read"), 0);
    }

    /// Broken, this shows an Enter in one of its longer forms taking the
    /// keys behind it along.
    #[test]
    fn enter_is_found_in_every_form() {
        assert_eq!(up_to_enter(b"ab\rcd"), 3);
        assert_eq!(up_to_enter(b"\x1b[13ux"), 5);
        assert_eq!(up_to_enter(b"\x1bOMx"), 3);
        assert_eq!(up_to_enter(b"abc"), 3);
    }
}
