//! Panes: one engine fed by one source (ADR 0112 `PaneSource`).
//!
//! Threads per local pane (renderer spec section 4.1, with the IO thread
//! split in two so reading and parsing overlap):
//! - **Reader thread**: blocking `read` of up to 256 KiB into one of
//!   [`READ_BUFFERS`] recycled buffers, handed to the parser thread through
//!   a bounded channel (when the parser falls behind the reader blocks, the
//!   kernel buffer fills and the child waits: memory stays bounded).
//! - **Parser thread** (the spec's IO thread): under the terminal lock
//!   `Terminal::advance` of one buffer, `take_replies`, `drain_events`;
//!   unlock; queue replies to the writer, push events to the pane channel,
//!   set the dirty flag and wake the UI thread if no wake is pending.
//!   Measured on the 64 MiB ASCII flood with `stty -opost`: reading and
//!   parsing in one thread reached about 66-72% of the PTY ceiling,
//!   overlapped they reach the ADR 0117 target (work package K report).
//! - **Writer thread**: drains a channel of byte buffers into the PTY.
//!   Keyboard input, pastes and engine replies all go through it, so the
//!   UI thread never blocks on a full PTY.
//! - **Waiter thread**: `Child::wait` (on Windows that closes the
//!   pseudoconsole, which is what lets the reader reach end of output),
//!   then waits up to [`EXIT_DRAIN`] for the reader to reach end of output,
//!   then posts [`PaneEvent::Exited`]. So "exited" really means no more
//!   output, except when a background process keeps the terminal open.
//!
//! Fairness: the IO thread holds the lock for at most one 64 KiB chunk.
//! When the UI thread is waiting for the lock ([`Pane::lock`]) the IO
//! thread yields after its chunk, so a flooding child cannot starve input
//! handling or rendering. Engine replies are dropped while more than
//! [`MAX_QUEUED_REPLY_BYTES`] of input is queued for a child that does not
//! read its input (a reply flood cannot grow memory without bound); user
//! input is never dropped.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use hermitty_pty::{Command, ExitStatus, PtyControl, WinSize};
use hermitty_vt_core::Terminal;
use hermitty_vt_core::config::EngineRole;

use crate::{CoreError, Waker};

/// Bytes read and parsed per lock (renderer spec section 4.2).
pub const READ_CHUNK: usize = 64 * 1024;

/// Read buffers in flight between the reader and the parser thread.
pub const READ_BUFFERS: usize = 4;

/// Size of one read. Larger than [`READ_CHUNK`] so a flood costs fewer
/// system calls; the parser still takes the lock for at most one
/// [`READ_CHUNK`] at a time.
pub const READ_BUFFER_BYTES: usize = 256 * 1024;

/// How long the waiter thread waits, after the child exited, for the rest
/// of its output before reporting the exit anyway.
pub const EXIT_DRAIN: Duration = Duration::from_secs(2);

/// Replies are dropped while more than this many bytes wait for the
/// child to read them.
pub const MAX_QUEUED_REPLY_BYTES: usize = 1 << 20;

/// Where a pane's bytes come from. Phase 2 implements the direct PTY;
/// Phase 5 adds the `sessiond` attach client. The renderer and the engine
/// never branch on which one they have (ADR 0112).
pub trait PaneSource: Send + Sync {
    /// Queues input bytes for the program. Never blocks.
    fn write(&self, bytes: Vec<u8>);
    /// Applies a new size.
    fn resize(&self, size: WinSize);
    /// Ends the program or detaches. Idempotent.
    fn terminate(&self);
    /// Whether this side answers device queries: `Owner` for a direct
    /// PTY, `Mirror` for an attached session whose daemon answers (ADR
    /// 0112: only the engine that owns the PTY answers).
    fn engine_role(&self) -> EngineRole;

    /// Whether the window decides this pane's grid size. `false` for a
    /// remote session pane: its daemon decides sizes, which arrive as
    /// `Resized` records, and the window never resizes its engine
    /// (remote-sessions spec 10.1; ADR 0112 amendment).
    fn owns_geometry(&self) -> bool {
        true
    }

    /// The process id of the pane's own program (the shell), when the
    /// source runs one locally. Phase 3 uses it for the close
    /// confirmation and the working-directory fallback.
    fn process_id(&self) -> Option<u32> {
        None
    }

