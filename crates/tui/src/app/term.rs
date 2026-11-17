//! The process's terminal: raw mode, size, and the restore guarantees of
//! spec 9.1 (raw mode, alternate screen, mouse modes, Kitty keyboard flags,
//! bracketed paste, focus events, title) on every exit path.
//!
//! This crate is `#![forbid(unsafe_code)]` and links no termios or signal
//! crate, so the terminal is driven with the POSIX `stty` utility (on its
//! standard input, the terminal) and the exit paths are covered by two
//! processes instead of signal handlers:
//!
//! - **The guardian** ([`guard`]): the process the user started. It saves
//!   the terminal's settings (`stty -g`), runs the client as a child on the
//!   same terminal and waits. When the child dies by a signal (any:
//!   `SIGTERM`, `SIGHUP`, `SIGINT`, even `SIGKILL` or an abort), the
//!   guardian writes the full reset sequence and restores the settings.
//! - **The client** ([`Restorer`]): restores precisely (the modes it set)
//!   on detach, session end and errors, and from its panic hook; and when
//!   its guardian dies (a signal sent to the guardian), it notices within
//!   [`PARENT_POLL`] and restores before exiting.
//!
//! Every write to the outer terminal goes through [`Restorer::write`], which
//! holds the same lock as the restore, so nothing is drawn after it.
//! Residual: a signal delivered to both processes at once (to the process
//! group: a hang-up, or `kill` of the group) leaves no one to restore; on a
//! hang-up the terminal is gone anyway. Spec 9.1 names signal handlers;
//! they need a signal crate (see the package report).

use std::io::{self, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::OuterCaps;
use crate::encode;

/// How often the client checks that its guardian is alive.
pub const PARENT_POLL: Duration = Duration::from_millis(100);

/// Exit status of a client that restored the terminal because its guardian
/// ended.
pub const EXIT_GUARDIAN_GONE: i32 = 75;

/// Push and pop of the outer terminal's title (XTWINOPS 22 and 23): the
/// client's title goes away when it leaves.
const TITLE_PUSH: &[u8] = b"\x1b[22;0t";
const TITLE_POP: &[u8] = b"\x1b[23;0t";

/// Cancels any sequence a killed writer left half written (`CAN`, then
/// `ST` for an open string).
const CANCEL: &[u8] = b"\x18\x1b\\";

/// The environment variable that marks the client child of a guardian.
#[must_use]
pub fn guarded_variable() -> String {
    format!("{}_CLIENT_GUARDED", hermitty_brand::ENV_PREFIX)
}

/// Runs `stty` on the process's terminal (standard input) with `args`;
/// its output.
///
/// # Errors
/// `stty` is missing or fails (not a terminal).
pub fn stty(args: &[&str]) -> io::Result<String> {
    let out = Command::new("stty")
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!("stty {} failed", args.join(" "))));
    }
    String::from_utf8(out.stdout).map_err(|_| io::Error::other("stty printed non-UTF-8"))
}

/// The terminal's size (columns, rows), from `stty size`.
#[must_use]
pub fn size() -> Option<(u16, u16)> {
    parse_size(&stty(&["size"]).ok()?)
}

/// Parses `stty size`'s "rows columns".
#[must_use]
pub fn parse_size(s: &str) -> Option<(u16, u16)> {
    let mut it = s.split_whitespace();
    let rows: u16 = it.next()?.parse().ok()?;
    let cols: u16 = it.next()?.parse().ok()?;
    (rows > 0 && cols > 0 && it.next().is_none()).then_some((cols, rows))
}

/// The settings `stty -g` printed: checked to be one line of the
/// characters `stty` uses there, so passing it back cannot inject options.
fn saved_settings(s: &str) -> io::Result<String> {
    let t = s.trim();
    if t.is_empty()
        || t.len() > 4096
        || !t
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'=' | b'-' | b'^' | b','))
        || t.starts_with('-')
    {
        return Err(io::Error::other("unexpected `stty -g` output"));
    }
    Ok(t.to_owned())
}

