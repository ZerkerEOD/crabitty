//! Daemon panes that can be handed to another daemon (spec 4.4, Linux).
//!
//! The core's own PTY pane (`Pane::spawn_streamed`) keeps its PTY handles
//! inside its threads, so a daemon that may be upgraded starts its panes
//! here instead: the same program, environment, engine and record ring
//! (the work of `panes::ConfigFactory`), over a [`HandoverSource`] whose
//! threads this module runs. They are the core's (renderer spec 4.1): a
//! reader, a parser feeding [`PaneInput`] at most `READ_CHUNK` per lock, a
//! writer and a waiter, with two differences that make a hand-over exact:
//!
//! - reads and writes are **gated** (`hermitty_pty::handover::Gate`):
//!   [`Live::quiesce`] closes both gates, waits until the parser has fed
//!   every chunk read before (a barrier through the parser's queue) and the
//!   writer is between writes; from then on nothing is read from the PTY
//!   and the input not yet written is in [`Live`]'s queue, in order. A
//!   snapshot taken then is exactly the engine the next daemon continues.
//!   [`Live::resume`] opens the gates again (a failed hand-over).
//! - a pane handed over is **released** ([`Live::handed`]): its control
//!   never signals the program again, its threads end and its waiter posts
//!   no exit, so the old daemon's shutdown ends nothing it gave away.
//!
//! The new daemon's panes are built by the same code over an adopted PTY
//! (`hermitty_pty::handover::adopt`), so they can be handed over again.
//! Input back-pressure: the connection reader reads `PaneInputHandle::queued`,
//! which a non-core source cannot set, so [`HandoverSource::write`] applies
//! it itself: a writer other than the actor or the parser waits (at most
//! [`INPUT_WAIT`]) while more than [`INPUT_QUEUE_MAX`] bytes wait for the
//! program; engine replies are dropped past the core's
//! `MAX_QUEUED_REPLY_BYTES`, as the core does; user input is never dropped.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use hermitty_core::{
    EXIT_DRAIN, MAX_QUEUED_REPLY_BYTES, Pane, PaneEvent, PaneInput, PaneLaunch, PaneOptions,
    PaneSource, READ_CHUNK, Waker,
};

/// Read buffers in flight between the reader and the parser (the core's
/// `pane::READ_BUFFERS`).
const READ_BUFFERS: usize = 4;
/// One read (the core's `pane::READ_BUFFER_BYTES`).
const READ_BUFFER_BYTES: usize = 256 * 1024;
use hermitty_pty::handover::{Gate, Gated};
use hermitty_pty::{ExitStatus, PtyControl, PtyReader, PtyWriter, WinSize};
use hermitty_session_proto::ids::{PaneId, SessionId};
use hermitty_vt_core::Terminal;
use hermitty_vt_core::config::EngineRole;

use crate::panes::{PaneFactory, SpawnRequest};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Bytes waiting for a program above which a client's input waits.
pub const INPUT_QUEUE_MAX: usize = 1 << 20;
/// How long a client's input waits for a program that does not read.
pub const INPUT_WAIT: Duration = Duration::from_secs(10);
/// How long [`Live::quiesce`] waits for a pane's threads.
pub const QUIESCE_WAIT: Duration = Duration::from_secs(5);

/// From the reader (and the waiter) to the parser.
enum ToParser {
    Data(Vec<u8>, usize),
    /// Everything before was fed: answer.
    Barrier(Sender<()>),
    Eof,
    Error(String),
    Exited(Option<ExitStatus>),
}

/// The writer's queue.
#[derive(Default)]
struct Input {
    queue: VecDeque<Vec<u8>>,
    /// The writer holds a buffer outside the lock.
    busy: bool,
    /// Stop for good (terminated or handed over).
    done: bool,
}