    /// Whether a program other than the pane's own one runs in the
    /// foreground (daily-driver spec section 3.5); `None` when it cannot be
    /// told. The default asks the operating system about
    /// [`process_id`](Self::process_id): on Linux the terminal's
    /// foreground process group (`tpgid` in `/proc/<pid>/stat`, which is
    /// what `tcgetpgrp` on the master returns) differs from the shell's
    /// process group. On Windows the shell has a descendant process (a
    /// Toolhelp snapshot, `hermitty_pty::has_child_processes`). Elsewhere:
    /// `None`.
    fn program_running(&self) -> Option<bool> {
        self.process_id().and_then(proc_info::program_running)
    }

    /// The working directory of the pane's own program (Linux
    /// `/proc/<pid>/cwd`; our child only), for new tabs and splits when
    /// the shell sent no usable OSC 7 (spec section 3.6).
    fn process_cwd(&self) -> Option<std::path::PathBuf> {
        self.process_id().and_then(proc_info::cwd)
    }
}

/// Facts about our own child process, read without `unsafe` through the
/// Linux proc file system.
pub(crate) mod proc_info {
    use std::path::PathBuf;

    /// `Some(true)` when the terminal's foreground process group is not
    /// the process's own group.
    #[cfg(target_os = "linux")]
    pub fn program_running(pid: u32) -> Option<bool> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_stat(&stat)
    }

    /// Fields after the command name (which may contain spaces and
    /// parentheses): state, ppid, pgrp, session, tty_nr, tpgid (proc(5)).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn parse_stat(stat: &str) -> Option<bool> {
        let rest = &stat[stat.rfind(')')? + 1..];
        let f: Vec<&str> = rest.split_whitespace().collect();
        let pgrp: i64 = f.get(2)?.parse().ok()?;
        let tpgid: i64 = f.get(5)?.parse().ok()?;
        Some(tpgid > 0 && tpgid != pgrp)
    }

    /// Windows: the shell has a descendant process (a Toolhelp snapshot in
    /// the pty crate; type-checked here, verified on Windows CI).
    #[cfg(windows)]
    pub fn program_running(pid: u32) -> Option<bool> {
        hermitty_pty::has_child_processes(pid)
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    pub fn program_running(_pid: u32) -> Option<bool> {
        None
    }

    /// The command name (`/proc/<pgid>/comm`, at most 15 bytes) of the
    /// terminal's foreground process group leader, for plugins'
    /// `pane-info.foreground` (plugins spec 6.4). Program-controlled:
    /// untrusted.
    #[cfg(target_os = "linux")]
    pub fn foreground_name(pid: u32) -> Option<String> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        let tpgid: i64 = rest.split_whitespace().nth(5)?.parse().ok()?;
        let leader = if tpgid > 0 { tpgid } else { i64::from(pid) };
        let comm = std::fs::read_to_string(format!("/proc/{leader}/comm")).ok()?;
        let name: String = comm
            .trim_end()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        (!name.is_empty()).then_some(name)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn foreground_name(_pid: u32) -> Option<String> {
        None
    }

    #[cfg(target_os = "linux")]
    pub fn cwd(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    #[cfg(not(target_os = "linux"))]
    pub fn cwd(_pid: u32) -> Option<PathBuf> {
        None
    }
}

/// Something that happened to a pane, delivered to the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneEvent {
    /// An engine event (title, bell, OSC 52, notifications, size, mode
    /// changes), in order.
    Engine(hermitty_vt_core::Event),
    /// The program exited; no more output will arrive.
    Exited(Option<ExitStatus>),
    /// The source failed (read error, daemon gone).
    Failed(String),
}

/// How to start a local pane.
#[derive(Clone, Debug)]
pub struct PaneOptions {
    /// The program and its environment (see [`crate::env`]).
    pub command: Command,
    /// Initial size.
    pub size: WinSize,
    /// Engine configuration (limits, policies, identity from the brand
    /// crate, theme colours).
    pub engine: hermitty_vt_core::Config,
}