/// Everything that undoes the client's changes to the outer terminal.
#[derive(Debug, Default)]
struct RestoreState {
    /// Sequences to write (empty before the alternate screen).
    leave: Vec<u8>,
    /// `stty -g` from before raw mode.
    settings: Option<String>,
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

/// The process's restorer, for the panic hook.
static PROCESS: OnceLock<Restorer> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Restorer {
    /// A restorer writing to `out`; `settings` is what `stty` restores.
    #[must_use]
    pub fn new(out: Box<dyn Write + Send>, settings: Option<String>) -> Self {
        Self {
            state: Arc::new(Mutex::new(RestoreState {
                settings,
                ..RestoreState::default()
            })),
            out: Arc::new(Mutex::new(out)),
        }
    }

    /// Puts the process's terminal in raw mode (`stty raw -echo`) and
    /// returns its restorer, also installed for the panic hook.
    ///
    /// # Errors
    /// The terminal's settings cannot be read or changed.
    pub fn raw() -> io::Result<Self> {
        let settings = saved_settings(&stty(&["-g"])?)?;
        stty(&["raw", "-echo"])?;
        let r = Self::new(Box::new(io::stdout()), Some(settings));
        let _ = PROCESS.set(r.clone());
        install_panic_hook();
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
            let _ = stty(&[&s]);
        }
    }

    /// Whether it restored already.
    #[must_use]
    pub fn restored(&self) -> bool {
        lock(&self.state).done
    }

    /// Watches the guardian (the parent process): when it ends, restores
    /// and exits with [`EXIT_GUARDIAN_GONE`]. Unix only; a no-op elsewhere.
    pub fn watch_guardian(&self) {
        #[cfg(unix)]
        {
            let me = self.clone();
            let parent = std::os::unix::process::parent_id();
            let _ = std::thread::Builder::new()
                .name("guardian-watch".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(PARENT_POLL);
                        if std::os::unix::process::parent_id() != parent {
                            me.restore(&[]);
                            std::process::exit(EXIT_GUARDIAN_GONE);
                        }
                    }
                });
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
            if let Some(r) = PROCESS.get() {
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
                        let _ = stty(&[&s]);
                    }
                }
            }
            prev(info);
        }));
    });
}

/// The guardian: saves the terminal's settings, runs `child` (the client,
/// marked with [`guarded_variable`]) on the same terminal, waits, and when
/// the child died by a signal writes [`reset_bytes`] and restores the
/// settings. Returns the child's status.
///
/// # Errors
/// The settings cannot be read, or the child cannot be started.
pub fn guard(mut child: Command) -> io::Result<ExitStatus> {
    let settings = saved_settings(&stty(&["-g"])?)?;
    child.env(guarded_variable(), "1");
    let status = child.spawn()?.wait()?;
    if killed(&status) {
        let mut out = io::stdout();
        let _ = out.write_all(&reset_bytes());
        let _ = out.flush();
    }
    // Harmless when the child restored already.
    let _ = stty(&[&settings]);
    Ok(status)
}

/// Whether a child ended by a signal.
#[must_use]
pub fn killed(status: &ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal().is_some()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        false
    }
}

/// The exit status the guardian passes on: the child's code, or
/// 128 + signal (the shell's convention) when it was killed.
#[must_use]
pub fn passed_on(status: &ExitStatus) -> u8 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(s) = status.signal() {
            return (128 + (s & 0x7f)) as u8;
        }
    }
    status.code().map_or(1, |c| (c & 0xff) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_parsing() {
        assert_eq!(parse_size("24 80\n"), Some((80, 24)));
        assert_eq!(parse_size("0 80"), None);
        assert_eq!(parse_size("24"), None);
        assert_eq!(parse_size("24 80 1"), None);
        assert_eq!(parse_size("x y"), None);
    }

    #[test]
    fn saved_settings_are_checked() {
        assert!(saved_settings("500:5:bf:8a3b:3:1c:7f:15:4:0:1:0\n").is_ok());
        assert!(saved_settings("gfmt1:cflag=4b00:iflag=6b02:lflag=200005cb").is_ok());
        assert!(saved_settings("-echo").is_err());
        assert!(saved_settings("a b").is_err());
        assert!(saved_settings("a;rm").is_err());
        assert!(saved_settings("").is_err());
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
