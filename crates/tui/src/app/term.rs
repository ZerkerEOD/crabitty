//! The process's terminal: raw mode, size, and the restore guarantees of
//! spec 9.1 (raw mode, alternate screen, mouse modes, Kitty keyboard flags,
//! bracketed paste, focus events, title) on every exit path.
//!
//! The terminal is driven through termios on standard input (`tcgetattr`,
//! `tcsetattr` with the `cfmakeraw` settings, `tcgetwinsize`), with safe
//! wrappers only: this crate stays `#![forbid(unsafe_code)]`. Two layers
//! cover the exit paths:
//!
//! - **The client** ([`Restorer`]): restores precisely (the modes it set)
//!   on detach, session end and errors; from its panic hook; and from its
//!   signal thread ([`Restorer::raw`] starts it), which on `SIGTERM`,
//!   `SIGHUP` or `SIGINT` restores under the restorer's lock and then takes
//!   the signal's default action (the process dies by that signal). The
//!   same thread turns `SIGWINCH` into a resize ([`on_resize`]): the size
//!   is read when it changes, never polled (spec 9.8).
//! - **The guardian** ([`guard`]): the process the user started. It saves
//!   the terminal's settings, runs the client as a child on the same
//!   terminal and waits. It is the second line of defence for what no
//!   handler can catch: when the child dies by a signal (`SIGKILL`, the
//!   out-of-memory killer, an abort or a crash), the guardian writes the
//!   full reset sequence and restores the settings. A `SIGTERM`, `SIGHUP`
//!   or `SIGINT` to the guardian is passed on to the client; the guardian
//!   waits for it (so the shell never prompts over a terminal still being
//!   restored), restores, and then dies by that signal itself. A signal to
//!   the whole process group therefore reaches both, and each restores.
//!   On Linux the client also asks for `SIGHUP` when the guardian dies
//!   ([`watch_guardian`]), which covers a `SIGKILL` of the guardian alone.
//!
//! Every write to the outer terminal goes through [`Restorer::write`], which
//! holds the same lock as the restore, so nothing is drawn after it.
//! Residuals: a `SIGKILL` of the guardian on a Unix other than Linux leaves
//! the client running without its guardian (it still restores when it
//! ends); a client blocked in a write to a terminal that stopped reading
//! holds the lock, and the signal thread waits for that write.
//!
//! **Windows.** The terminal is the console, driven through the safe
//! console API of the pseudoterminal crate (`crabitty_pty::console`): its
//! settings are the input and output modes, raw mode is
//! `ConsoleModes::raw` (virtual-terminal input and output, no line
//! editing, no echo, Ctrl+C as a key), the size is the console window's,
//! and the input is read as console records ([`input`]) whose size changes
//! call the [`on_resize`] hook. A console control handler stands in for the
//! signal thread: Ctrl+Break, the console window closing, a sign-out or a
//! shut down (and a Ctrl+C another program generates) restore and end the
//! client. The guardian is the same process as on Unix; since the system
//! tells no killed process from one that exited, it compares the console's
//! modes after the client ended with the ones it saved, and a client that
//! left them changed did not restore. Console control events reach every
//! process of the console, so the guardian ignores Ctrl+C and Ctrl+Break
//! and waits for the client. The client watches the guardian's process
//! ([`watch_guardian`]) and restores and ends when it is gone.

use std::io::{self, Write};
use std::process::{Command, ExitStatus};
use std::sync::{Arc, Mutex, OnceLock};

use crate::OuterCaps;
use crate::encode;

/// Push and pop of the outer terminal's title (XTWINOPS 22 and 23): the
/// client's title goes away when it leaves.
const TITLE_PUSH: &[u8] = b"\x1b[22;0t";
const TITLE_POP: &[u8] = b"\x1b[23;0t";

/// Cancels any sequence a killed writer left half written (`CAN`, then
/// `ST` for an open string).
const CANCEL: &[u8] = b"\x18\x1b\\";

/// The environment variable that marks the client child of a guardian;
/// its value is the guardian's process id.
#[must_use]
pub fn guarded_variable() -> String {
    format!("{}_CLIENT_GUARDED", crabitty_brand::ENV_PREFIX)
}

