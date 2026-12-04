//! A secret typed on a terminal (the relay enrolment token, 15.2): read
//! without echo. The terminal's modes are restored on every way out: the
//! guard restores them when dropped (a return, an error, a panic that
//! unwinds), and keyboard signals are off while the secret is typed, so
//! Ctrl-C cancels the read instead of killing the process with echo off.
//! An outside signal that kills the process (SIGKILL, SIGTERM) can still
//! leave echo off, as for any program that reads a password.

use std::io::Read;

/// Ctrl-C and Ctrl-D (cancel), Ctrl-U (erase the line), backspaces.
const CTRL_C: u8 = 0x03;
const CTRL_D: u8 = 0x04;
const CTRL_U: u8 = 0x15;
const BS: u8 = 0x08;
const DEL: u8 = 0x7f;

/// Reads one line typed with echo and line editing off: bytes until a
/// newline or carriage return, at most `max` bytes kept. Backspace removes
/// the last byte, Ctrl-U the whole line; Ctrl-C, Ctrl-D (and the end of
/// the input before a newline) cancel. Every buffer it drops is cleared.
pub(crate) fn read_line(r: &mut dyn Read, max: usize) -> Result<Vec<u8>, String> {
    let mut line: Vec<u8> = Vec::new();
    let mut b = [0u8; 1];
    loop {
        let n = match r.read(&mut b) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                line.fill(0);
                return Err(e.to_string());
            }
        };
        if n == 0 {
            line.fill(0);
            return Err("cancelled".into());
        }
        match b[0] {
            b'\n' | b'\r' => return Ok(line),
            CTRL_C | CTRL_D => {
                line.fill(0);
                return Err("cancelled".into());
            }
            CTRL_U => {
                line.fill(0);
                line.clear();
            }
            BS | DEL => {
                if let Some(last) = line.last_mut() {
                    *last = 0;
                }
                line.pop();
            }
            c => {
                if line.len() >= max {
                    line.fill(0);
                    return Err(format!("longer than {max} bytes"));
                }
                line.push(c);
            }
        }
        b[0] = 0;
    }
}

/// Echo, canonical mode and keyboard signals off on a terminal while it
/// lives; the saved modes come back when it is dropped.
#[cfg(unix)]
pub(crate) struct NoEcho<'a> {
    fd: std::os::fd::BorrowedFd<'a>,
    saved: rustix::termios::Termios,
}

#[cfg(unix)]
impl<'a> NoEcho<'a> {
    /// `None` when `fd` is not a terminal (nothing to hide) or its modes
    /// cannot be changed.
    pub(crate) fn on(fd: std::os::fd::BorrowedFd<'a>) -> Option<Self> {
        use rustix::termios::{
            LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr,
        };
        let saved = tcgetattr(fd).ok()?;
        let mut t = saved.clone();
        t.local_modes
            .remove(LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG);
        t.special_codes[SpecialCodeIndex::VMIN] = 1;
        t.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(fd, OptionalActions::Flush, &t).ok()?;
        Some(Self { fd, saved })
    }
}

#[cfg(unix)]
impl Drop for NoEcho<'_> {
    fn drop(&mut self) {
        let _ =
            rustix::termios::tcsetattr(self.fd, rustix::termios::OptionalActions::Now, &self.saved);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn read(input: &[u8]) -> Result<Vec<u8>, String> {
        let mut r = input;
        read_line(&mut r, 16)
    }

    #[test]
    fn a_line_is_edited_and_ends_at_a_newline_or_return() {
        assert_eq!(read(b"tok\n").unwrap(), b"tok");
        assert_eq!(read(b"tok\rmore").unwrap(), b"tok");
        assert_eq!(read(b"toq\x7fk\n").unwrap(), b"tok");
        assert_eq!(read(b"x\x08\x08tok\n").unwrap(), b"tok");
        assert_eq!(read(b"wrong\x15tok\n").unwrap(), b"tok");
        assert_eq!(read(b"\n").unwrap(), b"");
    }

    #[test]
    fn ctrl_c_ctrl_d_the_end_and_an_overlong_line_cancel() {
        assert!(read(b"tok\x03\n").is_err());
        assert!(read(b"\x04").is_err());
        assert!(read(b"tok").is_err());
        assert!(read(&[b'a'; 17]).is_err());
        assert_eq!(read(&[b'a'; 16]).map(|v| v.len()).unwrap_err(), "cancelled");
    }

    #[cfg(unix)]
    #[test]
    fn echo_is_off_while_the_guard_lives_and_restored_after() {
        use std::os::fd::AsFd as _;

        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        use rustix::termios::{LocalModes, tcgetattr};
        let Ok(master) = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY) else {
            eprintln!("skipping: no pseudo-terminal");
            return;
        };
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, Vec::new()).unwrap();
        let slave = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name.to_str().unwrap())
            .unwrap();
        let before = tcgetattr(slave.as_fd()).unwrap();
        assert!(before.local_modes.contains(LocalModes::ECHO));
        {
            let _g = NoEcho::on(slave.as_fd()).expect("a terminal");
            let t = tcgetattr(slave.as_fd()).unwrap();
            assert!(!t.local_modes.contains(LocalModes::ECHO));
            assert!(!t.local_modes.contains(LocalModes::ISIG));
        }
        // `PENDIN` is the kernel's own state, not a mode the guard sets:
        // BSD kernels (macOS) raise it when canonical mode comes back on,
        // to retype input still pending, and clear it on the next read.
        let after = tcgetattr(slave.as_fd()).unwrap().local_modes;
        assert_eq!(
            after - LocalModes::PENDIN,
            before.local_modes - LocalModes::PENDIN
        );
        // Restored on an unwinding panic too.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = NoEcho::on(slave.as_fd()).expect("a terminal");
            panic!("while reading");
        }));
        assert!(r.is_err());
        assert_eq!(
            tcgetattr(slave.as_fd()).unwrap().local_modes - LocalModes::PENDIN,
            before.local_modes - LocalModes::PENDIN
        );
        // Not a terminal: nothing to hide.
        let f = std::fs::File::open("/dev/null").unwrap();
        assert!(NoEcho::on(f.as_fd()).is_none());
    }
}