/// Flags shared between a pane's threads and the UI thread.
#[derive(Debug, Default)]
struct Shared {
    /// Output arrived since the UI thread last captured.
    dirty: AtomicBool,
    /// A wake was requested and `on_wake` has not run since.
    wake_pending: AtomicBool,
    /// Any output arrived at all.
    had_output: AtomicBool,
    /// The UI thread is waiting for the terminal lock.
    ui_waiting: AtomicUsize,
    /// Bytes queued for the writer.
    queued: AtomicUsize,
    /// The reader reached end of output.
    eof: Mutex<bool>,
    eof_cv: Condvar,
    /// Plugin output taps (lines, recording): one atomic load per chunk
    /// while nobody listens.
    tap: Arc<crate::tap::Tap>,
}

/// Feeds bytes from a source into a pane's engine: the IO path shared by
/// the local PTY's IO thread and any other [`PaneSource`] (Phase 5 attach
/// client, tests). Lives on the source's reader thread.
pub struct PaneInput {
    terminal: Arc<Mutex<Terminal>>,
    shared: Arc<Shared>,
    events: Sender<PaneEvent>,
    waker: Arc<dyn Waker>,
    replies: Box<dyn FnMut(Vec<u8>) + Send>,
    reply_buf: Vec<u8>,
    event_buf: Vec<hermitty_vt_core::Event>,
    seen_output: bool,
    /// Inline-image decode jobs (`crate::images`).
    images: crate::images::ImageGlue,
}

impl std::fmt::Debug for PaneInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneInput").finish_non_exhaustive()
    }
}

impl PaneInput {
    /// Parses `bytes` (callers pass at most [`READ_CHUNK`] at a time),
    /// forwards replies and events, and wakes the UI thread.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if !self.seen_output {
            self.seen_output = true;
            crate::trace::mark_once("first_pty_output");
        }
        for chunk in bytes.chunks(READ_CHUNK) {
            let tapped = self.shared.tap.active();
            if tapped {
                self.shared.tap.record(chunk);
            }
            let lines = {
                let mut t = lock(&self.terminal);
                t.advance(chunk);
                t.take_replies(&mut self.reply_buf);
                self.event_buf.extend(t.drain_events());
                self.images.after_advance(&mut t);
                if tapped {
                    self.shared.tap.collect(&t)
                } else {
                    (Vec::new(), 0)
                }
            };
            self.shared.tap.deliver(&lines);
            self.images.dispatch();
            // Set after parsing, so a frame that sees the flag shows output.
            self.shared.had_output.store(true, Ordering::Release);
            if !self.reply_buf.is_empty() {
                (self.replies)(std::mem::take(&mut self.reply_buf));
            }
            for e in self.event_buf.drain(..) {
                let _ = self.events.send(PaneEvent::Engine(e));
            }
            self.shared.dirty.store(true, Ordering::Release);
            self.wake();
            // Let a waiting UI thread take the lock first.
            let mut spins = 0;
            while self.shared.ui_waiting.load(Ordering::Acquire) > 0 && spins < 1000 {
                std::thread::yield_now();
                spins += 1;
            }
        }
    }

    /// Reports that the source ended: no more bytes will come.
    pub fn end_of_output(&mut self) {
        *lock(&self.shared.eof) = true;
        self.shared.eof_cv.notify_all();
    }

    /// Reports an event that is not from the engine (exit, failure).
    pub fn post(&mut self, event: PaneEvent) {
        let _ = self.events.send(event);
        self.wake();
    }

    fn wake(&self) {
        if !self.shared.wake_pending.swap(true, Ordering::AcqRel) {
            self.waker.wake();
        }
    }
}

/// The direct PTY source.
struct LocalPty {
    control: PtyControl,
    input: Mutex<Sender<Vec<u8>>>,
    shared: Arc<Shared>,
    pid: u32,
}

impl PaneSource for LocalPty {
    fn write(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.shared.queued.fetch_add(bytes.len(), Ordering::AcqRel);
        let _ = lock(&self.input).send(bytes);
    }

    fn resize(&self, size: WinSize) {
        let _ = self.control.resize(size);
    }

    fn terminate(&self) {
        self.control.terminate();
    }

    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }

    fn process_id(&self) -> Option<u32> {
        Some(self.pid)
    }
}

/// The source of [`Pane::message`]: no program; input and replies are
/// dropped.
#[derive(Debug)]
struct MessageSource;

