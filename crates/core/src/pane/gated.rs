//! The local pane on every system: a pane that can stop reading without
//! closing, and be given to another process (session spec 4.4). On Unix
//! it reads and writes the pseudoterminal's master; on Windows the pane's
//! two pipes, through the pty crate's pausable pipe reads and writes, the
//! same calls under the same names. What a pane gives away differs by
//! system ([`Quiet::fds`]): Linux its master and its program's pidfd,
//! macOS its master and its program's start time, Windows a claim on the
//! pane host that keeps it. A Windows pane that was started without a
//! pane host can be paused but never given away ([`Live::movable`]).
//!
//! The threads are the ones the parent module describes (a reader, a
//! parser feeding [`PaneInput`], a writer and a waiter), with two
//! differences that make a hand-over exact:
//!
//! - reads and writes are **gated** (`crabitty_pty::handover::Gate`):
//!   [`Live::quiesce`] closes both gates, waits until the parser has fed
//!   every chunk read before (a barrier through the parser's queue) and the
//!   writer is between writes. From then on nothing is read from the PTY
//!   and the input not yet written is in the pane's queue, in order: a
//!   snapshot taken then is exactly the engine the next owner continues.
//!   [`Live::resume`] opens the gates again.
//! - a pane given away is **released** ([`Live::handed`]): it never
//!   signals the program again, closes its copies of the PTY, its reader,
//!   parser and writer end and no exit is reported. Its waiter stays until
//!   the program ends, only to reap it when this process is its parent.
//! - a pane that is **ended** ([`PaneSource::terminate`], or the pane and
//!   its input handles dropped) hangs its program up and closes every copy
//!   of the PTY it holds: the control's at once, the reader's and the
//!   writer's as those threads end, which they do at the gate, without
//!   reading the rest of the output. The signal alone does not end a
//!   program that ignores it; with no copy of the terminal left open here
//!   the kernel hangs the terminal up as well, so such a program finds the
//!   end of its input, as it does when any terminal window closes. The exit
//!   is reported as for any program that ends.
//!
//! An idle pane makes no wake-ups: the reader waits in `poll` on the PTY
//! and the gate's wake-up descriptor (an `eventfd` on Linux, a pipe where
//! there is none, such as macOS; on Windows a wait on the pipe's transfer
//! and the gate's event), the writer and a parked reader on condition
//! variables, the parser on its queue, the waiter on the child.
//!
//! Input is counted in the pane's own counter ([`Pane::queued_input_bytes`],
//! `PaneInputHandle::queued`), so a caller's back-pressure works as it does
//! for any pane. Engine replies are dropped past
//! [`MAX_QUEUED_REPLY_BYTES`]; user input is never dropped.
//!
//! While a recording or a capture is on, the writer tells the pane's echo
//! ledger (`crate::echo`) what it writes, with the terminal's echo
//! settings and the output position from which the echo can appear, and
//! the reader counts the bytes it reads; the parser then leaves the echo
//! out of what those taps get. Windows marks nothing (`MARKS_ECHO` says
//! why). On macOS the writer then also waits, before each piece of a
//! paste, until the echo of the piece before it was read (`PACES_ECHO`),
//! never longer than `PACE_WAIT`, and without the lock the parser needs.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use crabitty_pty::handover::{Gate, Gated, PtyHandover};
use crabitty_pty::{EchoModes, ExitStatus, PtyControl, PtyError, PtyReader, PtyWriter, WinSize};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::config::EngineRole;

use super::{
    EXIT_DRAIN, MAX_QUEUED_REPLY_BYTES, Pane, PaneEvent, PaneInput, PaneSource, READ_BUFFER_BYTES,
    READ_BUFFERS, Shared, lock,
};
use crate::Waker;
use crate::stream::{RingConfig, StreamTap};

/// How long [`Live::quiesce`] waits for a pane's threads.
pub const QUIESCE_WAIT: Duration = Duration::from_secs(5);

/// The error of the hand-over calls on a pane that is not a local PTY.
pub const UNSUPPORTED: &str = "unsupported: the pane is not a local terminal";

/// From the reader to the parser.
enum ToParser {
    /// A buffer, its first `n` bytes read, and when they were read.
    Data(Vec<u8>, usize, Instant),
    /// Everything before was fed: answer.
    Barrier(Sender<()>),
    Error(String),
}

/// The writer's queue.
#[derive(Default)]
struct Input {
    queue: VecDeque<Vec<u8>>,
    /// The writer holds a buffer outside the lock.
    busy: bool,
    /// Stop for good (the program stopped reading, the pane was ended or
    /// released).
    done: bool,
}

/// A pane's state shared by its source and its threads.
pub struct Live {
    pid: u32,
    control: PtyControl,
    shared: Arc<Shared>,
    read_gate: Gate,
    write_gate: Gate,
    input: Mutex<Input>,
    input_cv: Condvar,
    /// The reader waits here at a closed gate.
    park: Mutex<()>,
    park_cv: Condvar,
    /// A barrier the reader sends once it stops at the gate.
    barrier: Mutex<Option<Sender<()>>>,
    /// Quiesced and not resumed. Its lock also orders [`Live::quiesce`],
    /// [`Live::resume`] and [`Live::handed`]; the waiter holds an exit back
    /// while it is set.
    quiet: Mutex<bool>,
    quiet_cv: Condvar,
    handed: AtomicBool,
    /// The pane can be given to another process ([`Live::movable`]).
    movable: AtomicBool,
    /// Ended ([`Live::end`]), for good. Its lock orders the ending, which
    /// does not wait for the `quiet` lock, with every opening of a gate:
    /// the gates of an ended pane never open again. The reader looks at
    /// it only where it has stopped at the gate.
    ended: Mutex<bool>,
    /// The program's exit and when the waiter learned of it.
    exit: Mutex<Option<(ExitStatus, Instant)>>,
    size: Mutex<WinSize>,
    /// The writer waits for the echo of each piece of a paste
    /// ([`PACES_ECHO`]).
    paces_echo: bool,
    /// Pieces whose echo the writer waited for and saw read, and waits
    /// that ran out ([`Live::wait_echo`]).
    paced: AtomicU64,
    pace_ran_out: AtomicU64,
    /// Tests: the pane's four threads.
    #[cfg(test)]
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// Tests on Linux: the pane's threads, as `/proc/thread-self` named
    /// them (their context switches show an idle pane sleeps).
    #[cfg(all(test, target_os = "linux"))]
    thread_paths: Mutex<Vec<std::path::PathBuf>>,
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

/// What [`Live::quiesce`] captured.
///
/// It owns what names the program for the next owner (Unix: duplicates of
/// the PTY and of the program's pidfd; Windows: a claim on its pane host):
/// drop it once that was sent, or the PTY stays open here.
pub struct Quiet {
    /// Input not yet written, in order.
    pub pending: Vec<u8>,
    /// What the next owner takes the program with (`None`: it exited).
    pub fds: Option<PtyHandover>,
    /// Its exit, when it exited.
    pub exit: Option<ExitStatus>,
}

impl std::fmt::Debug for Quiet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the input itself: it may be a password being typed.
        f.debug_struct("Quiet")
            .field("pending", &self.pending.len())
            .field("fds", &self.fds)
            .field("exit", &self.exit)
            .finish()
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        // Typed input may be a secret.
        zeroize::Zeroize::zeroize(&mut self.pending);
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

    /// The program's exit status, once it has exited.
    #[must_use]
    pub fn exit(&self) -> Option<ExitStatus> {
        lock(&self.exit).map(|(status, _)| status)
    }

    /// Whether the pane can be given to another process while its
    /// program runs. Always on Unix; on Windows only for a pane a pane
    /// host keeps.
    #[must_use]
    pub fn movable(&self) -> bool {
        self.movable.load(Ordering::Acquire)
    }

    /// The pane was started without a pane host (Windows): it can be
    /// paused, but a quiesce of its running program fails instead of
    /// giving it away as if it had ended.
    pub fn not_movable(&self) {
        self.movable.store(false, Ordering::Release);
    }

    /// Stops reading and writing after the current transfer and waits (at
    /// most [`QUIESCE_WAIT`]) until every byte read was fed to the engine
    /// and the writer is idle. On success the engine and the queued input
    /// stay as they are until [`Live::resume`] or [`Live::handed`], unless
    /// the caller changes them; an exit of the program is reported only
    /// after [`Live::resume`]. On an error the pane runs on, not quiesced.
    ///
    /// A program that has ended is given away without its PTY
    /// ([`Quiet::fds`] is `None`), so what it wrote last is read first: as
    /// an exit report does, this waits for the end of its output, at most
    /// until [`EXIT_DRAIN`] after the exit.
    ///
    /// The parser needs the terminal lock to finish: do not hold it here.
    /// Called again on a quiesced pane it captures again: input queued
    /// since is in the new [`Quiet::pending`], and the last output of a
    /// program that ended meanwhile is read as above, so the engine is
    /// snapshotted after the last call.
    pub fn quiesce(&self) -> Result<Quiet, String> {
        let mut quiet = lock(&self.quiet);
        if self.is_handed() {
            return Err(format!("pane of pid {} was released", self.pid));
        }
        let fds = match self.settle(*quiet) {
            Ok(fds) => fds,
            Err(e) => {
                self.open();
                *quiet = false;
                self.quiet_cv.notify_all();
                return Err(e);
            }
        };
        *quiet = true;
        let pending: Vec<u8> = lock(&self.input).queue.iter().flatten().copied().collect();
        // Nothing is left to read at the end of the output: no PTY to give.
        // Nor of a pane that was ended meanwhile: a copy given away would
        // keep open the terminal that the ending closes.
        let fds = fds.filter(|_| !self.at_end() && !self.is_ended());
        // With descriptors the next owner learns of an exit from them, as
        // it does of one that comes later.
        let exit = if fds.is_some() { None } else { self.exit() };
        Ok(Quiet { pending, fds, exit })
    }

    /// Brings the pane to rest (`stopped`: it is already) and returns the
    /// descriptors of its program, if that still runs.
    fn settle(&self, stopped: bool) -> Result<Option<PtyHandover>, String> {
        if !stopped {
            self.stop(Instant::now() + QUIESCE_WAIT)?;
        }
        let (fds, drain_until) = self.program();
        if fds.is_none() && drain_until.is_none() && !self.movable() && !self.is_ended() {
            // A running program that nothing can take over: the pane is
            // not given away as if it had ended.
            return Err(format!(
                "pane of pid {} was started without a pane host and cannot move",
                self.pid
            ));
        }
        let left = match drain_until {
            Some(until) if !self.at_end() => until.saturating_duration_since(Instant::now()),
            _ => Duration::ZERO,
        };
        if left.is_zero() {
            return Ok(fds);
        }
        // Ended with output still unread: read on to its end, then stop
        // again. Input stays where it is.
        self.open_gates(false);
        self.wake_reader();
        {
            let eof = lock(&self.shared.eof);
            let _ = self
                .shared
                .eof_cv
                .wait_timeout_while(eof, left, |done| !*done);
        }
        self.stop(Instant::now() + QUIESCE_WAIT)?;
        Ok(None)
    }