/// A pane's shared state (the source and the four threads).
pub struct Live {
    pid: u32,
    control: PtyControl,
    read_gate: Gate,
    write_gate: Gate,
    input: Mutex<Input>,
    input_cv: Condvar,
    queued: AtomicUsize,
    /// The reader's park: `Some` while it waits at a closed gate.
    reader_parked: Mutex<bool>,
    reader_cv: Condvar,
    /// A barrier the reader sends once it parks.
    barrier: Mutex<Option<Sender<()>>>,
    /// The reader reached end of output; the parser fed everything.
    eof: Mutex<bool>,
    eof_cv: Condvar,
    handed: AtomicBool,
    terminated: AtomicBool,
    exit: Mutex<Option<ExitStatus>>,
    parser: OnceLock<ThreadId>,
    size: Mutex<WinSize>,
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

/// What [`Live::quiesce`] captured.
#[derive(Debug)]
pub struct Quiet {
    /// Input not yet written, in order.
    pub pending: Vec<u8>,
    /// The program's descriptors (`None`: it exited).
    pub fds: Option<hermitty_pty::handover::PtyHandover>,
    /// Its exit, when it exited.
    pub exit: Option<ExitStatus>,
}

impl Drop for Quiet {
    fn drop(&mut self) {
        use hermitty_crypto::zeroize::Zeroize;
        self.pending.zeroize();
    }
}

impl Live {
    /// The program's process id.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The PTY size last applied.
    #[must_use]
    pub fn size(&self) -> WinSize {
        *lock(&self.size)
    }

    /// Whether the program has exited.
    #[must_use]
    pub fn exit(&self) -> Option<ExitStatus> {
        *lock(&self.exit)
    }

    /// Stops reading and writing after the current transfer and waits until
    /// every byte read was fed to the engine and the writer is idle. On
    /// success the engine and the queued input are final until
    /// [`Live::resume`] or [`Live::handed`].
    pub fn quiesce(&self) -> Result<Quiet, String> {
        let deadline = Instant::now() + QUIESCE_WAIT;
        let (tx, rx) = std::sync::mpsc::channel();
        *lock(&self.barrier) = Some(tx);
        self.read_gate.pause();
        self.write_gate.pause();
        self.input_cv.notify_all();
        // The reader parks and sends the barrier through the parser; a
        // reader that already reached end of output sends none, and the
        // parser then finishes on its own.
        loop {
            if *lock(&self.eof) {
                break;
            }
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(()) => break,
                Err(_) if Instant::now() < deadline => {}
                Err(_) => return Err(format!("pane of pid {} did not stop reading", self.pid)),
            }
        }
        let mut input = lock(&self.input);
        while input.busy {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("pane of pid {} did not stop writing", self.pid));
            }
            input = self
                .input_cv
                .wait_timeout(input, left)
                .map(|r| r.0)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        let pending: Vec<u8> = input.queue.iter().flatten().copied().collect();
        drop(input);
        let exit = self.exit();
        let fds = if exit.is_some() || *lock(&self.eof) {
            None
        } else {
            // `None`: exited between the checks, handed over as exited.
            self.control.handover().ok()
        };
        Ok(Quiet { pending, fds, exit })
    }

    /// Opens the gates again after a failed hand-over.
    pub fn resume(&self) {
        self.read_gate.resume();
        self.write_gate.resume();
        *lock(&self.reader_parked) = false;
        self.reader_cv.notify_all();
        // Under the lock: the writer may be between its gate check and its
        // wait.
        drop(lock(&self.input));
        self.input_cv.notify_all();
    }

    /// The pane belongs to another daemon now: the program is never
    /// signalled from here, the threads end, no exit is reported.
    pub fn handed(&self) {
        self.handed.store(true, Ordering::Release);
        self.control.release();
        lock(&self.input).done = true;
        self.input_cv.notify_all();
        self.reader_cv.notify_all();
    }

    fn is_handed(&self) -> bool {
        self.handed.load(Ordering::Acquire)
    }
}

/// The [`PaneSource`] of a hand-over-able pane.
pub struct HandoverSource(Arc<Live>);