/// The terminal's settings (termios on Unix, the console's modes on
/// Windows), saved to be restored.
#[derive(Clone)]
pub struct Settings {
    #[cfg(unix)]
    termios: rustix::termios::Termios,
    #[cfg(windows)]
    modes: crabitty_pty::console::ConsoleModes,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings").finish_non_exhaustive()
    }
}

impl Settings {
    /// The settings of the process's terminal (standard input).
    ///
    /// # Errors
    /// Standard input is not a terminal (on Windows: standard input or
    /// output is not a console), or this platform has neither.
    pub fn get() -> io::Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                termios: rustix::termios::tcgetattr(io::stdin())?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                modes: crabitty_pty::console::save()?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no terminal settings on this platform",
            ))
        }
    }

    /// Applies these settings to the process's terminal at once.
    ///
    /// # Errors
    /// Standard input is not a terminal.
    pub fn apply(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            rustix::termios::tcsetattr(
                io::stdin(),
                rustix::termios::OptionalActions::Now,
                &self.termios,
            )?;
        }
        #[cfg(windows)]
        crabitty_pty::console::restore(&self.modes)?;
        Ok(())
    }

    /// These settings in raw mode (`cfmakeraw`: no echo, no line editing,
    /// no signal keys, no output processing, eight-bit bytes one at a time).
    #[must_use]
    pub fn raw(&self) -> Self {
        #[cfg(unix)]
        {
            let mut s = self.clone();
            s.termios.make_raw();
            s
        }
        #[cfg(windows)]
        {
            Self {
                modes: self.modes.raw(),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            self.clone()
        }
    }
}

/// The terminal's size (columns, rows), from `tcgetwinsize` on standard
/// input (on Windows: the console window's); `None` when it is not a
/// terminal or reports a zero size.
#[must_use]
pub fn size() -> Option<(u16, u16)> {
    #[cfg(unix)]
    {
        let ws = rustix::termios::tcgetwinsize(io::stdin()).ok()?;
        nonzero_size(ws.ws_col, ws.ws_row)
    }
    #[cfg(windows)]
    {
        let (cols, rows) = crabitty_pty::console::size().ok()?;
        nonzero_size(cols, rows)
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// The bytes the outer terminal sends: standard input on Unix; on Windows
/// the console's input records turned into those bytes (size changes call
/// the [`on_resize`] hook). A read takes no more from the terminal than it
/// was asked for: what is left is there for the next program that reads.
#[must_use]
pub fn input() -> Box<dyn io::Read + Send> {
    #[cfg(windows)]
    {
        Box::new(super::console::ConsoleInput::default())
    }
    #[cfg(unix)]
    {
        Box::new(Unbuffered)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Box::new(io::stdin())
    }
}

/// Standard input without the buffer of [`io::Stdin`], which takes all the
/// terminal has whatever it was asked for.
#[cfg(unix)]
struct Unbuffered;

#[cfg(unix)]
impl io::Read for Unbuffered {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match rustix::io::read(io::stdin(), &mut *buf) {
                Err(rustix::io::Errno::INTR) => {}
                r => return Ok(r?),
            }
        }
    }
}

/// What the client says when the console refuses the virtual-terminal
/// modes (a Windows older than they are).
pub const VT_NEEDED: &str = "this console does not understand terminal sequences; \
     the in-terminal client needs Windows 10 version 1809 or later";

/// A failure to enter raw mode as the client reports it: on Windows a
/// console that refuses the virtual-terminal modes says what it needs.
fn raw_error(e: io::Error) -> io::Error {
    #[cfg(windows)]
    if crabitty_pty::console::vt_unsupported(&e) {
        return io::Error::new(io::ErrorKind::Unsupported, VT_NEEDED);
    }
    e
}

/// `(cols, rows)` when both are non-zero.
#[cfg(any(unix, windows, test))]
fn nonzero_size(cols: u16, rows: u16) -> Option<(u16, u16)> {
    (cols > 0 && rows > 0).then_some((cols, rows))
}