    /// The end of the program's output was read and parsed.
    fn at_end(&self) -> bool {
        *lock(&self.shared.eof)
    }

    /// The descriptors of a program that runs. For one that has ended:
    /// none, and until when its last output is waited for.
    fn program(&self) -> (Option<PtyHandover>, Option<Instant>) {
        if let Some((_, at)) = *lock(&self.exit) {
            return (None, Some(at + EXIT_DRAIN));
        }
        match self.control.handover() {
            Ok(fds) => (Some(fds), None),
            // The PTY was closed here (`terminate`), this kernel has no
            // pidfds, or (Windows) no pane host keeps the pane: nothing to
            // give and nothing to wait for.
            Err(PtyError::Io(e)) if e.kind() == io::ErrorKind::NotConnected => (None, None),
            Err(PtyError::Unsupported(_)) => {
                // Windows: a running program that no pane host keeps. It
                // is not given away as if it had ended: the quiesce says
                // that it cannot move.
                #[cfg(windows)]
                self.not_movable();
                (None, None)
            }
            // Ended this instant: the waiter has not said so yet.
            Err(_) => (None, Some(Instant::now() + EXIT_DRAIN)),
        }
    }

    /// Closes the gates and waits for the reader, the parser and the
    /// writer to come to rest.
    fn stop(&self, deadline: Instant) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        *lock(&self.barrier) = Some(tx);
        self.read_gate.pause();
        self.write_gate.pause();
        self.wake_reader();
        self.wake_writer();
        // The reader stops at the gate and sends the barrier through the
        // parser. A reader that already reached end of output sends none:
        // the parser then finishes on its own and marks the end.
        loop {
            if *lock(&self.shared.eof) {
                break;
            }
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(()) => break,
                Err(_) if Instant::now() >= deadline => {
                    return Err(format!("pane of pid {} did not stop reading", self.pid));
                }
                Err(RecvTimeoutError::Timeout) => {}
                // The barrier was dropped unanswered (the parser ended
                // first): the end of output follows.
                Err(RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        lock(&self.barrier).take();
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
        Ok(())
    }

    /// Opens both gates and wakes whoever waits at them. The gates of a
    /// pane that was ended stay closed.
    fn open(&self) {
        lock(&self.barrier).take();
        self.open_gates(true);
        self.wake_reader();
        self.wake_writer();
    }

    /// Opens the read gate, and the write gate too if `write`, unless the
    /// pane was ended. Under the `ended` lock: an ending that fell between
    /// the steps of an opening could have its wake taken away by them, and
    /// the reader or the writer would then wait in `poll` for good, with
    /// its copy of the PTY open.
    fn open_gates(&self, write: bool) {
        let ended = lock(&self.ended);
        if *ended {
            return;
        }
        self.read_gate.resume();
        if write {
            self.write_gate.resume();
        }
    }

    // Both wakes notify under the waiter's lock: it may be between its
    // check and its wait.
    fn wake_reader(&self) {
        drop(lock(&self.park));
        self.park_cv.notify_all();
    }

    fn wake_writer(&self) {
        drop(lock(&self.input));
        self.input_cv.notify_all();
        self.wake_pacing();
    }

    /// Wakes a writer that waits for echo ([`Live::wait_echo`]): the write
    /// gate closed.
    fn wake_pacing(&self) {
        drop(lock(&self.shared.echo));
        self.shared.echo_cv.notify_all();
    }

    /// Waits until the echo of the expectation numbered `seq` was read
    /// and judged (`crate::echo::EchoLedger::echoed`), the write gate
    /// closed, or `until` came. The echo lock is held only to look: the
    /// parser takes it for every chunk, and it notifies after each chunk
    /// while this waits.
    fn wait_echo(&self, seq: u64, until: Instant) -> Paced {
        let mut echo = lock(&self.shared.echo);
        self.shared.echo_waiting.store(true, Ordering::SeqCst);
        let outcome = loop {
            if echo.ledger.echoed(seq) {
                break Paced::Echoed;
            }
            if self.write_gate.is_paused() {
                break Paced::Stopped;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break Paced::RanOut;
            }
            echo = self
                .shared
                .echo_cv
                .wait_timeout(echo, left)
                .map(|r| r.0)
                .unwrap_or_else(|e| e.into_inner().0);
        };
        self.shared.echo_waiting.store(false, Ordering::SeqCst);
        outcome
    }

    /// Opens the gates again: the pane reads and writes as before, input
    /// queued meanwhile is written in order, and an exit held back is
    /// reported. Does nothing on a pane that is not quiesced or was
    /// released. Never waits for the pane's threads.
    pub fn resume(&self) {
        let mut quiet = lock(&self.quiet);
        if self.is_handed() {
            return;
        }
        self.open();
        *quiet = false;
        self.quiet_cv.notify_all();
    }

    /// The pane belongs to another process now: the program is never
    /// signalled from here, this side's copies of the PTY are closed, the
    /// threads end and no exit is reported. Never waits for the pane's
    /// threads. Bytes read but not yet parsed are lost to the next owner
    /// unless the pane was quiesced ([`Live::quiesce`]) first.
    pub fn handed(&self) {
        let _quiet = lock(&self.quiet);
        self.hand();
    }

    /// [`Live::handed`] for a quiesced pane only.
    fn release(&self) -> Result<(), String> {
        let quiet = lock(&self.quiet);
        if self.is_handed() {
            return Ok(());
        }
        if !*quiet {
            return Err(format!("pane of pid {} is not quiesced", self.pid));
        }
        self.hand();
        Ok(())
    }

    /// With the `quiet` lock held.
    fn hand(&self) {
        self.handed.store(true, Ordering::Release);
        self.control.release();
        // Released, so this signals nothing: it closes the control's copy
        // of the PTY. A copy left open in a process that lives on would
        // keep the program from ever seeing its terminal go away.
        self.control.terminate();
        // A reader or writer waiting in `poll` returns.
        self.read_gate.pause();
        self.write_gate.pause();
        lock(&self.input).done = true;
        self.input_cv.notify_all();
        self.wake_pacing();
        self.wake_reader();
        self.quiet_cv.notify_all();
    }

    fn is_handed(&self) -> bool {
        self.handed.load(Ordering::Acquire)
    }

    /// Ends the pane for good, unless it was released: hangs the program
    /// up and makes the reader and the writer end, so that every copy of
    /// the PTY this process holds for the pane closes. A program that
    /// ignores the signal then loses its terminal all the same and reads
    /// the end of its input. Output not read by now is dropped, input not
    /// written is dropped; chunks already read are still parsed, and the
    /// exit is reported when the program ends.
    ///
    /// Takes no lock that is held for long: a quiesce in progress on
    /// another thread does not hold it up. Idempotent.
    fn end(&self) {
        if self.is_handed() {
            return;
        }
        // The signal, and the control's copy of the PTY.
        self.control.terminate();
        {
            // A reader or writer waiting in `poll` returns; the gates
            // never open again ([`Live::open_gates`]).
            let mut ended = lock(&self.ended);
            *ended = true;
            self.read_gate.pause();
            self.write_gate.pause();
        }
        lock(&self.input).done = true;
        self.input_cv.notify_all();
        self.wake_pacing();
        self.wake_reader();
    }

    fn is_ended(&self) -> bool {
        *lock(&self.ended)
    }

    /// Queues bytes for the writer.
    fn push(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let mut input = lock(&self.input);
        if input.done {
            return;
        }
        self.shared.queued.fetch_add(bytes.len(), Ordering::AcqRel);
        input.queue.push_back(bytes);
        drop(input);
        self.input_cv.notify_all();
    }

    #[cfg(test)]
    fn note_thread(&self) {
        #[cfg(target_os = "linux")]
        if let Ok(p) = std::fs::read_link("/proc/thread-self") {
            lock(&self.thread_paths).push(std::path::Path::new("/proc").join(p));
        }
    }
}

/// The [`PaneSource`] of a local PTY pane.
pub struct HandoverSource(Arc<Live>);

impl PaneSource for HandoverSource {
    fn write(&self, bytes: Vec<u8>) {
        self.0.push(bytes);
    }

    fn resize(&self, size: WinSize) {
        *lock(&self.0.size) = size;
        let _ = self.0.control.resize(size);
    }

    fn terminate(&self) {
        self.0.end();
    }

    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }

    fn process_id(&self) -> Option<u32> {
        Some(self.0.pid)
    }
}

impl Drop for HandoverSource {
    /// The pane and every input handle are gone: unless it was released,
    /// the pane is ended as `terminate` ends it, quiesced or not, so the
    /// program is hung up and the last copy of its terminal held here
    /// closes.
    fn drop(&mut self) {
        let l = &self.0;
        let mut quiet = lock(&l.quiet);
        if l.is_handed() {
            return;
        }
        l.end();
        if *quiet {
            // Nobody is left to resume it: the waiter must not hold the
            // exit back for good.
            *quiet = false;
            l.quiet_cv.notify_all();
        }
    }
}

impl Pane {
    /// Stops reading the program's output and writing its input without
    /// closing anything ([`Live::quiesce`]), so the pane can be given to
    /// another process: the returned [`Quiet`] holds the descriptors to
    /// send and the input not yet written. Waits for the pane's threads,
    /// usually a few milliseconds and at most [`QUIESCE_WAIT`] (and for
    /// the last output of a program that has just ended, at most
    /// [`EXIT_DRAIN`]); the caller must not hold the terminal lock.
    /// [`UNSUPPORTED`] for a pane that is not a local PTY.
    pub fn handover_quiesce(&self) -> Result<Quiet, String> {
        self.gated()?.quiesce()
    }

    /// Undoes [`Pane::handover_quiesce`] ([`Live::resume`]): the pane
    /// reads and writes again. Does not wait. [`UNSUPPORTED`] for a pane
    /// that is not a local PTY.
    pub fn handover_resume(&self) -> Result<(), String> {
        self.gated()?.resume();
        Ok(())
    }

    /// Gives the quiesced pane away ([`Live::handed`]): from now on it
    /// never signals the program, reports no exit, and dropping it does
    /// nothing to the program. Does not wait. An error for a pane that is
    /// not quiesced, [`UNSUPPORTED`] for one that is not a local PTY.
    pub fn handover_release(&self) -> Result<(), String> {
        self.gated()?.release()
    }