impl PaneSource for HandoverSource {
    fn write(&self, bytes: Vec<u8>) {
        let l = &self.0;
        if bytes.is_empty() || l.is_handed() {
            return;
        }
        let me = std::thread::current();
        if l.parser.get() == Some(&me.id()) {
            // An engine reply: dropped while the program does not read.
            if l.queued.load(Ordering::Acquire) > MAX_QUEUED_REPLY_BYTES {
                return;
            }
        } else if me.name() != Some("sessiond-actor") {
            // Client input: back-pressure (module comment).
            let until = Instant::now() + INPUT_WAIT;
            while l.queued.load(Ordering::Acquire) > INPUT_QUEUE_MAX
                && Instant::now() < until
                && !l.terminated.load(Ordering::Acquire)
                && !l.is_handed()
            {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        l.queued.fetch_add(bytes.len(), Ordering::AcqRel);
        lock(&l.input).queue.push_back(bytes);
        l.input_cv.notify_all();
    }

    fn resize(&self, size: WinSize) {
        *lock(&self.0.size) = size;
        let _ = self.0.control.resize(size);
    }

    fn terminate(&self) {
        let l = &self.0;
        l.terminated.store(true, Ordering::Release);
        l.control.terminate();
        lock(&l.input).done = true;
        l.input_cv.notify_all();
    }

    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }

    fn process_id(&self) -> Option<u32> {
        Some(self.0.pid)
    }
}

/// The panes of this daemon that can be handed over, by pane id.
#[derive(Debug, Default)]
pub struct Registry {
    panes: Mutex<HashMap<PaneId, Weak<Live>>>,
}

impl Registry {
    fn insert(&self, id: PaneId, l: &Arc<Live>) {
        let mut m = lock(&self.panes);
        m.retain(|_, w| w.strong_count() > 0);
        m.insert(id, Arc::downgrade(l));
    }