/// Everything that undoes the client's changes to the outer terminal.
#[derive(Debug, Default)]
struct RestoreState {
    /// Sequences to write (empty before the alternate screen).
    leave: Vec<u8>,
    /// The settings from before raw mode.
    settings: Option<Settings>,
    /// Restored already: writes are dropped.
    done: bool,
}

/// Owns the outer terminal for the client: writes, and restores once.
#[derive(Clone)]
pub struct Restorer {
    state: Arc<Mutex<RestoreState>>,
    out: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl std::fmt::Debug for Restorer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Restorer")
            .field("state", &*lock(&self.state))
            .finish_non_exhaustive()
    }
}

/// The process's restorer, for the panic hook and the signal thread: the
/// newest one [`Restorer::raw`] made.
static PROCESS: Mutex<Option<Restorer>> = Mutex::new(None);

/// Makes `r` the restorer in `slot`. One that restored already is replaced
/// (a client that attaches again after the session picker takes the
/// terminal a second time); one still in charge of the terminal is not.
fn take_charge(slot: &Mutex<Option<Restorer>>, r: &Restorer) -> io::Result<()> {
    let mut slot = lock(slot);
    if slot.as_ref().is_some_and(|old| !old.restored()) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "this program has the terminal in raw mode already",
        ));
    }
    *slot = Some(r.clone());
    Ok(())
}

/// Restores the process's terminal, if a restorer has it.
fn restore_process() {
    let r = lock(&PROCESS).clone();
    if let Some(r) = r {
        r.restore(&[]);
    }
}

/// What the signal thread calls on `SIGWINCH` ([`on_resize`]).
pub type ResizeHook = Box<dyn Fn() + Send>;
static RESIZED: Mutex<Option<ResizeHook>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Restorer {
    /// A restorer writing to `out`; `settings` is what a restore applies.
    #[must_use]
    pub fn new(out: Box<dyn Write + Send>, settings: Option<Settings>) -> Self {
        Self {
            state: Arc::new(Mutex::new(RestoreState {
                settings,
                ..RestoreState::default()
            })),
            out: Arc::new(Mutex::new(out)),
        }
    }

    /// Puts the process's terminal in raw mode and returns its restorer,
    /// installed for the panic hook and the signal thread (started here,
    /// before raw mode, so no signal finds the terminal raw and unwatched).
    ///
    /// # Errors
    /// The terminal's settings cannot be read or changed, the signal
    /// thread cannot be started, or another restorer of this process has
    /// the terminal and has not restored it.
    pub fn raw() -> io::Result<Self> {
        let settings = Settings::get()?;
        let raw = settings.raw();
        let r = Self::new(Box::new(io::stdout()), Some(settings));
        take_charge(&PROCESS, &r)?;
        install_panic_hook();
        if let Err(e) = start_signal_thread() {
            // Nothing was changed: the next try may take the terminal.
            lock(&r.state).done = true;
            return Err(e);
        }
        // Under the lock: a signal that restored already wins.
        let st = lock(&r.state);
        if st.done {
            return Err(io::Error::other("interrupted"));
        }
        let applied = raw.apply().map_err(raw_error);
        drop(st);
        if let Err(e) = applied {
            r.restore(&[]);
            return Err(e);
        }
        Ok(r)
    }

    /// Writes to the outer terminal unless it was restored already.
    pub fn write(&self, bytes: &[u8]) {
        let st = lock(&self.state);
        if st.done || bytes.is_empty() {
            return;
        }
        let mut out = lock(&self.out);
        let _ = out.write_all(bytes);
        let _ = out.flush();
    }

    /// Enters the alternate screen with `caps`' modes; from now on a
    /// restore leaves them again.
    pub fn enter(&self, caps: &OuterCaps) {
        let mut st = lock(&self.state);
        if st.done {
            return;
        }
        let mut b = Vec::new();
        b.extend_from_slice(TITLE_PUSH);
        encode::enter(caps, &mut b);
        st.leave = leave_bytes(caps);
        let mut out = lock(&self.out);
        let _ = out.write_all(&b);
        let _ = out.flush();
    }

    /// The capabilities in force changed while the client runs (the config
    /// file forced one on or off): writes what takes the outer terminal
    /// from the modes of `old` to those of `new`, and from now on a restore
    /// leaves the modes of `new`. Nothing before [`Restorer::enter`] (the
    /// modes are set when the screen is entered) or after the restore.
    pub fn change_modes(&self, old: &OuterCaps, new: &OuterCaps) {
        let mut st = lock(&self.state);
        if st.done || st.leave.is_empty() {
            return;
        }
        let mut b = Vec::new();
        encode::modes_changed(old, new, &mut b);
        st.leave = leave_bytes(new);
        if b.is_empty() {
            return;
        }
        let mut out = lock(&self.out);
        let _ = out.write_all(&b);
        let _ = out.flush();
    }

    /// Writes `extra` (image removal) and the leave sequences, and restores
    /// the settings. Idempotent; later writes are dropped.
    pub fn restore(&self, extra: &[u8]) {
        let mut st = lock(&self.state);
        if st.done {
            return;
        }
        st.done = true;
        let mut out = lock(&self.out);
        let _ = out.write_all(extra);
        let _ = out.write_all(&st.leave);
        let _ = out.flush();
        if let Some(s) = st.settings.take() {
            let _ = s.apply();
        }
    }

    /// Whether it restored already.
    #[must_use]
    pub fn restored(&self) -> bool {
        lock(&self.state).done
    }
}