    fn gated(&self) -> Result<&Arc<Live>, String> {
        self.gated.as_ref().ok_or_else(|| UNSUPPORTED.to_owned())
    }
}

/// A local pane's hand-over controls for a thread that does not own the
/// pane (a `Pane` belongs to the UI thread; quiescing waits and a snapshot
/// of a long history takes time). It keeps the pane's engine and state
/// alive but not its source: dropping the pane still hangs the program up
/// unless the pane was released.
#[derive(Clone)]
pub struct HandoverHandle {
    live: Arc<Live>,
    terminal: Arc<Mutex<Terminal>>,
    stream: Option<Arc<StreamTap>>,
    launch: super::PaneLaunch,
}

impl std::fmt::Debug for HandoverHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandoverHandle")
            .field("live", &self.live)
            .finish_non_exhaustive()
    }
}

impl HandoverHandle {
    /// The program's process id.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.live.pid()
    }

    /// The PTY size last applied.
    #[must_use]
    pub fn size(&self) -> WinSize {
        self.live.size()
    }

    /// How the pane was started.
    #[must_use]
    pub fn launch(&self) -> &super::PaneLaunch {
        &self.launch
    }

    /// [`Live::movable`].
    #[must_use]
    pub fn movable(&self) -> bool {
        self.live.movable()
    }

    /// [`Live::exit`].
    #[must_use]
    pub fn exit(&self) -> Option<ExitStatus> {
        self.live.exit()
    }

    /// [`Pane::handover_quiesce`].
    pub fn quiesce(&self) -> Result<Quiet, String> {
        self.live.quiesce()
    }

    /// [`Pane::handover_resume`].
    pub fn resume(&self) {
        self.live.resume();
    }

    /// [`Pane::handover_release`].
    pub fn release(&self) -> Result<(), String> {
        self.live.release()
    }

    /// [`Live::handed`]: the pane never signals its program again,
    /// quiesced or not.
    pub fn handed(&self) {
        self.live.handed();
    }

    /// [`Pane::snapshot`], for a quiesced pane.
    #[must_use]
    pub fn snapshot(
        &self,
        options: &crabitty_vt_core::snapshot::SaveOptions,
    ) -> (
        crabitty_vt_core::snapshot::SavedState,
        crabitty_vt_core::EngineParams,
        u64,
    ) {
        let t = lock(&self.terminal);
        let seq = self.stream.as_ref().map_or(0, |s| s.head());
        (t.save_state(options), t.engine_params(), seq)
    }
}

impl Pane {
    /// The pane's hand-over controls for another thread
    /// ([`HandoverHandle`]). [`UNSUPPORTED`] for a pane that is not a
    /// local PTY.
    pub fn handover_handle(&self) -> Result<HandoverHandle, String> {
        Ok(HandoverHandle {
            live: self.gated()?.clone(),
            terminal: self.terminal.clone(),
            stream: self.stream.clone(),
            launch: self.launch.clone(),
        })
    }
}

/// A gate with the system's wake-up ([`Gate::new`]), or in tests run
/// through `with_pipe_gate` the pipe that systems without an `eventfd`
/// use, so Linux runs that code too.
fn new_gate() -> io::Result<Gate> {
    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    if PIPE_GATE.with(std::cell::Cell::get) {
        return Gate::with_pipe();
    }
    Gate::new()
}

// Linux and Android only: elsewhere `Gate::new` is the pipe already.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
thread_local! {
    /// Panes started on this thread wake their gates through a pipe.
    static PIPE_GATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tests: runs `test` with every pane it starts on this thread woken
/// through a pipe ([`Gate::with_pipe`]), as on macOS.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
pub(crate) fn with_pipe_gate(test: impl FnOnce()) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            PIPE_GATE.with(|p| p.set(false));
        }
    }
    PIPE_GATE.with(|p| p.set(true));
    let _reset = Reset;
    test();
}