    /// The pane's live state, while it runs.
    #[must_use]
    pub fn get(&self, id: PaneId) -> Option<Arc<Live>> {
        lock(&self.panes).get(&id).and_then(Weak::upgrade)
    }
}

/// Starts the threads of a pane over `pty` and returns the core pane.
fn start(
    pty: hermitty_pty::Pty,
    terminal: Terminal,
    waker: Arc<dyn Waker>,
    ring: hermitty_core::stream::RingConfig,
    size: WinSize,
    prelude: &[u8],
    pending: Vec<u8>,
) -> Result<(Pane, Arc<Live>), String> {
    let hermitty_pty::Pty {
        reader,
        writer,
        control,
        child,
    } = pty;
    let pid = child.id();
    // Gated writes must not block (a program that does not read its input
    // would otherwise hold up a pause).
    reader.set_nonblocking().map_err(|e| e.to_string())?;
    let live = Arc::new(Live {
        pid,
        control,
        read_gate: Gate::new().map_err(|e| e.to_string())?,
        write_gate: Gate::new().map_err(|e| e.to_string())?,
        input: Mutex::new(Input::default()),
        input_cv: Condvar::new(),
        queued: AtomicUsize::new(0),
        reader_parked: Mutex::new(false),
        reader_cv: Condvar::new(),
        barrier: Mutex::new(None),
        eof: Mutex::new(false),
        eof_cv: Condvar::new(),
        handed: AtomicBool::new(false),
        terminated: AtomicBool::new(false),
        exit: Mutex::new(None),
        parser: OnceLock::new(),
        size: Mutex::new(size),
    });
    if !pending.is_empty() {
        live.queued.store(pending.len(), Ordering::Release);
        lock(&live.input).queue.push_back(pending);
    }
    let source = Arc::new(HandoverSource(Arc::clone(&live)));
    let (pane, mut input) =
        Pane::from_source_streamed(terminal, source as Arc<dyn PaneSource>, waker, ring);
    // Before the parser exists: the program's first output lands below.
    input.feed_prelude(prelude);
    let (to_parser, from_reader) = std::sync::mpsc::sync_channel::<ToParser>(READ_BUFFERS);
    let (empty_tx, empty_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(READ_BUFFERS);
    for _ in 0..READ_BUFFERS {
        let _ = empty_tx.send(vec![0u8; READ_BUFFER_BYTES]);
    }
    let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
        std::thread::Builder::new()
            .name(name.into())
            .spawn(f)
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    {
        let live = Arc::clone(&live);
        spawn("pane-writer", Box::new(move || writer_loop(&live, writer)))?;
    }
    {
        let live = Arc::clone(&live);
        let tx = to_parser.clone();
        spawn(
            "pane-read",
            Box::new(move || reader_loop(&live, reader, &tx, &empty_rx)),
        )?;
    }
    {
        let live = Arc::clone(&live);
        spawn(
            "pane-io",
            Box::new(move || parser_loop(&live, &mut input, &from_reader, &empty_tx)),
        )?;
    }
    {
        let live = Arc::clone(&live);
        let mut child = child;
        spawn(
            "pane-waiter",
            Box::new(move || {
                let status = child.wait().ok();
                *lock(&live.exit) = Some(status.unwrap_or(ExitStatus {
                    code: None,
                    signal: None,
                }));
                {
                    let eof = lock(&live.eof);
                    let _ = live
                        .eof_cv
                        .wait_timeout_while(eof, EXIT_DRAIN, |done| !*done);
                }
                let _ = to_parser.send(ToParser::Exited(status));
            }),
        )?;
    }
    Ok((pane, live))
}

fn reader_loop(
    live: &Live,
    mut reader: PtyReader,
    tx: &SyncSender<ToParser>,
    empty: &Receiver<Vec<u8>>,
) {
    while let Ok(mut buf) = empty.recv() {
        match reader.read_gated(&mut buf, &live.read_gate) {
            Ok(Gated::Done(0)) => {
                let _ = tx.send(ToParser::Eof);
                return;
            }
            Ok(Gated::Done(n)) => {
                if tx.send(ToParser::Data(buf, n)).is_err() {
                    return;
                }
            }
            Ok(Gated::Paused) => {
                // Hand the buffer back first, then park.
                let _ = tx.send(ToParser::Data(buf, 0));
                if let Some(b) = lock(&live.barrier).take() {
                    let _ = tx.send(ToParser::Barrier(b));
                }
                let mut parked = lock(&live.reader_parked);
                *parked = true;
                while live.read_gate.is_paused() && !live.is_handed() {
                    parked = live
                        .reader_cv
                        .wait_timeout(parked, Duration::from_millis(100))
                        .map(|r| r.0)
                        .unwrap_or_else(|e| e.into_inner().0);
                }
                *parked = false;
                drop(parked);
                if live.is_handed() {
                    return;
                }
            }
            Err(e) => {
                let _ = tx.send(ToParser::Error(format!("read: {e}")));
                return;
            }
        }
    }
}

fn parser_loop(
    live: &Live,
    input: &mut PaneInput,
    rx: &Receiver<ToParser>,
    empty: &SyncSender<Vec<u8>>,
) {
    let _ = live.parser.set(std::thread::current().id());
    let mut ended = false;
    while let Ok(m) = rx.recv() {
        match m {
            ToParser::Data(buf, n) => {
                if n > 0 && !live.is_handed() {
                    for chunk in buf[..n].chunks(READ_CHUNK) {
                        input.feed(chunk);
                    }
                }
                let _ = empty.send(buf);
            }
            ToParser::Barrier(b) => {
                let _ = b.send(());
            }
            ToParser::Error(e) => {
                if !live.is_handed() {
                    input.post(PaneEvent::Failed(e));
                }
                ended = true;
                mark_eof(live, input);
            }
            ToParser::Eof => {
                ended = true;
                mark_eof(live, input);
            }
            ToParser::Exited(status) => {
                if !ended {
                    mark_eof(live, input);
                }
                if !live.is_handed() {
                    input.post(PaneEvent::Exited(status));
                }
                return;
            }
        }
    }
}

fn mark_eof(live: &Live, input: &mut PaneInput) {
    input.end_of_output();
    *lock(&live.eof) = true;
    live.eof_cv.notify_all();
}

fn writer_loop(live: &Live, mut writer: PtyWriter) {
    loop {
        let buf = {
            let mut input = lock(&live.input);
            loop {
                if input.done {
                    return;
                }
                if !live.write_gate.is_paused()
                    && let Some(b) = input.queue.pop_front()
                {
                    input.busy = true;
                    break b;
                }
                // Every change the writer waits for (input, the gate
                // opening, the stop) notifies under the lock: no poll
                // (spec 22 idle budget).
                input = live
                    .input_cv
                    .wait(input)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let mut at = 0;
        let mut failed = false;
        while at < buf.len() {
            match writer.write_gated(&buf[at..], &live.write_gate) {
                Ok(Gated::Done(n)) => {
                    at += n;
                    live.queued.fetch_sub(n, Ordering::AcqRel);
                }
                Ok(Gated::Paused) => break,
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        let mut input = lock(&live.input);
        input.busy = false;
        if failed {
            // The program stopped reading for good: drop what waits so the
            // counter stays right.
            input.queue.clear();
            live.queued.store(0, Ordering::Release);
            input.done = true;
            live.input_cv.notify_all();
            return;
        }
        if at < buf.len() {
            input.queue.push_front(buf[at..].to_vec());
        }
        live.input_cv.notify_all();
    }
}

// ------------------------------------------------------------------ factory

/// A pane the new daemon took over, waiting for the actor to ask for it.
pub struct Adopted {
    /// The program's PTY (`None`: it had exited).
    pub pty: Option<hermitty_pty::Pty>,
    /// The restored engine.
    pub terminal: Terminal,
    /// How it was started.
    pub launch: PaneLaunch,
    /// Input not yet written.
    pub pending: Vec<u8>,
    /// Its exit, when it had exited.
    pub exit: Option<ExitStatus>,
    /// PTY size.
    pub size: WinSize,
}

impl Adopted {
    /// Ends the program (a pane nobody claimed after the take-over: its
    /// session did not come back, so no program is left without a reader).
    pub fn terminate(mut self) {
        if let Some(p) = self.pty.take() {
            p.control.terminate();
        }
    }
}

impl Drop for Adopted {
    fn drop(&mut self) {
        use hermitty_crypto::zeroize::Zeroize;
        self.pending.zeroize();
        // Dropped unclaimed (a hand-over that failed): the old daemon keeps
        // the program, so it is never signalled from here.
        if let Some(p) = &self.pty {
            p.control.release();
        }
    }
}

/// The factory of a daemon that may be upgraded: new panes as
/// `panes::ConfigFactory` starts them, but over [`HandoverSource`]; panes
/// taken over (by session and pane id) from [`Adoptions`].
pub struct UpgradeFactory {
    startup: hermitty_core::Startup,
    inner: crate::panes::ConfigFactory,
    registry: Arc<Registry>,
    adopted: Arc<Mutex<HashMap<(SessionId, PaneId), Adopted>>>,
    /// Handed-over panes whose program had exited
    /// ([`PaneFactory::handed_exit`]).
    exited: Mutex<std::collections::HashSet<PaneId>>,
}

/// Panes waiting to be claimed by the actor's resurrection.
pub type Adoptions = Arc<Mutex<HashMap<(SessionId, PaneId), Adopted>>>;

impl UpgradeFactory {
    /// Over a loaded configuration.
    #[must_use]
    pub fn new(
        startup: hermitty_core::Startup,
        registry: Arc<Registry>,
        adopted: Adoptions,
    ) -> Self {
        Self {
            inner: crate::panes::ConfigFactory::new(startup.clone()),
            startup,
            registry,
            adopted,
            exited: Mutex::new(std::collections::HashSet::new()),
        }
    }

    fn spawn_new(&self, r: &SpawnRequest, waker: Arc<dyn Waker>) -> Result<Pane, String> {
        // As `panes::ConfigFactory::spawn`.
        let launch = hermitty_core::LaunchOptions {
            profile: r.launch.profile.clone(),
            working_directory: r.cwd.clone(),
            command: r
                .launch
                .argv
                .clone()
                .unwrap_or_default()
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect(),
            ..hermitty_core::LaunchOptions::default()
        };
        let (profile, config, warning) = self.startup.launch_config(&launch);
        let mut pc = hermitty_core::env::pane_command(&config, &launch, &[]);
        hermitty_core::env::add_session_env(&mut pc.command, &r.session_env, r.pane.0);
        let program = PaneLaunch::program_name(&pc.command.program);
        let size = r.win_size();
        let mut engine = crate::panes::daemon_engine_config(
            &config,
            hermitty_vt_core::Size::new(size.cols, size.rows),
        );
        engine.role = EngineRole::Owner;
        let options = PaneOptions {
            command: pc.command,
            size,
            engine,
        };
        let pty = hermitty_pty::spawn(&hermitty_pty::SpawnOptions {
            command: options.command,
            size,
            conpty: hermitty_pty::ConptySource::Auto,
        })
        .map_err(|e| e.to_string())?;
        let terminal = Terminal::new(options.engine);
        let (mut pane, live) = start(pty, terminal, waker, r.ring, size, &r.prelude, Vec::new())?;
        self.registry.insert(r.pane, &live);
        pane.set_launch(PaneLaunch {
            profile,
            integrated: pc.integrated,
            integration_error: pc.error.map(|e| e.to_string()),
            warning,
            program,
            jobs_token: pc.jobs_token,
        });
        Ok(pane)
    }

    fn spawn_adopted(
        &self,
        r: &SpawnRequest,
        mut a: Adopted,
        waker: Arc<dyn Waker>,
    ) -> Result<Pane, String> {
        let launch = std::mem::take(&mut a.launch);
        let terminal = std::mem::replace(
            &mut a.terminal,
            Terminal::new(hermitty_vt_core::Config::default()),
        );
        let pending = std::mem::take(&mut a.pending);
        match a.pty.take() {
            Some(pty) => {
                let (mut pane, live) = start(pty, terminal, waker, r.ring, a.size, &[], pending)?;
                self.registry.insert(r.pane, &live);
                pane.set_launch(launch);
                Ok(pane)
            }
            None => {
                // The program had exited: its last screen, held as the
                // actor's exit rules say.
                struct Gone;
                impl PaneSource for Gone {
                    fn write(&self, _: Vec<u8>) {}
                    fn resize(&self, _: WinSize) {}
                    fn terminate(&self) {}
                    fn engine_role(&self) -> EngineRole {
                        EngineRole::Owner
                    }
                }
                let (mut pane, mut input) = Pane::from_source_streamed(
                    terminal,
                    Arc::new(Gone) as Arc<dyn PaneSource>,
                    waker,
                    r.ring,
                );
                input.end_of_output();
                lock(&self.exited).insert(r.pane);
                input.post(PaneEvent::Exited(a.exit));
                pane.set_launch(launch);
                Ok(pane)
            }
        }
    }
}

impl PaneFactory for UpgradeFactory {
    fn spawn(&mut self, r: &SpawnRequest, waker: Arc<dyn Waker>) -> Result<Pane, String> {
        let adopted = lock(&self.adopted).remove(&(r.session, r.pane));
        match adopted {
            Some(a) => self.spawn_adopted(r, a, waker),
            None => self.spawn_new(r, waker),
        }
    }

    fn engine(&self, profile: Option<&str>, size: (u16, u16)) -> hermitty_vt_core::Config {
        self.inner.engine(profile, size)
    }

    fn handed_exit(&mut self, pane: PaneId) -> bool {
        lock(&self.exited).remove(&pane)
    }

    fn profiles(&self) -> Vec<hermitty_session_proto::msg::ProfileInfo> {
        self.inner.profiles()
    }

    fn monitor(&self, profile: Option<&str>) -> (bool, u32) {
        self.inner.monitor(profile)
    }
}

/// The engine configuration a taken-over pane is restored with: its
/// profile's, with the old engine's state-affecting parameters (6.5), as
/// the owner.
#[must_use]
pub fn restore_config(
    startup: &hermitty_core::Startup,
    profile: Option<&str>,
    size: (u16, u16),
    params: &hermitty_vt_core::EngineParams,
) -> hermitty_vt_core::Config {
    let launch = hermitty_core::LaunchOptions {
        profile: profile.map(str::to_owned),
        ..hermitty_core::LaunchOptions::default()
    };
    let (_, config, _) = startup.launch_config(&launch);
    let base = hermitty_core::apply::engine_config(
        &config,
        hermitty_vt_core::Size::new(size.0.max(1), size.1.max(1)),
    );
    let (mut c, _) = base.with_engine_params(params);
    c.role = EngineRole::Owner;
    c
}

/// Restores a pane's engine (spec 4.4): exactly when its conformance
/// revision is one this build continues; otherwise in display mode, then
/// `Terminal::resume_parsing`, so the screen and the parser tail are the
/// old engine's and later output is parsed by this one. Returns the
/// terminal and whether it went through display mode.
pub fn restore_engine(
    state: &hermitty_vt_core::snapshot::SavedState,
    config: hermitty_vt_core::Config,
) -> Result<(Terminal, bool), String> {
    use hermitty_vt_core::snapshot::{RestoreError, RestoreMode};
    match Terminal::restore_state(state, config.clone()) {
        Ok(t) => Ok((t, false)),
        Err(RestoreError::ConformanceRev(_)) => {
            let mut t = Terminal::restore_state_mode(state, config, RestoreMode::Display)
                .map_err(|e| format!("display-mode restore: {e:?}"))?;
            t.resume_parsing();
            Ok((t, true))
        }
        Err(e) => Err(format!("restore: {e:?}")),
    }
}

/// Adopts a handed PTY (`fds`), restoring nothing else.
pub fn adopt_pty(h: hermitty_pty::handover::PtyHandover) -> io::Result<hermitty_pty::Pty> {
    hermitty_pty::handover::adopt(h).map_err(|e| io::Error::other(e.to_string()))
}