impl PaneSource for MessageSource {
    fn write(&self, _: Vec<u8>) {}
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }
}

/// One terminal and its source.
pub struct Pane {
    terminal: Arc<Mutex<Terminal>>,
    source: Arc<dyn PaneSource>,
    events: Receiver<PaneEvent>,
    shared: Arc<Shared>,
    waker: Arc<dyn Waker>,
    relay: Arc<RelayWaker>,
    launch: PaneLaunch,
}

/// How a pane was started: its profile and whether shell integration was
/// injected (daily-driver spec sections 7 and 8). Set by whoever builds the
/// pane's command ([`Startup::spawn_pane`](crate::Startup::spawn_pane),
/// [`crate::instance::spawn_request`], or a custom spawner through
/// [`Pane::set_launch`]); the window keeps it per pane.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneLaunch {
    /// The profile it was started with (user name or `auto:` id).
    pub profile: Option<String>,
    /// Our integration script was injected (`env::PaneCommand::integrated`),
    /// so prompt marks are expected. Without it the prompt actions say
    /// that they need shell integration.
    pub integrated: bool,
    /// Why integration was wanted but could not be prepared (shown once
    /// per process as a banner; the pane started without it).
    pub integration_error: Option<String>,
    /// Another start-up problem the window shows as a warning banner (an
    /// unknown `--profile`, which falls back to the default).
    pub warning: Option<String>,
    /// The file name of the program the pane runs (the tab title's last
    /// fallback, spec section 3.7), control characters removed; empty when
    /// the spawner did not say.
    pub program: String,
    /// The secret the shell's job reports must carry
    /// (`docs/specs/background-tasks.md` 7.2); `None`: the pane reports no
    /// jobs. Its `Debug` form hides the value.
    pub jobs_token: Option<crate::jobs::JobsToken>,
}

impl PaneLaunch {
    /// The file name of `program` as a tab title fallback: the last path
    /// component (either separator, so a Windows path from any host
    /// works), control characters removed.
    pub fn program_name(program: &std::ffi::OsStr) -> String {
        let s = program.to_string_lossy();
        let name = s.rsplit(['/', '\\']).next().unwrap_or_default();
        name.chars().filter(|c| !c.is_control()).collect()
    }
}

/// Forwards wakes to a waker that can be replaced (a tab moved to another
/// window wakes that window from then on).
struct RelayWaker(Mutex<Arc<dyn Waker>>);

impl Waker for RelayWaker {
    fn wake(&self) {
        let w = lock(&self.0).clone();
        w.wake();
    }
}

impl std::fmt::Debug for Pane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pane").finish_non_exhaustive()
    }
}

/// Locks, recovering from a poisoned lock (a panic on another thread must
/// not take the window down with it).
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A UI-thread lock on the terminal that makes the IO thread yield to it.
#[derive(Debug)]
pub struct TerminalGuard<'a> {
    guard: MutexGuard<'a, Terminal>,
}

impl std::ops::Deref for TerminalGuard<'_> {
    type Target = Terminal;
    fn deref(&self) -> &Terminal {
        &self.guard
    }
}

impl std::ops::DerefMut for TerminalGuard<'_> {
    fn deref_mut(&mut self) -> &mut Terminal {
        &mut self.guard
    }
}

impl Pane {
    /// Spawns the program on a direct PTY and starts the pane's threads.
    /// Called as early as possible during startup, in parallel with
    /// toolkit initialisation (renderer spec section 12).
    pub fn spawn_local(options: PaneOptions, waker: Arc<dyn Waker>) -> Result<Self, CoreError> {
        let mut engine = options.engine;
        engine.size = hermitty_vt_core::Size::new(options.size.cols, options.size.rows);
        engine.role = EngineRole::Owner;
        let terminal = Terminal::new(engine);
        let pty = hermitty_pty::spawn(&hermitty_pty::SpawnOptions {
            command: options.command,
            size: options.size,
            conpty: hermitty_pty::ConptySource::Auto,
        })?;
        let hermitty_pty::Pty {
            mut reader,
            mut writer,
            control,
            mut child,
        } = pty;
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let shared = Arc::new(Shared::default());
        let source = Arc::new(LocalPty {
            control,
            input: Mutex::new(tx.clone()),
            shared: shared.clone(),
            pid: child.id(),
        });
        let (pane, mut input) = Self::assemble(terminal, source.clone(), shared.clone(), waker, {
            let shared = shared.clone();
            let tx = Mutex::new(tx);
            Box::new(move |bytes: Vec<u8>| {
                if shared.queued.load(Ordering::Acquire) > MAX_QUEUED_REPLY_BYTES {
                    return;
                }
                shared.queued.fetch_add(bytes.len(), Ordering::AcqRel);
                let _ = lock(&tx).send(bytes);
            })
        });

        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new()
                .name(name.into())
                .spawn(f)
                .map(|_| ())
                .map_err(|e| CoreError::Pty(hermitty_pty::PtyError::Io(e)))
        };