/// Calls `f` on the signal thread whenever the terminal's size changes
/// (`SIGWINCH`); replaces the previous hook. Nothing happens before
/// [`Restorer::raw`] started the thread, or on platforms without signals.
/// On Windows the reader of [`input`] calls it, for every size record.
pub fn on_resize(f: ResizeHook) {
    *lock(&RESIZED) = Some(f);
}

/// The size changed: calls the [`on_resize`] hook.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn resized() {
    if let Some(f) = lock(&RESIZED).as_ref() {
        f();
    }
}

/// The exit status of a client ended by a console control event, the one
/// the system's own handler gives (`STATUS_CONTROL_C_EXIT`).
#[cfg(windows)]
const CTRL_EXIT: i32 = 0xC000_013A_u32 as i32;

/// Starts the signal thread once: `SIGTERM`, `SIGHUP` and `SIGINT` restore
/// the process's terminal and take their default action; `SIGWINCH` calls
/// the [`on_resize`] hook.
fn start_signal_thread() -> io::Result<()> {
    #[cfg(unix)]
    {
        use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM, SIGWINCH};
        static STARTED: Mutex<bool> = Mutex::new(false);
        let mut started = lock(&STARTED);
        if *started {
            return Ok(());
        }
        let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGHUP, SIGINT, SIGWINCH])?;
        std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                for sig in signals.forever() {
                    if sig == SIGWINCH {
                        if let Some(f) = lock(&RESIZED).as_ref() {
                            f();
                        }
                        continue;
                    }
                    restore_process();
                    die_by(sig);
                }
            })?;
        *started = true;
    }
    #[cfg(windows)]
    {
        // Ctrl+C is a key in raw mode; what still comes as an event ends
        // the client as the system's handler would, after the restore.
        crabitty_pty::console::on_ctrl(Box::new(|_| {
            restore_process();
            std::process::exit(CTRL_EXIT)
        }))?;
    }
    Ok(())
}

/// Takes `sig`'s default action (the process ends by that signal, so the
/// shell sees the usual status); exits with 128 + `sig` if that failed.
#[cfg(unix)]
fn die_by(sig: i32) -> ! {
    let _ = signal_hook::low_level::emulate_default_handler(sig);
    std::process::exit(128 + sig)
}