/// Starts the threads of a pane over `pty` and returns the pane with its
/// shared state. `ring`: the record ring of a streamed pane. `size` is the
/// PTY's size now; `prelude` is parsed before the program's first output
/// ([`PaneInput::feed_prelude`]); `pending` is input an earlier owner had
/// not written yet, written first.
pub fn start(
    pty: crabitty_pty::Pty,
    terminal: Terminal,
    waker: Arc<dyn Waker>,
    ring: Option<RingConfig>,
    size: WinSize,
    prelude: &[u8],
    pending: Vec<u8>,
) -> io::Result<(Pane, Arc<Live>)> {
    let crabitty_pty::Pty {
        reader,
        writer,
        control,
        child,
    } = pty;
    let pid = child.id();
    // Gated reads and writes must not block: a program that does not read
    // its input would otherwise hold up a pause.
    reader.set_nonblocking()?;
    let shared = Arc::new(Shared::default());
    let live = Arc::new(Live {
        pid,
        control,
        shared: shared.clone(),
        read_gate: new_gate()?,
        write_gate: new_gate()?,
        input: Mutex::new(Input::default()),
        input_cv: Condvar::new(),
        park: Mutex::new(()),
        park_cv: Condvar::new(),
        barrier: Mutex::new(None),
        quiet: Mutex::new(false),
        quiet_cv: Condvar::new(),
        handed: AtomicBool::new(false),
        movable: AtomicBool::new(true),
        ended: Mutex::new(false),
        exit: Mutex::new(None),
        size: Mutex::new(size),
        paces_echo: paces_echo(),
        paced: AtomicU64::new(0),
        pace_ran_out: AtomicU64::new(0),
        #[cfg(test)]
        threads: Mutex::new(Vec::new()),
        #[cfg(all(test, target_os = "linux"))]
        thread_paths: Mutex::new(Vec::new()),
    });
    live.push(pending);
    let source: Arc<dyn PaneSource> = Arc::new(HandoverSource(live.clone()));
    let replies = {
        let live = live.clone();
        Box::new(move |bytes: Vec<u8>| {
            if live.shared.queued.load(Ordering::Acquire) > MAX_QUEUED_REPLY_BYTES {
                return;
            }
            live.push(bytes);
        })
    };
    let (mut pane, mut input) = Pane::assemble(
        terminal,
        source,
        shared,
        waker,
        replies,
        ring.map(|r| Arc::new(StreamTap::new(r))),
    );
    pane.gated = Some(live.clone());
    // Before the parser thread exists: whatever the program prints first
    // lands below the prelude.
    input.feed_prelude(prelude);

    let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
        let thread = std::thread::Builder::new().name(name.into()).spawn(f)?;
        #[cfg(test)]
        lock(&live.threads).push(thread);
        #[cfg(not(test))]
        drop(thread);
        Ok::<(), io::Error>(())
    };
    {
        let live = live.clone();
        spawn("pane-writer", Box::new(move || writer_loop(&live, writer)))?;
    }
    let exit_events = input.events.clone();
    let exit_waker = input.waker.clone();
    // Reader → parser: filled buffers one way, empty ones back.
    let (to_parser, from_reader) = mpsc::sync_channel::<ToParser>(READ_BUFFERS);
    let (empty_tx, empty_rx) = mpsc::sync_channel::<Vec<u8>>(READ_BUFFERS);
    for _ in 0..READ_BUFFERS {
        let _ = empty_tx.send(vec![0u8; READ_BUFFER_BYTES]);
    }
    {
        let live = live.clone();
        spawn(
            "pane-read",
            Box::new(move || reader_loop(&live, reader, &to_parser, &empty_rx)),
        )?;
    }
    {
        let live = live.clone();
        spawn(
            "pane-io",
            Box::new(move || parser_loop(&live, &mut input, &from_reader, &empty_tx)),
        )?;
    }
    {
        // Weak: a pane that was dropped or released keeps nothing but this
        // thread, which then only reaps the program.
        let live = Arc::downgrade(&live);
        spawn(
            "pane-waiter",
            Box::new(move || waiter_loop(&live, child, &exit_events, &*exit_waker)),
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
    #[cfg(test)]
    live.note_thread();
    // A buffer kept across a stop at the gate.
    let mut kept: Option<Vec<u8>> = None;
    loop {
        let mut buf = match kept.take() {
            Some(b) => b,
            None => match empty.recv() {
                Ok(b) => b,
                Err(_) => return,
            },
        };
        match reader.read_gated(&mut buf, &live.read_gate) {
            // Dropping `tx` tells the parser: end of output.
            Ok(Gated::Done(0)) => return,
            Ok(Gated::Done(n)) => {
                // The stream position the writer anchors expected echo to
                // (`crate::echo`): counted here, before the parser sees
                // the bytes.
                live.shared.echo_read(n);
                if tx.send(ToParser::Data(buf, n, Instant::now())).is_err() {
                    return;
                }
            }
            Ok(Gated::Paused) => {
                kept = Some(buf);
                if !park(live, tx) {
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

/// The reader at a closed gate: passes a waiting barrier on to the parser,
/// then waits for the gate to open. `false`: the pane was released or ended
/// (or its parser is gone), the reader ends and its copy of the PTY closes.
/// A quiesce that waits for its barrier then gets the parser's end instead.
fn park(live: &Live, tx: &SyncSender<ToParser>) -> bool {
    let mut parked = lock(&live.park);
    loop {
        if live.is_handed() || live.is_ended() {
            return false;
        }
        let barrier = lock(&live.barrier).take();
        if let Some(b) = barrier {
            // Not under the lock: the parser's queue may be full.
            drop(parked);
            if tx.send(ToParser::Barrier(b)).is_err() {
                return false;
            }
            parked = lock(&live.park);
            continue;
        }
        if !live.read_gate.is_paused() {
            return true;
        }
        parked = live
            .park_cv
            .wait(parked)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

fn parser_loop(
    live: &Live,
    input: &mut PaneInput,
    rx: &Receiver<ToParser>,
    empty: &SyncSender<Vec<u8>>,
) {
    #[cfg(test)]
    live.note_thread();
    while let Ok(m) = rx.recv() {
        match m {
            ToParser::Data(buf, n, at) => {
                if !live.is_handed() {
                    input.feed_read_at(&buf[..n], at);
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
            }
        }
    }
    input.end_of_output();
    // A quiesce that began as the output ended waits for this end.
    let barrier = lock(&live.barrier).take();
    if let Some(b) = barrier {
        let _ = b.send(());
    }
}

/// Whether the writer tells the pane's echo ledger what it writes
/// (`crate::echo`). Linux and macOS: the terminal echoes a key when it
/// arrives, while its echo flag is on, so keys typed ahead of a prompt
/// that hides typing are echoed before the prompt turns echo off. Windows:
/// the console echoes typed keys only inside a line-mode read by a
/// program that asked for echo, and keys typed ahead wait unshown in its
/// input buffer; what it shows there cannot be told apart from output,
/// and its mode cannot be read from this side of the pane, so nothing is
/// marked and nothing is left out.
const MARKS_ECHO: bool = cfg!(unix);

/// Most bytes written in one call while the writer marks echo: each piece
/// is told to the ledger before it is written (its echo can be read and
/// parsed before the write call returns), so a long paste becomes pieces
/// whose echo the ledger follows one by one, as the terminal echoes them
/// (Linux writes echo in pieces of at most 256 bytes).
const ECHO_PIECE: usize = 256;

/// Whether the writer, while it marks echo, waits for the echo of each
/// piece of a paste to be read before it writes the next piece. macOS
/// loses echo when output is not read as fast as it comes (a run showed
/// runs of a 10 KiB paste's echo missing from the stream, so from the
/// screen too): with the echo of one piece read before the next is
/// written, at most one piece of echo waits to be read. The terminal
/// echoes a piece as it takes it, and a program takes a paste no faster
/// than it reads it, so the wait is the reader's own delay. Linux writes
/// on at once: a run showed the echo of a 10 KiB paste whole twenty times
/// in a row. Windows marks nothing.
const PACES_ECHO: bool = cfg!(target_os = "macos");

/// The longest the writer waits for the echo of one piece
/// ([`PACES_ECHO`]). The first wait that runs out ends the waiting for
/// the rest of the input that waits to be written: a program whose echo
/// does not come as the ledger expects it (one that reads in raw mode
/// with the echo flag on, for one) must not turn a large paste into
/// minutes.
const PACE_WAIT: Duration = Duration::from_millis(200);

/// Whether a pane started now paces its writer: [`PACES_ECHO`], and in
/// tests also where `with_paced_echo` asks for it.
fn paces_echo() -> bool {
    #[cfg(all(test, unix))]
    if PACED_ECHO.with(std::cell::Cell::get) {
        return true;
    }
    PACES_ECHO
}

#[cfg(all(test, unix))]
thread_local! {
    /// Panes started on this thread pace their writer as on macOS.
    static PACED_ECHO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tests: runs `test` with every pane it starts on this thread pacing its
/// writer ([`PACES_ECHO`]), so that Linux runs that code too.
#[cfg(all(test, unix))]
pub(crate) fn with_paced_echo(test: impl FnOnce()) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            PACED_ECHO.with(|p| p.set(false));
        }
    }
    PACED_ECHO.with(|p| p.set(true));
    let _reset = Reset;
    test();
}

#[cfg(all(test, unix))]
impl Pane {
    /// Tests: how many pieces the writer waited for the echo of and saw it
    /// read, and how many waits ran out ([`PACES_ECHO`]).
    pub(crate) fn echo_pacing(&self) -> (u64, u64) {
        let Some(live) = &self.gated else {
            return (0, 0);
        };
        let waited = live.paced.load(Ordering::Relaxed);
        (waited, live.pace_ran_out.load(Ordering::Relaxed))
    }
}

/// What a wait for the echo of a piece came to ([`Live::wait_echo`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Paced {
    /// The echo was read.
    Echoed,
    /// [`PACE_WAIT`] passed first.
    RanOut,
    /// The write gate closed (a quiesce, a hand-over, the end): the next
    /// write stops there.
    Stopped,
}

/// A piece told to the ledger with echo off in the reading before its
/// write, kept until all of it is written: if a reading after a write of
/// it has echo on (the program turned echo on in the instant of the
/// write), the same bytes are told again with both readings, which
/// replaces the first telling (`crate::echo`).
struct Again {
    bytes: Vec<u8>,
    before: Option<EchoModes>,
    anchor: u64,
}

impl Drop for Again {
    // Typed while echo was off: likely a password.
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.bytes);
    }
}

/// The writer's side of marking echo ([`MARKS_ECHO`]) and of pacing
/// ([`PACES_ECHO`]).
#[derive(Default)]
struct EchoMarks {
    /// The terminal's echo settings last read (macOS answers nothing until
    /// the program's side of the terminal is open: the last answer
    /// stands).
    last: Option<EchoModes>,
    /// Bytes at the start of the queue's first buffer that were told to
    /// the ledger before a closed gate stopped the write.
    carried: usize,
    /// The piece being written, told with echo off ([`Again`]).
    again: Option<Again>,
    /// The number of the expectation of the piece being written.
    seq: Option<u64>,
    /// This pane paces its writer ([`paces_echo`]).
    paces: bool,
    /// A wait ran out: no more waits until the input that waits to be
    /// written has all been written.
    gave_up: bool,
    /// The expectation of the last piece written whole, and until when
    /// the next piece waits for its echo.
    waiting: Option<(u64, Instant)>,
}

impl EchoMarks {
    fn modes(&mut self, t: &impl WriteTarget) -> Option<EchoModes> {
        if let Some(m) = t.echo_modes() {
            self.last = Some(m);
        }
        self.last
    }

    /// Before a new piece is told: waits, where the writer paces, for the
    /// echo of the piece written before it to be read.
    fn pace(&mut self, t: &impl WriteTarget) {
        let Some((seq, until)) = self.waiting.take() else {
            return;
        };
        if self.gave_up {
            return;
        }
        let outcome = t.wait_echo(seq, until);
        if outcome == Paced::RanOut {
            self.gave_up = true;
        }
        t.paced(outcome);
    }

    /// After a write of the piece being written; `whole`: all of it is
    /// written now.
    fn wrote(&mut self, t: &impl WriteTarget, whole: bool) {
        if self.again.is_some() {
            let after = self.modes(t);
            if after.is_some_and(|m| m.echo) {
                if let Some(a) = self.again.take() {
                    self.seq = t.tell(&a.bytes, a.before, after, a.anchor);
                }
            } else if whole {
                self.again = None;
            }
        }
        if whole
            && let Some(seq) = self.seq.take()
            && self.paces
            && !self.gave_up
        {
            self.waiting = Some((seq, t.now() + PACE_WAIT));
        }
    }
}

/// The earliest output position at which the echo of a write made now can
/// appear: the bytes read so far, then the bytes waiting to be read (in
/// that order, so a read in between can only make it smaller, which is
/// the safe side). macOS cannot tell what waits ([`PtyWriter::unread_output`]
/// is `None`): the bytes read so far alone.
fn echo_anchor(live: &Live, writer: &PtyWriter) -> u64 {
    let read = live.shared.echo_read_so_far();
    read + u64::from(writer.unread_output().unwrap_or(0))
}

/// What the writer does around its writes: the pane's terminal and ledger
/// ([`PaneWriter`]), or in tests a script, so that [`write_buffer`] runs
/// without a terminal.
trait WriteTarget {
    /// Whether the writer marks echo now ([`MARKS_ECHO`], a recording or
    /// a capture on, the switch on).
    fn marking(&self) -> bool;
    /// The terminal's echo settings now; `None` where they could not be
    /// read.
    fn echo_modes(&self) -> Option<EchoModes>;
    /// [`echo_anchor`].
    fn anchor(&self) -> u64;
    /// Tells the ledger of a write (`crate::echo::EchoLedger::written`):
    /// the number of the expectation it added, if any.
    fn tell(
        &self,
        bytes: &[u8],
        before: Option<EchoModes>,
        after: Option<EchoModes>,
        anchor: u64,
    ) -> Option<u64>;
    /// One gated write.
    fn write(&mut self, bytes: &[u8]) -> io::Result<Gated>;
    /// [`Live::wait_echo`].
    fn wait_echo(&self, seq: u64, until: Instant) -> Paced;
    /// What a wait came to, for the tests that count them.
    fn paced(&self, outcome: Paced);
    /// The time now.
    fn now(&self) -> Instant;
}

/// The writer's [`WriteTarget`]: the pane's terminal and its ledger.
struct PaneWriter<'a> {
    live: &'a Live,
    writer: PtyWriter,
}

impl WriteTarget for PaneWriter<'_> {
    fn marking(&self) -> bool {
        MARKS_ECHO && self.live.shared.echo_wanted()
    }

    fn echo_modes(&self) -> Option<EchoModes> {
        self.writer.echo_modes()
    }

    fn anchor(&self) -> u64 {
        echo_anchor(self.live, &self.writer)
    }

    fn tell(
        &self,
        bytes: &[u8],
        before: Option<EchoModes>,
        after: Option<EchoModes>,
        anchor: u64,
    ) -> Option<u64> {
        self.live.shared.echo_written(bytes, before, after, anchor)
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<Gated> {
        let wrote = self.writer.write_gated(bytes, &self.live.write_gate);
        if let Ok(Gated::Done(n)) = &wrote {
            self.live.shared.queued.fetch_sub(*n, Ordering::AcqRel);
        }
        wrote
    }

    fn wait_echo(&self, seq: u64, until: Instant) -> Paced {
        self.live.wait_echo(seq, until)
    }

    fn paced(&self, outcome: Paced) {
        let n = match outcome {
            Paced::Echoed => &self.live.paced,
            Paced::RanOut => &self.live.pace_ran_out,
            Paced::Stopped => return,
        };
        n.fetch_add(1, Ordering::Relaxed);
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// How the writing of one buffer ended ([`write_buffer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wrote {
    /// All of it is written.
    All,
    /// The write gate closed after this many bytes.
    Paused(usize),
    /// The program stopped reading after this many bytes.
    Failed(usize),
}

/// Writes `buf`: whole while echo is not marked; while it is, in pieces of
/// at most [`ECHO_PIECE`] bytes, each told to the ledger before it is
/// written, and (where the writer paces) each after the echo of the one
/// before it was read.
fn write_buffer(t: &mut impl WriteTarget, marks: &mut EchoMarks, buf: &[u8]) -> Wrote {
    let mut at = 0;
    // Bytes of `buf` told to the ledger (a buffer put back at a closed
    // gate keeps what was told of it).
    let mut told = std::mem::take(&mut marks.carried).min(buf.len());
    while at < buf.len() {
        // Marking (`crate::echo`): the settings and the position are read
        // before the write and the piece is told to the ledger then,
        // because its echo can be read and parsed before the write call
        // returns; the settings are read again after it.
        let marking = t.marking();
        if !marking {
            // Nothing is told while nothing is marked.
            marks.again = None;
        }
        let end = if !marking {
            buf.len()
        } else if told > at {
            // The rest of a piece told before (a short write, or a buffer
            // put back at a closed gate) is written alone: a telling again
            // must be of the same bytes as the first, or the ledger takes
            // it for new bytes and the line it follows holds the first
            // bytes twice.
            told
        } else {
            (at + ECHO_PIECE).min(buf.len())
        };
        if marking && told <= at {
            marks.pace(&*t);
            let modes = marks.modes(&*t);
            let anchor = t.anchor();
            let piece = &buf[at..end];
            marks.seq = t.tell(piece, modes, None, anchor);
            marks.again = if modes.is_some_and(|m| m.echo) {
                None
            } else {
                Some(Again {
                    bytes: piece.to_vec(),
                    before: modes,
                    anchor,
                })
            };
            told = end;
        }
        match t.write(&buf[at..end]) {
            Ok(Gated::Done(n)) => {
                at += n;
                if marking {
                    marks.wrote(&*t, at >= told);
                }
            }
            Ok(Gated::Paused) => {
                // What of the rest the ledger was told stays told.
                marks.carried = told.saturating_sub(at);
                return Wrote::Paused(at);
            }
            Err(_) => return Wrote::Failed(at),
        }
    }
    Wrote::All
}

fn writer_loop(live: &Live, writer: PtyWriter) {
    #[cfg(test)]
    live.note_thread();
    let queued = &live.shared.queued;
    let mut target = PaneWriter { live, writer };
    let mut marks = EchoMarks {
        paces: live.paces_echo,
        ..EchoMarks::default()
    };
    loop {
        let (buf, idle) = {
            let mut input = lock(&live.input);
            let mut idle = false;
            loop {
                if input.done {
                    // Nothing more is written: drop what waits so the
                    // counter stays right.
                    let left: usize = input.queue.drain(..).map(|b| b.len()).sum();
                    queued.fetch_sub(left, Ordering::AcqRel);
                    return;
                }
                if !live.write_gate.is_paused()
                    && let Some(b) = input.queue.pop_front()
                {
                    input.busy = true;
                    break (b, idle);
                }
                // All of the input was written: what comes next is new
                // input, not the rest of a paste.
                idle |= input.queue.is_empty();
                // Every change the writer waits for (input, the gate
                // opening, the stop) notifies under the lock: no poll.
                input = live
                    .input_cv
                    .wait(input)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        if idle {
            // New input after all of it was written: a wait that ran out
            // ended the waiting for the input of then only.
            marks.gave_up = false;
        }
        let wrote = write_buffer(&mut target, &mut marks, &buf);
        let mut input = lock(&live.input);
        input.busy = false;
        match wrote {
            Wrote::All => {}
            Wrote::Paused(at) => {
                // Stopped at the gate: the rest stays first in line.
                input.queue.push_front(buf[at..].to_vec());
            }
            Wrote::Failed(at) => {
                // The program stopped reading for good.
                queued.fetch_sub(buf.len() - at, Ordering::AcqRel);
                input.done = true;
            }
        }
        drop(input);
        live.input_cv.notify_all();
    }
}

fn waiter_loop(
    live: &Weak<Live>,
    mut child: crabitty_pty::Child,
    events: &Sender<PaneEvent>,
    waker: &dyn Waker,
) {
    #[cfg(test)]
    if let Some(live) = live.upgrade() {
        live.note_thread();
    }
    // Reaps our own child, also after the pane was released.
    let status = child.wait().ok();
    let Some(live) = live.upgrade() else {
        return;
    };
    if live.is_handed() {
        return;
    }
    let known = status.unwrap_or(ExitStatus {
        code: None,
        signal: None,
    });
    *lock(&live.exit) = Some((known, Instant::now()));
    loop {
        {
            // A quiesced pane is as its snapshot says until it is resumed
            // or released: the exit waits.
            let mut quiet = lock(&live.quiet);
            while *quiet && !live.is_handed() {
                quiet = live
                    .quiet_cv
                    .wait(quiet)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        if live.is_handed() {
            return;
        }
        {
            let eof = lock(&live.shared.eof);
            let _ = live
                .shared
                .eof_cv
                .wait_timeout_while(eof, EXIT_DRAIN, |done| !*done);
        }
        // Posted under the lock that orders the hand-over calls: never
        // while the pane is quiesced, never after it was released.
        let quiet = lock(&live.quiet);
        if live.is_handed() {
            return;
        }
        if !*quiet {
            let _ = events.send(PaneEvent::Exited(status));
            break;
        }
    }
    if !live.shared.wake_pending.swap(true, Ordering::AcqRel) {
        waker.wake();
    }
}

// The tests run real programs through `/bin/sh`: Unix only. A Windows
// pane is paused, given away and resumed by the window's hand-over test
// against a real daemon (`crates/gui/tests/handover.rs`).
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::PaneOptions;
    use crate::layout::PaneId;
    use crate::plugins::RecordSink;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU32;

    struct Quietly;
    impl Waker for Quietly {
        fn wake(&self) {}
    }

    /// A private home and private XDG folders for a test's program: a test
    /// must never read or write the real ones.
    struct Home(PathBuf);

    impl Home {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("gated-{}-{n}", std::process::id()));
            for sub in ["config", "data", "state", "cache", "run"] {
                std::fs::create_dir_all(dir.join(sub)).expect("private home");
            }
            Self(dir)
        }

        /// `/bin/sh -c script` with nothing of our environment.
        fn options(&self, script: &str) -> PaneOptions {
            self.sh(vec!["-c".into(), script.into()])
        }

        /// `/bin/sh` with nothing of our environment and no history file:
        /// a line a test types must never reach anyone's history.
        fn sh(&self, args: Vec<OsString>) -> PaneOptions {
            let var = |k: &str, v: PathBuf| (OsString::from(k), Some(v.into_os_string()));
            PaneOptions {
                command: crabitty_pty::Command {
                    program: "/bin/sh".into(),
                    args,
                    cwd: Some(self.0.clone()),
                    inherit_env: false,
                    env: vec![
                        var("PATH", "/usr/local/bin:/usr/bin:/bin".into()),
                        var("HOME", self.0.clone()),
                        var("HISTFILE", "/dev/null".into()),
                        var("XDG_CONFIG_HOME", self.0.join("config")),
                        var("XDG_DATA_HOME", self.0.join("data")),
                        var("XDG_STATE_HOME", self.0.join("state")),
                        var("XDG_CACHE_HOME", self.0.join("cache")),
                        var("XDG_RUNTIME_DIR", self.0.join("run")),
                    ],
                    ..Default::default()
                },
                size: WinSize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                engine: Default::default(),
            }
        }

        fn spawn(&self, script: &str) -> Pane {
            Pane::spawn_local(self.options(script), Arc::new(Quietly)).expect("spawn")
        }

        /// `script` with its output recorded from the first byte. A
        /// recording starts when it is switched on, so a program that
        /// printed before that would be missing from the tape: this one
        /// waits for a file that is made only once the tape is on.
        fn spawn_taped(&self, script: &str) -> (Pane, Arc<Tape>) {
            let gate = self.0.join("taped");
            let _ = std::fs::remove_file(&gate);
            let pane = self.spawn(&format!(
                "while [ ! -e taped ]; do sleep 0.02; done; {script}"
            ));
            let tape = Tape::on(&pane);
            std::fs::write(&gate, b"").expect("the start file");
            (pane, tape)
        }

        /// An interactive shell that ignores the hang-up signal and waits
        /// at its prompt, with its process id: only its terminal going
        /// away ends it.
        fn deaf_shell(&self) -> (Pane, u32) {
            let pane = Pane::spawn_local(self.sh(Vec::new()), Arc::new(Quietly)).expect("spawn");
            let tape = Tape::on(&pane);
            let pid = pane.process_id().expect("pid");
            pane.write(b"trap '' HUP\n".to_vec());
            // The marker is in the command's output only: the echo of the
            // typed line has the quotes and the sum as they were typed.
            pane.write(b"echo re\"\"ady-$((6*7))\n".to_vec());
            until("the shell to be ready", || {
                lock(&tape.bytes).windows(8).any(|w| w == b"ready-42")
            });
            assert!(runs(pid));
            (pane, pid)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Every byte the program wrote, as the pane read it.
    #[derive(Default)]
    struct Tape {
        bytes: Mutex<Vec<u8>>,
        /// Chunks that did not start where the one before ended.
        gaps: AtomicU32,
    }

    impl RecordSink for Tape {
        fn bytes(&self, _: PaneId, offset: u64, data: &[u8]) {
            let mut b = lock(&self.bytes);
            if offset != b.len() as u64 {
                self.gaps.fetch_add(1, Ordering::SeqCst);
            }
            b.extend_from_slice(data);
        }
    }

    impl Tape {
        fn on(pane: &Pane) -> Arc<Self> {
            let tape = Arc::new(Self::default());
            pane.set_record_output(PaneId(1), Some(tape.clone()));
            tape
        }

        fn len(&self) -> usize {
            lock(&self.bytes).len()
        }

        /// Waits until the tape ends with `end`; if it does not, says what
        /// the tape holds, so a failure shows what the program printed.
        #[track_caller]
        fn until_ends_with(&self, what: &str, end: &[u8]) {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !lock(&self.bytes).ends_with(end) {
                if Instant::now() >= deadline {
                    let b = lock(&self.bytes);
                    let tail = &b[b.len().saturating_sub(200)..];
                    panic!(
                        "timed out waiting for {what}: the tape holds {} bytes, {} gaps, and ends {:?}",
                        b.len(),
                        self.gaps.load(Ordering::SeqCst),
                        String::from_utf8_lossy(tail)
                    );
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[track_caller]
    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether the pane reported its program's exit (events before it are
    /// dropped).
    fn saw_exit(pane: &Pane) -> bool {
        while let Some(e) = pane.try_event() {
            if matches!(e, PaneEvent::Exited(_)) {
                return true;
            }
        }
        false
    }

    /// What `waitid` says, without reaping, of a pane's program (our
    /// child): `None` once it was reaped, else whether it has exited.
    /// No `/proc`, so the same on macOS.
    fn child_state(pid: u32) -> Option<bool> {
        use rustix::process::{Pid, WaitId, WaitIdOptions};
        let pid = i32::try_from(pid).ok().and_then(Pid::from_raw)?;
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        loop {
            match rustix::process::waitid(WaitId::Pid(pid), options) {
                Ok(status) => return Some(status.is_some()),
                Err(rustix::io::Errno::INTR) => {}
                Err(_) => return None,
            }
        }
    }

    /// Whether a quiesced pane gives its terminal's descriptors (Linux and
    /// macOS; elsewhere a quiesce is a pause and no more).
    const HANDS_OVER: bool = cfg!(any(target_os = "linux", target_os = "macos"));

    /// Whether a program whose last output is still unread in its terminal
    /// can finish ending (Linux); macOS keeps it in the exit until the
    /// output is read (seen as `ps` state `E`).
    const ENDS_WITH_OUTPUT_UNREAD: bool = cfg!(target_os = "linux");

    /// The process exists, running or not yet reaped.
    fn exists(pid: u32) -> bool {
        child_state(pid).is_some()
    }

    /// The process runs (it is neither gone nor waiting to be reaped).
    fn runs(pid: u32) -> bool {
        child_state(pid) == Some(false)
    }

    /// How long a program may take to end once its pane was ended.
    const ENDS_WITHIN: Duration = Duration::from_secs(10);

    /// Waits until the process is gone or only waits to be reaped.
    #[track_caller]
    fn ends_soon(pid: u32) {
        let deadline = Instant::now() + ENDS_WITHIN;
        while runs(pid) {
            assert!(
                Instant::now() < deadline,
                "the program still runs {ENDS_WITHIN:?} after its pane was ended"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The pane's threads that still run.
    fn threads_left(live: &Live) -> usize {
        lock(&live.threads)
            .iter()
            .filter(|t| !t.is_finished())
            .count()
    }

    #[test]
    fn quiesce_and_resume_under_a_flood_lose_and_repeat_no_byte() {
        const LINES: usize = 4000;
        let home = Home::new();
        // Echo off before the go, so the recording holds the program's
        // output only (the echo of typed keys is left out of recordings).
        let (pane, tape) = home.spawn_taped(&format!(
            "stty -echo; printf set; read go; i=0; while [ $i -lt {LINES} ]; do \
             printf '%06d:%0400d\\n' $i 0; i=$((i+1)); done"
        ));
        tape.until_ends_with("echo to be off", b"set");
        pane.write(b"go\n".to_vec());
        let mut expect = b"set".to_vec();
        for i in 0..LINES {
            expect.extend_from_slice(format!("{i:06}:{:0400}\r\n", 0).as_bytes());
        }

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut pauses = 0u32;
        let mut mid_flood = 0u32;
        loop {
            let quiet = pane.handover_quiesce().expect("quiesce");
            let at = tape.len();
            let digest = pane.lock().digest();
            std::thread::sleep(Duration::from_millis(3));
            assert_eq!(tape.len(), at, "a byte was read from a quiesced pane");
            assert_eq!(
                pane.lock().digest(),
                digest,
                "the engine of a quiesced pane moved"
            );
            if at > 4 && at < expect.len() {
                mid_flood += 1;
                assert_eq!(
                    quiet.fds.is_some(),
                    HANDS_OVER,
                    "a running program has descriptors where panes are handed over"
                );
            }
            drop(quiet);
            pane.handover_resume().expect("resume");
            pauses += 1;
            std::thread::sleep(Duration::from_millis(2));
            if saw_exit(&pane) {
                break;
            }
            assert!(Instant::now() < deadline, "the flood did not end");
        }
        assert!(
            mid_flood > 0,
            "no pause fell inside the flood ({pauses} pauses)"
        );
        assert_eq!(tape.gaps.load(Ordering::SeqCst), 0);
        let got = lock(&tape.bytes);
        assert_eq!(got.len(), expect.len(), "after {pauses} pauses");
        assert!(*got == expect, "the output differs after {pauses} pauses");
    }

    #[test]
    fn a_pane_whose_program_exited_quiesces_as_exited() {
        let home = Home::new();
        let pane = home.spawn("printf bye; exit 3");
        until("the exit", || saw_exit(&pane));
        let quiet = pane.handover_quiesce().expect("quiesce");
        assert!(quiet.fds.is_none());
        assert_eq!(quiet.exit.and_then(|e| e.code), Some(3));
        assert!(quiet.pending.is_empty());
        drop(quiet);
        pane.handover_resume().expect("resume");
        assert!(
            pane.lock()
                .grid()
                .active_row(0)
                .unwrap()
                .text()
                .starts_with("bye")
        );
        // Again, and given away as exited.
        let quiet = pane.handover_quiesce().expect("quiesce again");
        assert!(quiet.fds.is_none());
        pane.handover_release().expect("release");
        pane.handover_release().expect("release is idempotent");
        assert!(
            pane.handover_quiesce().is_err(),
            "a released pane does not quiesce"
        );
        pane.handover_resume()
            .expect("resume of a released pane does nothing");
    }

    #[test]
    fn an_exit_during_a_pause_is_reported_after_resume() {
        let home = Home::new();
        let pane = home.spawn("sleep 30");
        let pid = pane.process_id().expect("pid");
        let quiet = pane.handover_quiesce().expect("quiesce");
        assert_eq!(quiet.fds.is_some(), HANDS_OVER);
        assert!(quiet.exit.is_none());
        drop(quiet);
        pane.terminate();
        // Reaped by the waiter although the pane is quiesced.
        until("the program to end", || !exists(pid));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!saw_exit(&pane), "an exit was reported for a quiesced pane");
        pane.handover_resume().expect("resume");
        until("the exit", || saw_exit(&pane));
    }

    #[test]
    fn the_last_output_of_a_program_that_ended_is_read_before_the_pane_is_quiet() {
        let home = Home::new();
        // Less than the terminal holds unread: macOS takes 1024 bytes from
        // a program nobody reads (Linux several times that).
        let pane = home.spawn("sleep 0.3; printf '%0900d' 7; exit 3");
        let tape = Tape::on(&pane);
        let pid = pane.process_id().expect("pid");
        // Paused before the program writes: its output waits in the PTY
        // while it ends. Linux reaps it then. macOS does not let it finish
        // ending while its last output is unread: it stays in the exit
        // (`ps` state `E`) until the terminal is read, so there the pane
        // is resumed first and the program ends once its output is in.
        drop(pane.handover_quiesce().expect("quiesce"));
        if ENDS_WITH_OUTPUT_UNREAD {
            until("the program to end", || !exists(pid));
            assert_eq!(tape.len(), 0);
            pane.handover_resume().expect("resume");
        } else {
            std::thread::sleep(Duration::from_millis(600));
            assert_eq!(tape.len(), 0, "a byte was read from a quiesced pane");
            pane.handover_resume().expect("resume");
            until("the program to end", || !exists(pid));
            // It ended while the pane ran: its exit is reported then.
            until("the exit", || saw_exit(&pane));
        }
        // Given away as exited, the pane must hold everything the program
        // wrote (on Linux at once, before the reader can have read
        // anything).
        let quiet = pane.handover_quiesce().expect("quiesce again");
        assert!(quiet.fds.is_none());
        assert_eq!(quiet.exit.and_then(|e| e.code), Some(3));
        assert_eq!(tape.len(), 900, "output was left behind in the PTY");
        assert!(lock(&tape.bytes).ends_with(b"0007"));
        if ENDS_WITH_OUTPUT_UNREAD {
            assert!(!saw_exit(&pane), "an exit was reported for a quiesced pane");
            drop(quiet);
            pane.handover_resume().expect("resume");
            until("the exit", || saw_exit(&pane));
        } else {
            drop(quiet);
            pane.handover_resume().expect("resume");
        }
    }

    #[test]
    fn input_queued_during_a_pause_is_written_in_order_after_resume() {
        let home = Home::new();
        // Raw, so the terminal passes every byte through; the program
        // reads nothing for a while, so the writer stops in mid-buffer.
        // Echo is off before the go: the recording holds the program's
        // output only (the echo of typed keys is left out of recordings).
        let (pane, tape) = home.spawn_taped(
            "stty -echo; printf set; read go; stty raw -echo; printf ready; sleep 1; cat",
        );
        tape.until_ends_with("echo to be off", b"set");
        pane.write(b"go\n".to_vec());
        until("the program to be ready", || {
            lock(&tape.bytes).ends_with(b"ready")
        });
        let mut expect = lock(&tape.bytes).clone();
        assert_eq!(expect, b"setready");

        let pattern: Vec<u8> = (0..512 * 1024usize)
            .map(|i| b'!' + ((i * 31 + i / 97) % 90) as u8)
            .collect();
        for chunk in pattern.chunks(16 * 1024) {
            pane.write(chunk.to_vec());
        }
        std::thread::sleep(Duration::from_millis(100));
        let quiet = pane.handover_quiesce().expect("quiesce");
        let waiting = quiet.pending.len();
        assert!(waiting > 0, "the program read 512 KiB it never asked for");
        assert!(
            waiting < pattern.len(),
            "nothing was written before the pause"
        );
        assert!(
            pattern.ends_with(&quiet.pending),
            "pending is not the unwritten rest"
        );
        assert_eq!(pane.queued_input_bytes(), waiting);
        assert_eq!(pane.input_handle().queued(), waiting);
        drop(quiet);

        // More input during the pause: queued behind, not written.
        pane.write(b"<<one>>".to_vec());
        pane.input_handle().write(b"<<two>>".to_vec());
        let quiet = pane.handover_quiesce().expect("capture again");
        assert_eq!(quiet.pending.len(), waiting + 14);
        assert!(quiet.pending.ends_with(b"<<one>><<two>>"));
        assert_eq!(pane.queued_input_bytes(), waiting + 14);
        drop(quiet);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            pane.queued_input_bytes(),
            waiting + 14,
            "written while paused"
        );

        pane.handover_resume().expect("resume");
        expect.extend_from_slice(&pattern);
        expect.extend_from_slice(b"<<one>><<two>>");
        until("the input to come back", || tape.len() >= expect.len());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(tape.gaps.load(Ordering::SeqCst), 0);
        assert!(*lock(&tape.bytes) == expect, "the input arrived changed");
        assert_eq!(pane.queued_input_bytes(), 0);
        pane.terminate();
    }

    // Release gives the terminal to the next owner: Linux and macOS (a
    // Windows pane gives a claim on its host instead).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_released_pane_never_signals_its_program_and_still_reaps_it() {
        let home = Home::new();
        // Dropped after the release: the program runs on.
        let pane = home.spawn("sleep 30");
        let pid = pane.process_id().expect("pid");
        let mut quiet = pane.handover_quiesce().expect("quiesce");
        let fds = quiet.fds.take().expect("descriptors");
        assert_eq!(fds.pid, pid);
        drop(quiet);
        pane.handover_release().expect("release");
        pane.terminate();
        drop(pane);
        std::thread::sleep(Duration::from_millis(300));
        assert!(runs(pid), "the program of a released pane was ended");
        // The next owner closes the terminal. Ours were the last copies,
        // so the kernel hangs the program up; the waiter reaps it.
        drop(fds);
        until("the program to be reaped", || !exists(pid));

        // Kept after the release: no exit is reported.
        let pane = home.spawn("sleep 30");
        let pid = pane.process_id().expect("pid");
        let mut quiet = pane.handover_quiesce().expect("quiesce");
        let fds = quiet.fds.take().expect("descriptors");
        drop(quiet);
        pane.handover_release().expect("release");
        pane.write(b"ignored".to_vec());
        assert_eq!(pane.queued_input_bytes(), 0);
        drop(fds);
        until("the program to be reaped", || !exists(pid));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            pane.try_event().is_none(),
            "a released pane reported something"
        );
    }

    #[test]
    fn dropping_a_pane_that_was_not_released_hangs_its_program_up() {
        let home = Home::new();
        let pane = home.spawn("sleep 30");
        let pid = pane.process_id().expect("pid");
        assert!(runs(pid));
        drop(pane);
        until("the program to end", || !exists(pid));

        // Quiesced and never resumed: the same.
        let pane = home.spawn("sleep 30");
        let pid = pane.process_id().expect("pid");
        drop(pane.handover_quiesce().expect("quiesce"));
        drop(pane);
        until("the program to end", || !exists(pid));
    }

    #[test]
    fn an_ended_pane_closes_the_terminal_of_a_program_that_ignores_the_hang_up() {
        let home = Home::new();
        let (pane, pid) = home.deaf_shell();
        pane.terminate();
        ends_soon(pid);
        // The exit is reported as for any program that ends.
        until("the exit", || saw_exit(&pane));
        // Nothing is queued for a program that is gone.
        pane.write(b"late".to_vec());
        assert_eq!(pane.queued_input_bytes(), 0);
        // Ended, it has no terminal left to give away.
        let quiet = pane.handover_quiesce().expect("quiesce");
        assert!(quiet.fds.is_none());
    }

    #[test]
    fn a_dropped_pane_closes_the_terminal_of_a_program_that_ignores_the_hang_up() {
        let home = Home::new();
        let (pane, pid) = home.deaf_shell();
        drop(pane);
        ends_soon(pid);
    }

    #[test]
    fn a_quiesced_pane_that_is_ended_closes_the_terminal_too() {
        let home = Home::new();
        let (pane, pid) = home.deaf_shell();
        drop(pane.handover_quiesce().expect("quiesce"));
        pane.terminate();
        ends_soon(pid);
        // Reaped, and still quiesced: the exit waits for the resume.
        until("the program to be reaped", || !exists(pid));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!saw_exit(&pane), "an exit was reported for a quiesced pane");
        pane.handover_resume().expect("resume");
        until("the exit", || saw_exit(&pane));

        // Quiesced and dropped.
        let (pane, pid) = home.deaf_shell();
        drop(pane.handover_quiesce().expect("quiesce"));
        drop(pane);
        ends_soon(pid);
    }

    /// The fault of the blocking reader that Unix panes used before (and
    /// Windows still does): a program that ignores the hang-up kept its
    /// terminal open and the pane's threads waited for good, one leak per
    /// closed pane in a long-running service. Here the pane is closed as a
    /// window or the service closes one (ended, then dropped), and then:
    /// the program found its terminal gone and ended (so no copy of the
    /// master is open anywhere), the reader, parser, writer and waiter
    /// ended (the reader's and the writer's copies of the master closed with
    /// them), and nothing holds the pane's state any more, so its own copy
    /// of the master and its gates' wake-up descriptors are closed too.
    #[test]
    fn a_closed_pane_of_a_program_that_ignores_the_hang_up_leaves_no_thread_or_descriptor() {
        let home = Home::new();
        let (pane, pid) = home.deaf_shell();
        let live = pane.gated.clone().expect("a local pane");
        let threads = std::mem::take(&mut *lock(&live.threads));
        assert_eq!(
            threads.len(),
            4,
            "a reader, a parser, a writer and a waiter"
        );
        let state = Arc::downgrade(&live);
        drop(live);
        pane.terminate();
        drop(pane);
        ends_soon(pid);
        until("the program to be reaped", || !exists(pid));
        until("every thread of the pane to end", || {
            threads.iter().all(std::thread::JoinHandle::is_finished)
        });
        assert!(
            state.upgrade().is_none(),
            "the pane's state, its copy of the terminal and its gates are still held"
        );
    }

    #[test]
    fn an_ended_pane_stays_closed_whatever_pauses_and_resumes_it() {
        let home = Home::new();
        for round in 0..12u64 {
            // Deaf to the hang-up and never at its terminal: this program
            // outlives its pane, so only the pane's own threads show that
            // the terminal was closed here.
            let pane = home.spawn("read go; trap '' HUP; printf deaf; exec sleep 20");
            let tape = Tape::on(&pane);
            let live = pane.gated.clone().expect("a local pane");
            until("the pane's threads", || lock(&live.threads).len() == 4);
            pane.write(b"go\n".to_vec());
            until("the program to be deaf", || {
                lock(&tape.bytes).ends_with(b"deaf")
            });
            let handle = pane.handover_handle().expect("handle");
            let stop = Arc::new(AtomicBool::new(false));
            let pauses = {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        drop(handle.quiesce());
                        handle.resume();
                    }
                })
            };
            std::thread::sleep(Duration::from_micros(300 * round));
            pane.terminate();
            std::thread::sleep(Duration::from_millis(2));
            stop.store(true, Ordering::Release);
            pauses.join().expect("the pausing thread");
            // Long before the program ends by itself. The waiter stays,
            // to reap it.
            let deadline = Instant::now() + ENDS_WITHIN;
            while threads_left(&live) > 1 {
                assert!(
                    Instant::now() < deadline,
                    "the reader, the parser or the writer of an ended pane still runs"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn release_needs_a_quiesced_pane() {
        let home = Home::new();
        let pane = home.spawn("sleep 30");
        let pid = pane.process_id().expect("pid");
        assert!(pane.handover_release().is_err());
        pane.handover_resume()
            .expect("resume without a pause does nothing");
        assert!(runs(pid));
        drop(pane.handover_quiesce().expect("quiesce"));
        pane.handover_resume().expect("resume");
        assert!(pane.handover_release().is_err(), "resumed, so not quiesced");
        pane.terminate();
        until("the exit", || saw_exit(&pane));
    }

    #[test]
    fn a_pane_that_is_not_a_local_terminal_answers_unsupported() {
        struct Nothing;
        impl PaneSource for Nothing {
            fn write(&self, _: Vec<u8>) {}
            fn resize(&self, _: WinSize) {}
            fn terminate(&self) {}
            fn engine_role(&self) -> EngineRole {
                EngineRole::Owner
            }
        }
        let (pane, _input) = Pane::from_source(
            Terminal::new(Default::default()),
            Arc::new(Nothing),
            Arc::new(Quietly),
        );
        assert_eq!(pane.handover_quiesce().unwrap_err(), UNSUPPORTED);
        assert_eq!(pane.handover_resume().unwrap_err(), UNSUPPORTED);
        assert_eq!(pane.handover_release().unwrap_err(), UNSUPPORTED);
    }

    /// Voluntary context switches of each of the pane's threads: a thread
    /// that sleeps makes none.
    #[cfg(target_os = "linux")]
    fn switches(live: &Live) -> Vec<u64> {
        lock(&live.thread_paths)
            .iter()
            .map(|t| {
                let status = std::fs::read_to_string(t.join("status")).expect("thread status");
                status
                    .lines()
                    .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
                    .and_then(|n| n.trim().parse().ok())
                    .expect("voluntary_ctxt_switches")
            })
            .collect()
    }

    /// Linux only: the context switches come from `/proc`.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_idle_pane_makes_no_wake_ups() {
        let home = Home::new();
        let pane = home.spawn("sleep 30");
        let live = pane.gated.clone().expect("a local pane");
        until("the pane's threads", || lock(&live.thread_paths).len() == 4);
        // Running: the reader in `poll`, the others asleep.
        std::thread::sleep(Duration::from_millis(300));
        let before = switches(&live);
        std::thread::sleep(Duration::from_millis(700));
        let after = switches(&live);
        for (b, a) in before.iter().zip(&after) {
            assert!(
                a - b <= 1,
                "an idle pane woke up: {before:?} then {after:?}"
            );
        }
        // Quiesced: the reader parked.
        drop(pane.handover_quiesce().expect("quiesce"));
        std::thread::sleep(Duration::from_millis(100));
        let before = switches(&live);
        std::thread::sleep(Duration::from_millis(700));
        let after = switches(&live);
        for (b, a) in before.iter().zip(&after) {
            assert!(
                a - b <= 1,
                "a quiesced pane woke up: {before:?} then {after:?}"
            );
        }
        pane.handover_resume().expect("resume");
        pane.terminate();
    }

    /// The test switch really changes the wake-up: without it a Linux pane
    /// has two eventfd gates, with it two pipe gates.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_test_switch_gives_a_pane_pipe_gates() {
        let home = Home::new();
        let gates = |pane: &Pane| {
            let live = pane.gated.clone().expect("a local pane");
            format!("{:?} {:?}", live.read_gate, live.write_gate)
        };
        let pane = home.spawn("sleep 30");
        let system = gates(&pane);
        assert!(!system.contains("Pipe"), "{system}");
        pane.terminate();
        super::with_pipe_gate(|| {
            let pane = home.spawn("sleep 30");
            let piped = gates(&pane);
            assert_eq!(piped.matches("Pipe").count(), 2, "{piped}");
            pane.terminate();
        });
        // Off again after the test it wrapped.
        let pane = home.spawn("sleep 30");
        assert!(!gates(&pane).contains("Pipe"));
        pane.terminate();
    }

    /// Every pane test above again, with the gates woken through a pipe as
    /// on systems without an `eventfd` (macOS): Linux runs that code too.
    /// Elsewhere the tests above use the pipe already. A new test of a
    /// real pane belongs in this list as well.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod on_the_pipe_gate {
        use crate::pane::gated::with_pipe_gate;

        macro_rules! again {
            ($($(#[$m:meta])* $name:ident),* $(,)?) => {
                $(
                    $(#[$m])*
                    #[test]
                    fn $name() {
                        with_pipe_gate(super::$name);
                    }
                )*
            };
        }

        again!(
            quiesce_and_resume_under_a_flood_lose_and_repeat_no_byte,
            a_pane_whose_program_exited_quiesces_as_exited,
            an_exit_during_a_pause_is_reported_after_resume,
            the_last_output_of_a_program_that_ended_is_read_before_the_pane_is_quiet,
            input_queued_during_a_pause_is_written_in_order_after_resume,
            a_released_pane_never_signals_its_program_and_still_reaps_it,
            dropping_a_pane_that_was_not_released_hangs_its_program_up,
            an_ended_pane_closes_the_terminal_of_a_program_that_ignores_the_hang_up,
            a_dropped_pane_closes_the_terminal_of_a_program_that_ignores_the_hang_up,
            a_quiesced_pane_that_is_ended_closes_the_terminal_too,
            a_closed_pane_of_a_program_that_ignores_the_hang_up_leaves_no_thread_or_descriptor,
            an_ended_pane_stays_closed_whatever_pauses_and_resumes_it,
            release_needs_a_quiesced_pane,
            #[cfg(target_os = "linux")]
            an_idle_pane_makes_no_wake_ups,
        );
    }
}

/// The writer's pieces, tellings and waits against a script instead of a
/// terminal: pure, every system.
#[cfg(test)]
mod writer_tests {
    use super::*;
    use std::cell::RefCell;

    /// One telling: its bytes, the echo flag of the reading before and of
    /// the reading after the write.
    type Telling = (Vec<u8>, Option<bool>, Option<bool>);

    /// A terminal that takes at most `take` bytes a write, whose echo flag
    /// reads as `readings` say (in turn; the last one stays), and a ledger
    /// that numbers every telling and expects echo where a reading had it
    /// on.
    struct Script {
        take: usize,
        /// The write gate closes once, before the first write after this
        /// many bytes were written.
        pause_at: Option<usize>,
        readings: RefCell<VecDeque<bool>>,
        tellings: RefCell<Vec<Telling>>,
        written: Vec<u8>,
        /// What each wait comes to, in turn; then: the echo was read.
        waits: RefCell<VecDeque<Paced>>,
        /// The expectation and the end of each wait.
        waited: RefCell<Vec<(u64, Instant)>>,
        outcomes: RefCell<Vec<Paced>>,
        start: Instant,
    }

    impl Script {
        fn new(take: usize, readings: &[bool]) -> Self {
            Self {
                take,
                pause_at: None,
                readings: RefCell::new(readings.iter().copied().collect()),
                tellings: RefCell::new(Vec::new()),
                written: Vec::new(),
                waits: RefCell::new(VecDeque::new()),
                waited: RefCell::new(Vec::new()),
                outcomes: RefCell::new(Vec::new()),
                start: Instant::now(),
            }
        }

        fn told(&self) -> Vec<Telling> {
            self.tellings.borrow().clone()
        }

        fn waited_for(&self) -> Vec<u64> {
            self.waited.borrow().iter().map(|w| w.0).collect()
        }
    }

    fn modes(echo: bool) -> EchoModes {
        EchoModes {
            echo,
            ..EchoModes::default()
        }
    }

    impl WriteTarget for Script {
        fn marking(&self) -> bool {
            true
        }

        fn echo_modes(&self) -> Option<EchoModes> {
            let mut r = self.readings.borrow_mut();
            let echo = if r.len() > 1 {
                r.pop_front()
            } else {
                r.front().copied()
            };
            echo.map(modes)
        }

        fn anchor(&self) -> u64 {
            7
        }

        fn tell(
            &self,
            bytes: &[u8],
            before: Option<EchoModes>,
            after: Option<EchoModes>,
            anchor: u64,
        ) -> Option<u64> {
            assert_eq!(anchor, 7);
            let mut t = self.tellings.borrow_mut();
            let seq = t.len() as u64;
            let (b, a) = (before.map(|m| m.echo), after.map(|m| m.echo));
            t.push((bytes.to_vec(), b, a));
            (b == Some(true) || a == Some(true)).then_some(seq)
        }

        fn write(&mut self, bytes: &[u8]) -> io::Result<Gated> {
            if self.pause_at.is_some_and(|p| self.written.len() >= p) {
                self.pause_at = None;
                return Ok(Gated::Paused);
            }
            let n = bytes.len().min(self.take);
            self.written.extend_from_slice(&bytes[..n]);
            Ok(Gated::Done(n))
        }

        fn wait_echo(&self, seq: u64, until: Instant) -> Paced {
            self.waited.borrow_mut().push((seq, until));
            self.waits.borrow_mut().pop_front().unwrap_or(Paced::Echoed)
        }

        fn paced(&self, outcome: Paced) {
            self.outcomes.borrow_mut().push(outcome);
        }

        fn now(&self) -> Instant {
            self.start
        }
    }

    const PW: &[u8] = b"hunter2\n";

    /// Broken, this shows the bytes told again after a write that took
    /// only part of them (echo off in the reading before the write, on in
    /// the reading after it) differ from the bytes first told: the ledger
    /// then takes them for new bytes, keeps both tellings, has the first
    /// bytes in the line it follows twice (an erase or a kill then expects
    /// the wrong echo), and the rest of the piece is never told with echo
    /// on.
    #[test]
    fn after_a_short_write_the_bytes_told_again_are_the_bytes_first_told() {
        let mut s = Script::new(3, &[false, true]);
        let mut marks = EchoMarks::default();
        assert_eq!(write_buffer(&mut s, &mut marks, PW), Wrote::All);
        assert_eq!(s.written, PW);
        assert_eq!(
            s.told(),
            vec![
                (PW.to_vec(), Some(false), None),
                (PW.to_vec(), Some(false), Some(true)),
            ]
        );
        assert!(marks.again.is_none());

        // Echo on only in the reading after the last part.
        let mut s = Script::new(3, &[false, false, false, true]);
        let mut marks = EchoMarks::default();
        assert_eq!(write_buffer(&mut s, &mut marks, PW), Wrote::All);
        assert_eq!(
            s.told(),
            vec![
                (PW.to_vec(), Some(false), None),
                (PW.to_vec(), Some(false), Some(true)),
            ]
        );

        // Echo off in every reading: told once, and nothing is kept.
        let mut s = Script::new(3, &[false]);
        let mut marks = EchoMarks::default();
        assert_eq!(write_buffer(&mut s, &mut marks, PW), Wrote::All);
        assert_eq!(s.told(), vec![(PW.to_vec(), Some(false), None)]);
        assert!(marks.again.is_none());
    }

    /// Broken, this shows a piece whose write a closed gate stopped told
    /// again (when the program turned echo on) as the part left, or the
    /// part left told as a new piece.
    #[test]
    fn a_piece_stopped_at_the_gate_is_told_again_whole() {
        let mut s = Script::new(3, &[false, false, true]);
        s.pause_at = Some(3);
        let mut marks = EchoMarks::default();
        assert_eq!(write_buffer(&mut s, &mut marks, PW), Wrote::Paused(3));
        assert_eq!(marks.carried, PW.len() - 3);
        // The writer puts the rest back first in line and writes it later.
        assert_eq!(write_buffer(&mut s, &mut marks, &PW[3..]), Wrote::All);
        assert_eq!(s.written, PW);
        assert_eq!(
            s.told(),
            vec![
                (PW.to_vec(), Some(false), None),
                (PW.to_vec(), Some(false), Some(true)),
            ]
        );
    }

    /// 600 bytes: three pieces of 256, 256 and 88.
    fn paste() -> Vec<u8> {
        (0..600u32).map(|i| b'a' + (i % 26) as u8).collect()
    }

    /// Broken, this shows the writer that paces (macOS) writing a piece
    /// before it waited for the echo of the one before, waiting for the
    /// wrong piece or for longer than its bound, or waiting where it does
    /// not pace.
    #[test]
    fn a_paced_writer_waits_for_the_echo_of_each_piece_before_the_next() {
        let buf = paste();
        let mut s = Script::new(1000, &[true]);
        let mut marks = EchoMarks {
            paces: true,
            ..EchoMarks::default()
        };
        assert_eq!(write_buffer(&mut s, &mut marks, &buf), Wrote::All);
        assert_eq!(s.written, buf);
        let sizes: Vec<usize> = s.told().iter().map(|t| t.0.len()).collect();
        assert_eq!(sizes, vec![ECHO_PIECE, ECHO_PIECE, 600 - 2 * ECHO_PIECE]);
        assert_eq!(s.waited_for(), vec![0, 1]);
        let ends: Vec<Instant> = s.waited.borrow().iter().map(|w| w.1).collect();
        assert_eq!(ends, vec![s.start + PACE_WAIT; 2]);
        assert_eq!(*s.outcomes.borrow(), vec![Paced::Echoed, Paced::Echoed]);
        // The last piece's echo is waited for only before a piece after it.
        assert_eq!(marks.waiting, Some((2, s.start + PACE_WAIT)));

        // Where it does not pace, nothing waits.
        let mut s = Script::new(1000, &[true]);
        let mut marks = EchoMarks::default();
        assert_eq!(write_buffer(&mut s, &mut marks, &buf), Wrote::All);
        assert!(s.waited_for().is_empty());
        assert_eq!(marks.waiting, None);

        // Nor where no echo is expected (echo off).
        let mut s = Script::new(1000, &[false]);
        let mut marks = EchoMarks {
            paces: true,
            ..EchoMarks::default()
        };
        assert_eq!(write_buffer(&mut s, &mut marks, &buf), Wrote::All);
        assert!(s.waited_for().is_empty());
    }

    /// Broken, this shows a paste into a program whose echo never comes
    /// as expected waiting the whole bound for every piece (a large paste
    /// would take minutes), or the waiting not back for the next input
    /// after the input that waited was all written, or a wait cut short
    /// by a closed gate taken for one that ran out.
    #[test]
    fn the_first_wait_that_runs_out_ends_the_waiting_for_the_rest_of_the_paste() {
        let buf = paste();
        let mut s = Script::new(1000, &[true]);
        s.waits.borrow_mut().push_back(Paced::RanOut);
        let mut marks = EchoMarks {
            paces: true,
            ..EchoMarks::default()
        };
        assert_eq!(write_buffer(&mut s, &mut marks, &buf), Wrote::All);
        assert_eq!(s.waited_for(), vec![0]);
        assert_eq!(*s.outcomes.borrow(), vec![Paced::RanOut]);
        // More of the same paste (the input queue was not empty): no wait.
        assert_eq!(write_buffer(&mut s, &mut marks, &buf[..300]), Wrote::All);
        assert_eq!(s.waited_for(), vec![0]);
        // New input after the writer had written everything (its loop
        // turns the waiting on again): the second piece waits for the
        // first, told sixth.
        marks.gave_up = false;
        assert_eq!(write_buffer(&mut s, &mut marks, &buf[..300]), Wrote::All);
        assert_eq!(s.waited_for(), vec![0, 5]);

        // A wait the closed gate ended does not end the waiting.
        let mut s = Script::new(1000, &[true]);
        s.waits.borrow_mut().push_back(Paced::Stopped);
        let mut marks = EchoMarks {
            paces: true,
            ..EchoMarks::default()
        };
        assert_eq!(write_buffer(&mut s, &mut marks, &buf), Wrote::All);
        assert_eq!(s.waited_for(), vec![0, 1]);
        assert_eq!(*s.outcomes.borrow(), vec![Paced::Stopped, Paced::Echoed]);
    }
}