        let wshared = shared.clone();
        spawn(
            "pane-writer",
            Box::new(move || {
                while let Ok(bytes) = rx.recv() {
                    let n = bytes.len();
                    let ok = writer.write_all(&bytes).is_ok();
                    wshared.queued.fetch_sub(n, Ordering::AcqRel);
                    if !ok {
                        // The child stopped reading for good; drain the
                        // queue so the counters stay right.
                        while let Ok(b) = rx.recv() {
                            wshared.queued.fetch_sub(b.len(), Ordering::AcqRel);
                        }
                        break;
                    }
                }
            }),
        )?;

        let exit_events = input.events.clone();
        let exit_waker = input.waker.clone();
        let exit_shared = shared.clone();
        // Reader → parser: filled buffers one way, empty ones back.
        let (full_tx, full_rx) =
            mpsc::sync_channel::<Result<(Vec<u8>, usize), String>>(READ_BUFFERS);
        let (empty_tx, empty_rx) = mpsc::sync_channel::<Vec<u8>>(READ_BUFFERS);
        for _ in 0..READ_BUFFERS {
            let _ = empty_tx.send(vec![0u8; READ_BUFFER_BYTES]);
        }
        spawn(
            "pane-read",
            Box::new(move || {
                while let Ok(mut buf) = empty_rx.recv() {
                    let r = loop {
                        match reader.read(&mut buf) {
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                            r => break r,
                        }
                    };
                    let msg = match r {
                        Ok(0) => break,
                        Ok(n) => Ok((buf, n)),
                        Err(e) => Err(format!("read: {e}")),
                    };
                    let failed = msg.is_err();
                    if full_tx.send(msg).is_err() || failed {
                        break;
                    }
                }
                // Dropping `full_tx` tells the parser: end of output.
            }),
        )?;
        spawn(
            "pane-io",
            Box::new(move || {
                while let Ok(msg) = full_rx.recv() {
                    match msg {
                        Ok((buf, n)) => {
                            input.feed(&buf[..n]);
                            let _ = empty_tx.send(buf);
                        }
                        Err(e) => {
                            input.post(PaneEvent::Failed(e));
                            break;
                        }
                    }
                }
                input.end_of_output();
            }),
        )?;