/// Asks, on Linux, for `SIGHUP` when the guardian (the parent process
/// named in [`guarded_variable`]) dies, so a `SIGKILL` of the guardian
/// alone still restores through the signal thread; when the guardian is
/// gone already, sends the `SIGHUP` now. No timer: the kernel delivers it.
/// On Windows a thread waits on the guardian's process and, when it ends,
/// restores and ends the client (exit status 1). A no-op on other
/// platforms.
pub fn watch_guardian() {
    #[cfg(windows)]
    {
        let Some(pid) = std::env::var(guarded_variable())
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
        else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("guardian-watch".into())
            .spawn(move || {
                if crabitty_pty::console::wait_for_exit(pid).is_ok() {
                    restore_process();
                    std::process::exit(1);
                }
            });
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use rustix::process::{Pid, Signal, getpid, getppid, kill_process};
        let expected = std::env::var(guarded_variable())
            .ok()
            .and_then(|v| v.parse().ok())
            .and_then(Pid::from_raw);
        if rustix::process::set_parent_process_death_signal(Some(Signal::HUP)).is_ok()
            && expected.is_some_and(|p| getppid() != Some(p))
        {
            let _ = kill_process(getpid(), Signal::HUP);
        }
    }
}

/// The sequences that leave the client's outer-terminal state for `caps`.
#[must_use]
pub fn leave_bytes(caps: &OuterCaps) -> Vec<u8> {
    let mut b = Vec::new();
    encode::leave(caps, &mut b);
    b.extend_from_slice(TITLE_POP);
    b
}

/// What the guardian writes after a client died by a signal: cancel a half
/// written sequence, then leave every mode the client may have set.
#[must_use]
pub fn reset_bytes() -> Vec<u8> {
    let caps = OuterCaps {
        kitty_keyboard: true,
        grapheme_clusters: true,
        ..OuterCaps::default()
    };
    let mut b = CANCEL.to_vec();
    b.extend_from_slice(&leave_bytes(&caps));
    b
}

fn install_panic_hook() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // `try_lock`: a panic while the slot is held must not wait for
            // itself; the guardian restores then.
            let current = PROCESS.try_lock().ok().and_then(|slot| slot.clone());
            if let Some(r) = current {
                // `try_lock`: a panic while writing holds the lock; the
                // guardian restores then.
                if let Ok(mut st) = r.state.try_lock()
                    && !st.done
                {
                    st.done = true;
                    if let Ok(mut out) = r.out.try_lock() {
                        let _ = out.write_all(&st.leave);
                        let _ = out.flush();
                    }
                    if let Some(s) = st.settings.take() {
                        let _ = s.apply();
                    }
                }
            }
            prev(info);
        }));
    });
}

/// The guardian: saves the terminal's settings, runs `child` (the client,
/// marked with [`guarded_variable`]) on the same terminal and waits. When
/// the child died by a signal it writes [`reset_bytes`]; it always restores
/// the settings. `SIGTERM`, `SIGHUP` and `SIGINT` received meanwhile are
/// passed on to the child, and once it ended and the terminal is restored
/// the guardian dies by the first of them. Returns the child's status.
///
/// On Windows the child's console modes stand in for the signal: when
/// they are still changed after the child ended (it did not restore), or
/// the child ended with a status no exit of the client gives, the guardian
/// writes [`reset_bytes`] (with terminal sequences turned on for that
/// write); it always restores the modes. Console control events reach the
/// child by themselves; the guardian ignores Ctrl+C and Ctrl+Break.
///
/// # Errors
/// The settings cannot be read, the signals cannot be watched, or the
/// child cannot be started. Always on platforms with neither termios nor
/// a console.
pub fn guard(child: Command) -> io::Result<ExitStatus> {
    #[cfg(unix)]
    {
        guard_unix(child)
    }
    #[cfg(windows)]
    {
        guard_windows(child)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = child;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the terminal guardian needs termios",
        ))
    }
}

#[cfg(unix)]
fn guard_unix(mut child: Command) -> io::Result<ExitStatus> {
    let settings = Settings::get()?;
    child.env(guarded_variable(), std::process::id().to_string());
    let (status, sig) = wait_passing_on(child, false)?;
    if killed(&status) {
        let mut out = io::stdout();
        let _ = out.write_all(&reset_bytes());
        let _ = out.flush();
    }
    // Harmless when the child restored already.
    let _ = settings.apply();
    if sig != 0 {
        die_by(sig);
    }
    Ok(status)
}

/// Starts `child`, waits for it, and passes `SIGTERM`, `SIGHUP` and `SIGINT`
/// received meanwhile on to it. Returns its status and the first signal
/// passed on (0: none). With `keys`, `SIGINT` and `SIGQUIT` are dropped
/// instead: the terminal sent them to the child itself, for keys the person
/// pressed.
#[cfg(unix)]
fn wait_passing_on(mut child: Command, keys: bool) -> io::Result<(ExitStatus, i32)> {
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    use rustix::process::{Pid, Signal, kill_process};
    use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};

    // Registered before the child exists: a signal from now on is queued
    // and passed on once the child's id is known.
    let mut signals = if keys {
        signal_hook::iterator::Signals::new([SIGTERM, SIGHUP, SIGINT, SIGQUIT])?
    } else {
        signal_hook::iterator::Signals::new([SIGTERM, SIGHUP, SIGINT])?
    };
    let handle = signals.handle();
    let mut proc = match child.spawn() {
        Ok(p) => p,
        Err(e) => {
            handle.close();
            return Err(e);
        }
    };
    let pid = Pid::from_child(&proc);
    let first = Arc::new(AtomicI32::new(0));
    let reaped = Arc::new(AtomicBool::new(false));
    {
        let (first, reaped) = (first.clone(), reaped.clone());
        let _ = std::thread::Builder::new()
            .name("guardian-signals".into())
            .spawn(move || {
                for sig in signals.forever() {
                    if keys && (sig == SIGINT || sig == SIGQUIT) {
                        continue;
                    }
                    let _ = first.compare_exchange(0, sig, Ordering::AcqRel, Ordering::Acquire);
                    // Not after the wait reaped it: the id may be reused.
                    if !reaped.load(Ordering::Acquire)
                        && let Some(s) = Signal::from_named_raw(sig)
                    {
                        let _ = kill_process(pid, s);
                    }
                }
            });
    }
    let status = proc.wait();
    reaped.store(true, Ordering::Release);
    handle.close();
    Ok((status?, first.load(Ordering::Acquire)))
}