        spawn(
            "pane-waiter",
            Box::new(move || {
                let status = child.wait().ok();
                {
                    let eof = lock(&exit_shared.eof);
                    let _ = exit_shared
                        .eof_cv
                        .wait_timeout_while(eof, EXIT_DRAIN, |done| !*done);
                }
                let _ = exit_events.send(PaneEvent::Exited(status));
                if !exit_shared.wake_pending.swap(true, Ordering::AcqRel) {
                    exit_waker.wake();
                }
            }),
        )?;
        crate::trace::mark_with("pty_spawned", &[crate::trace::Field::Str("thread", "pty")]);
        Ok(pane)
    }

    /// A pane that runs no program and only shows `text` (renderer spec
    /// section 8.5: a spawn failure shows the error in the window instead
    /// of closing it). `text` is parsed by a fresh engine of `engine`'s
    /// configuration, so it may carry SGR colours and line ends (`\r\n`).
    /// Input is discarded. The pane reports [`PaneEvent::Failed`] with
    /// `status` once, so the window shows `status` in its banner and
    /// closes on the next key press. No thread is started.
    pub fn message(
        text: &str,
        status: &str,
        engine: hermitty_vt_core::Config,
        waker: Arc<dyn Waker>,
    ) -> Self {
        let (pane, mut input) =
            Self::from_source(Terminal::new(engine), Arc::new(MessageSource), waker);
        input.feed(text.as_bytes());
        input.post(PaneEvent::Failed(status.to_owned()));
        input.end_of_output();
        pane
    }

    /// A pane over any [`PaneSource`] (Phase 5 attach client, tests). The
    /// returned [`PaneInput`] feeds the source's output into the engine;
    /// engine replies go to `source.write` (the engine discards them itself
    /// when `terminal` was configured as a mirror).
    pub fn from_source(
        terminal: Terminal,
        source: Arc<dyn PaneSource>,
        waker: Arc<dyn Waker>,
    ) -> (Self, PaneInput) {
        let replies = {
            let s = source.clone();
            Box::new(move |b: Vec<u8>| s.write(b))
        };
        Self::assemble(
            terminal,
            source,
            Arc::new(Shared::default()),
            waker,
            replies,
        )
    }

    fn assemble(
        terminal: Terminal,
        source: Arc<dyn PaneSource>,
        shared: Arc<Shared>,
        waker: Arc<dyn Waker>,
        replies: Box<dyn FnMut(Vec<u8>) + Send>,
    ) -> (Self, PaneInput) {
        let relay = Arc::new(RelayWaker(Mutex::new(waker)));
        let waker: Arc<dyn Waker> = relay.clone();
        let terminal = Arc::new(Mutex::new(terminal));
        let (etx, erx) = mpsc::channel();
        let images = {
            let shared = shared.clone();
            let waker = waker.clone();
            crate::images::ImageGlue::new(
                &terminal,
                &source,
                Arc::new(move || {
                    shared.dirty.store(true, Ordering::Release);
                    if !shared.wake_pending.swap(true, Ordering::AcqRel) {
                        waker.wake();
                    }
                }),
            )
        };
        let input = PaneInput {
            terminal: terminal.clone(),
            shared: shared.clone(),
            events: etx,
            waker: waker.clone(),
            replies,
            reply_buf: Vec::new(),
            event_buf: Vec::new(),
            seen_output: false,
            images,
        };
        (
            Self {
                terminal,
                source,
                events: erx,
                shared,
                waker,
                relay,
                launch: PaneLaunch::default(),
            },
            input,
        )
    }

    /// The engine. Lock it briefly: the IO thread holds it while parsing at
    /// most 64 KiB, the renderer while capturing damaged rows. Prefer
    /// [`Pane::lock`] on the UI thread.
    pub fn terminal(&self) -> &Arc<Mutex<Terminal>> {
        &self.terminal
    }

    /// Locks the engine from the UI thread; the IO thread yields to it
    /// between chunks.
    pub fn lock(&self) -> TerminalGuard<'_> {
        self.shared.ui_waiting.fetch_add(1, Ordering::AcqRel);
        let guard = lock(&self.terminal);
        self.shared.ui_waiting.fetch_sub(1, Ordering::AcqRel);
        TerminalGuard { guard }
    }

    /// Queues input bytes.
    pub fn write(&self, bytes: Vec<u8>) {
        self.source.write(bytes);
    }

    /// Resizes the source. The caller resizes the engine first, under the
    /// lock, so output produced after `SIGWINCH` is parsed at the new size.
    pub fn resize(&self, size: WinSize) {
        self.source.resize(size);
    }

    /// A local pane whose engine changes are also appended, as records of
    /// the remote-sessions stream (spec 6.5), to an output ring under the
    /// same terminal-lock hold: the daemon's panes.
    ///
    /// WP-0 skeleton: refused with [`CoreError::Unimplemented`]; WP-PANE
    /// implements it.
    pub fn spawn_streamed(
        options: PaneOptions,
        waker: Arc<dyn Waker>,
        ring: crate::stream::RingConfig,
    ) -> Result<Self, CoreError> {
        let _ = (options, waker, ring);
        Err(CoreError::Unimplemented("streamed panes (WP-PANE)"))
    }

    /// The pane's record ring, when it was spawned streamed.
    ///
    /// WP-0 skeleton: always `None` (WP-PANE).
    pub fn stream(&self) -> Option<&Arc<crate::stream::StreamTap>> {
        None
    }

    /// The engine's state, its state-affecting parameters and the stream
    /// position it reflects, all under one lock hold (spec 6.5).
    ///
    /// WP-0 skeleton: the position is always 0 (no ring yet; WP-PANE).
    pub fn snapshot(
        &self,
        options: &hermitty_vt_core::snapshot::SaveOptions,
    ) -> (
        hermitty_vt_core::snapshot::SavedState,
        hermitty_vt_core::EngineParams,
        u64,
    ) {
        let t = self.lock();
        (t.save_state(options), t.engine_params(), 0)
    }

    /// Resizes the engine and sets its cell pixels, appends `Resized` and
    /// `Digest` records under the same lock hold, then resizes the PTY
    /// (spec 6.5, 6.6).
    ///
    /// WP-0 skeleton: resizes engine and PTY without records (WP-PANE).
    pub fn resize_recorded(&self, size: WinSize) {
        {
            let mut t = self.lock();
            t.resize(hermitty_vt_core::Size::new(size.cols, size.rows));
            let cell = |px: u16, n: u16| px.checked_div(n).unwrap_or(0);
            t.set_cell_pixels(
                cell(size.pixel_width, size.cols),
                cell(size.pixel_height, size.rows),
            );
        }
        self.resize(size);
    }

    /// Appends a `Digest` record of the engine now (spec 6.6).
    ///
    /// WP-0 skeleton: does nothing (WP-PANE).
    pub fn append_digest(&self) {}

    /// The next event, if any. Never blocks.
    pub fn try_event(&self) -> Option<PaneEvent> {
        self.events.try_recv().ok()
    }

    /// Ends the pane.
    pub fn terminate(&self) {
        self.source.terminate();
    }

    /// Whether output arrived since the last [`Pane::take_dirty`].
    pub fn is_dirty(&self) -> bool {
        self.shared.dirty.load(Ordering::Acquire)
    }

    /// Clears and returns the dirty flag (the UI thread, before capture).
    pub fn take_dirty(&self) -> bool {
        self.shared.dirty.swap(false, Ordering::AcqRel)
    }

    /// Whether the program has written anything yet.
    pub fn had_output(&self) -> bool {
        self.shared.had_output.load(Ordering::Acquire)
    }

    /// Re-arms the wake-up: called at the start of `on_wake`, so the next
    /// output or event wakes the UI thread again.
    pub fn wake_handled(&self) {
        self.shared.wake_pending.store(false, Ordering::Release);
    }

    /// The waker the pane wakes the UI thread with.
    pub fn waker(&self) -> &Arc<dyn Waker> {
        &self.waker
    }

    /// Sends the pane's wakes (output, events, exit, search results) to
    /// `waker` from now on, and wakes it once (a tab moved to another
    /// window).
    pub fn set_waker(&self, waker: Arc<dyn Waker>) {
        *lock(&self.relay.0) = waker;
        self.shared.wake_pending.store(false, Ordering::Release);
        self.waker.wake();
    }

    /// The source's role.
    pub fn engine_role(&self) -> EngineRole {
        self.source.engine_role()
    }

    /// Bytes queued for the program and not yet written.
    pub fn queued_input_bytes(&self) -> usize {
        self.shared.queued.load(Ordering::Acquire)
    }

    /// The pane's own program's process id ([`PaneSource::process_id`]).
    pub fn process_id(&self) -> Option<u32> {
        self.source.process_id()
    }

    /// Whether another program runs in the foreground
    /// ([`PaneSource::program_running`]).
    pub fn program_running(&self) -> Option<bool> {
        self.source.program_running()
    }

    /// The program's working directory ([`PaneSource::process_cwd`]).
    pub fn process_cwd(&self) -> Option<std::path::PathBuf> {
        self.source.process_cwd()
    }

    /// How the pane was started.
    pub fn launch(&self) -> &PaneLaunch {
        &self.launch
    }

    /// Records how the pane was started (custom spawners; the core's own
    /// spawn paths set it).
    pub fn set_launch(&mut self, launch: PaneLaunch) {
        self.launch = launch;
    }

    /// Whether shell integration was injected into this pane's program.
    pub fn integrated(&self) -> bool {
        self.launch.integrated
    }

    /// The plugin output taps (lines and recording) of this pane.
    pub(crate) fn tap(&self) -> &Arc<crate::tap::Tap> {
        &self.shared.tap
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn stat_foreground_group() {
        // pid (comm) state ppid pgrp session tty_nr tpgid ...
        let at_prompt = "4242 (ba) sh) S 1 4242 4242 34816 4242 4194304 0";
        assert_eq!(proc_info::parse_stat(at_prompt), Some(false));
        let running = "4242 (bash) S 1 4242 4242 34816 4300 4194304 0";
        assert_eq!(proc_info::parse_stat(running), Some(true));
        let no_tty = "4242 (bash) S 1 4242 4242 0 -1 4194304 0";
        assert_eq!(proc_info::parse_stat(no_tty), Some(false));
        assert_eq!(proc_info::parse_stat("garbage"), None);
    }

    #[derive(Default)]
    struct CountingWaker(AtomicU32);
    impl Waker for CountingWaker {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    struct Sink(Mutex<Vec<u8>>);
    impl PaneSource for Sink {
        fn write(&self, bytes: Vec<u8>) {
            lock(&self.0).extend(bytes);
        }
        fn resize(&self, _: WinSize) {}
        fn terminate(&self) {}
        fn engine_role(&self) -> EngineRole {
            EngineRole::Owner
        }
    }

    #[test]
    fn feed_parses_replies_events_and_coalesces_wakes() {
        let waker = Arc::new(CountingWaker::default());
        let sink = Arc::new(Sink::default());
        let (pane, mut input) = Pane::from_source(
            Terminal::new(Default::default()),
            sink.clone(),
            waker.clone(),
        );
        input.feed(b"hi\x07\x1b[6n");
        input.feed(b"\x1b]2;title\x07");
        // One wake until the UI thread handles it.
        assert_eq!(waker.0.load(Ordering::SeqCst), 1);
        assert!(pane.take_dirty());
        assert!(!pane.take_dirty());
        assert!(pane.had_output());
        // The DSR reply went to the source.
        assert_eq!(&*lock(&sink.0), b"\x1b[1;3R");
        let events: Vec<_> = std::iter::from_fn(|| pane.try_event()).collect();
        assert!(events.contains(&PaneEvent::Engine(hermitty_vt_core::Event::Bell)));
        assert!(events.contains(&PaneEvent::Engine(hermitty_vt_core::Event::TitleChanged)));
        pane.wake_handled();
        input.feed(b"x");
        assert_eq!(waker.0.load(Ordering::SeqCst), 2);
        input.post(PaneEvent::Exited(None));
        pane.wake_handled();
        input.post(PaneEvent::Failed("x".into()));
        assert_eq!(waker.0.load(Ordering::SeqCst), 3);
        assert_eq!(
            pane.lock().grid().active_row(0).unwrap().text().trim_end(),
            "hix"
        );
    }

    #[test]
    fn message_pane_shows_text_and_fails_once() {
        let waker = Arc::new(CountingWaker::default());
        let pane = Pane::message(
            "\x1b[31mcannot start\r\nsecond\x1b[6n",
            "status",
            Default::default(),
            waker.clone(),
        );
        assert_eq!(waker.0.load(Ordering::SeqCst), 1);
        assert!(pane.had_output() && pane.is_dirty());
        {
            let t = pane.lock();
            assert_eq!(
                t.grid().active_row(0).unwrap().text().trim_end(),
                "cannot start"
            );
            assert_eq!(t.grid().active_row(1).unwrap().text().trim_end(), "second");
        }
        let events: Vec<_> = std::iter::from_fn(|| pane.try_event()).collect();
        assert_eq!(events, [PaneEvent::Failed("status".into())]);
        // Input goes nowhere and does not panic.
        pane.write(b"x".to_vec());
        pane.resize(WinSize {
            cols: 10,
            rows: 2,
            pixel_width: 0,
            pixel_height: 0,
        });
        pane.terminate();
    }

    #[test]
    fn mirror_engine_sends_no_replies() {
        let sink = Arc::new(Sink::default());
        let term = Terminal::new(hermitty_vt_core::Config {
            role: EngineRole::Mirror,
            ..Default::default()
        });
        let (_pane, mut input) =
            Pane::from_source(term, sink.clone(), Arc::new(CountingWaker::default()));
        input.feed(b"\x1b[c\x1b[6n");
        assert!(lock(&sink.0).is_empty());
    }
}