/// Makes this process's group the terminal's foreground group again when a
/// child left another one there: a shell with job control gives the
/// terminal back when it ends by itself, not when it is killed. Without
/// this, the next change of the terminal's settings would stop us.
///
/// The system lets a process in the background do this only while it
/// ignores `SIGTTOU`, which this crate cannot ask for itself (it has no
/// `unsafe`). A shell can, and what is ignored stays ignored over an
/// `exec`: so `/bin/sh` ignores it and becomes `foreground`, a program that
/// calls [`take_foreground`] in our process group.
#[cfg(unix)]
fn take_back_foreground(foreground: &Command) {
    if in_foreground() {
        return;
    }
    let _ = Command::new("/bin/sh")
        .args(["-c", "trap '' TTOU; exec \"$@\"", "sh"])
        .arg(foreground.get_program())
        .args(foreground.get_args())
        .env_remove(guarded_variable())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Whether this process's group has the terminal; true when the terminal
/// does not say.
#[cfg(unix)]
fn in_foreground() -> bool {
    rustix::termios::tcgetpgrp(io::stdin()).map_or(true, |g| g == rustix::process::getpgrp())
}

/// Makes this process's group the terminal's foreground group (standard
/// input). For the short process [`run_between`] starts; anywhere else a
/// process in the background would be stopped by it. Nothing on systems
/// without process groups.
///
/// # Errors
/// Standard input is not this session's terminal.
pub fn take_foreground() -> io::Result<()> {
    #[cfg(unix)]
    rustix::termios::tcsetpgrp(io::stdin(), rustix::process::getpgrp())?;
    Ok(())
}

/// Runs `child` on the terminal as it is, waits for it, and puts the
/// terminal's settings back if it left others: what a guardian does with
/// another program between two runs of its own screen. The child does not
/// inherit [`guarded_variable`]. `foreground` starts this program again to
/// call [`take_foreground`], when the child left the terminal to another
/// process group. Ctrl+C, Ctrl+Break and Ctrl+\ reach the child and leave this process alone; on Unix a `SIGTERM` or `SIGHUP` is
/// passed on, and once the child ended this process dies by it.
///
/// # Errors
/// The settings cannot be read, the signals cannot be watched, or the
/// child cannot be started.
pub fn run_between(mut child: Command, foreground: &Command) -> io::Result<ExitStatus> {
    let settings = Settings::get()?;
    child.env_remove(guarded_variable());
    #[cfg(unix)]
    {
        let ended = wait_passing_on(child, true);
        // Before the settings: from the background they would stop us.
        take_back_foreground(foreground);
        let _ = settings.apply();
        let (status, sig) = ended?;
        if sig != 0 {
            die_by(sig);
        }
        Ok(status)
    }
    #[cfg(windows)]
    {
        use crabitty_pty::console::{self, CtrlEvent};
        // A console has no foreground group: every process attached to it
        // may read and set it, however the child ended.
        let _ = foreground;
        console::on_ctrl(Box::new(|ev| matches!(ev, CtrlEvent::C | CtrlEvent::Break)))?;
        let ended = child.spawn().and_then(|mut c| c.wait());
        let _ = settings.apply();
        ended
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = foreground;
        let ended = child.status();
        let _ = settings.apply();
        ended
    }
}

#[cfg(windows)]
fn guard_windows(mut child: Command) -> io::Result<ExitStatus> {
    use crabitty_pty::console::{self, CtrlEvent};
    let settings = Settings::get()?;
    // Every process of the console gets these; the client handles its own
    // and the guardian waits for it. The others end the guardian as usual.
    console::on_ctrl(Box::new(|ev| matches!(ev, CtrlEvent::C | CtrlEvent::Break)))?;
    child.env(guarded_variable(), std::process::id().to_string());
    let status = child.spawn()?.wait()?;
    let left_changed = !matches!(console::save(), Ok(now) if now == settings.modes);
    if left_changed || killed(&status) {
        // The sequences need terminal processing on, which the saved
        // output mode may not have.
        let _ = settings.raw().apply();
        let mut out = io::stdout();
        let _ = out.write_all(&reset_bytes());
        let _ = out.flush();
    }
    let _ = settings.apply();
    Ok(status)
}

/// Whether a child ended by a signal (on Windows: with a status outside
/// 0 to 255, which no exit of the client gives: a crash, an abort, a
/// console control event).
#[must_use]
pub fn killed(status: &ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal().is_some()
    }
    #[cfg(windows)]
    {
        status.code().is_none_or(|c| !(0..=255).contains(&c))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = status;
        false
    }
}

/// The exit status the guardian passes on: the child's code, or
/// 128 + signal (the shell's convention) when it was killed. On Windows a
/// status outside 0 to 255 is passed on as 1.
#[must_use]
pub fn passed_on(status: &ExitStatus) -> u8 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(s) = status.signal() {
            return (128 + (s & 0x7f)) as u8;
        }
    }
    #[cfg(windows)]
    {
        status
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .unwrap_or(1)
    }
    #[cfg(not(windows))]
    {
        status.code().map_or(1, |c| (c & 0xff) as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_sizes_are_refused() {
        assert_eq!(nonzero_size(80, 24), Some((80, 24)));
        assert_eq!(nonzero_size(0, 24), None);
        assert_eq!(nonzero_size(80, 0), None);
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn nothing_is_written_after_the_restore() {
        let sink = Sink::default();
        let r = Restorer::new(Box::new(sink.clone()), None);
        let caps = OuterCaps {
            kitty_keyboard: true,
            bracketed_paste: true,
            ..OuterCaps::default()
        };
        r.enter(&caps);
        r.write(b"frame");
        r.restore(b"");
        r.write(b"late frame");
        r.restore(b"");
        let out = String::from_utf8_lossy(&lock(&sink.0)).into_owned();
        assert!(out.starts_with("\x1b[22;0t\x1b[?1049h"));
        assert!(out.contains("frame"));
        assert!(!out.contains("late frame"));
        assert_eq!(out.matches("\x1b[?1049l").count(), 1, "restored once");
        assert!(out.ends_with("\x1b[23;0t"));
        assert!(out.contains("\x1b[<u"));
    }

    /// Broken, this shows the Kitty keyboard flags of a capability forced
    /// on while the client runs left set after it leaves (the restore still
    /// used the modes of the start), flags pushed or popped when nothing
    /// changed, or modes written before the alternate screen.
    #[test]
    fn modes_changed_while_running_are_left_on_restore() {
        let sink = Sink::default();
        let r = Restorer::new(Box::new(sink.clone()), None);
        let plain = OuterCaps::default();
        let kitty = OuterCaps {
            kitty_keyboard: true,
            ..OuterCaps::default()
        };
        r.change_modes(&plain, &kitty);
        assert!(lock(&sink.0).is_empty(), "nothing before the screen");
        r.enter(&plain);
        assert!(!String::from_utf8_lossy(&lock(&sink.0)).contains("\x1b[>"));
        lock(&sink.0).clear();
        r.change_modes(&plain, &plain);
        assert!(lock(&sink.0).is_empty(), "no change, nothing written");
        r.change_modes(&plain, &kitty);
        let pushed = String::from_utf8_lossy(&lock(&sink.0)).into_owned();
        assert_eq!(pushed, format!("\x1b[>{}u", encode::KITTY_FLAGS));
        lock(&sink.0).clear();
        r.restore(b"");
        let left = String::from_utf8_lossy(&lock(&sink.0)).into_owned();
        assert!(left.contains("\x1b[<u"), "{left:?}");

        // And off again: popped at once, not popped a second time.
        let sink = Sink::default();
        let r = Restorer::new(Box::new(sink.clone()), None);
        r.enter(&kitty);
        lock(&sink.0).clear();
        r.change_modes(&kitty, &plain);
        assert_eq!(String::from_utf8_lossy(&lock(&sink.0)), "\x1b[<u");
        lock(&sink.0).clear();
        r.restore(b"");
        assert!(!String::from_utf8_lossy(&lock(&sink.0)).contains("\x1b[<u"));
    }

    /// Broken, this shows a second take of the terminal that looks as if it
    /// worked while a signal or a panic would still restore through the
    /// first, finished restorer and leave the terminal raw (the session
    /// picker attaches again in one process), or two restorers at once.
    #[test]
    fn a_second_restorer_takes_over_only_after_the_first_restored() {
        let slot = Mutex::new(None);
        let first = Restorer::new(Box::new(Sink::default()), None);
        take_charge(&slot, &first).expect("the first");
        let sink = Sink::default();
        let second = Restorer::new(Box::new(sink.clone()), None);
        let refused = take_charge(&slot, &second).expect_err("the first still has it");
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        first.restore(b"");
        take_charge(&slot, &second).expect("the first restored");
        second.enter(&OuterCaps::default());
        let current = lock(&slot).clone().expect("one in charge");
        current.restore(b"");
        assert!(second.restored(), "the second is the one restored");
        assert!(String::from_utf8_lossy(&lock(&sink.0)).contains("\x1b[?1049l"));
    }

    /// Broken, a program started in a pane by a guarded client would carry
    /// the guardian's mark, and the same client started there would run
    /// with no guardian: a kill would leave its terminal raw.
    #[test]
    fn panes_do_not_inherit_the_guardians_mark() {
        assert!(crabitty_core::env::SCRUBBED.contains(&guarded_variable().as_str()));
    }

    #[test]
    fn the_guardians_reset_leaves_every_mode() {
        let b = String::from_utf8(reset_bytes()).unwrap();
        for s in [
            "\x18",
            "\x1b[<u",
            "?2004l",
            "?1004l",
            "?1006l",
            "?1003l",
            "?1002l",
            "?1000l",
            "?1049l",
            "?25h",
            "?7h",
            "\x1b[23;0t",
        ] {
            assert!(b.contains(s), "{s:?} missing");
        }
    }
}
