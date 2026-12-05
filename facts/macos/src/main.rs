//! Probes of how macOS behaves where its documentation leaves a question
//! open. Each probe prints lines of the form
//!
//!     FACT <probe> <name>: <answer>
//!
//! and never fails for a "no": a probe that cannot answer says "no answer"
//! and why. `facts-macos all` runs every probe of this system in a process of
//! its own with its own time limit, so one hang cannot hold up the others.
//! The terminal, lock, descriptor and path probes also build and run on
//! Linux; the others print that they are not on this system.
//!
//! Probes: peer (identity of a socket pair's ends), exit-watch (an exit
//! notice for a process that is not our child), identity (process start
//! time, terminal and accounts), lock (flock on one open description),
//! descriptors (descriptor passing), launchd (a detached child of a launchd
//! job), terminal (flags and echo seen from the master side), paths
//! (/etc/passwd and /private). Helpers for the workflow's scripts:
//! sock-listen and sock-connect (a Unix socket between two accounts).

use std::ffi::{CStr, CString};
use std::io::Write;
use std::os::fd::RawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

// ------------------------------------------------------------- helpers

fn fact(name: &str, answer: impl std::fmt::Display) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "FACT {name}: {answer}");
    let _ = out.flush();
}

fn note(text: impl std::fmt::Display) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "  {text}");
    let _ = out.flush();
}

fn flush() {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn err_text(e: i32) -> String {
    format!("errno {e} ({})", std::io::Error::from_raw_os_error(e))
}

/// "ok" for a zero return, else the error.
fn rc(r: libc::c_int) -> String {
    if r == 0 {
        "ok".into()
    } else {
        err_text(errno())
    }
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

/// Bytes as hex and as escaped text.
fn show(bytes: &[u8]) -> String {
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let text: String = bytes
        .iter()
        .flat_map(|b| std::ascii::escape_default(*b))
        .map(char::from)
        .collect();
    format!("[{}] \"{}\"", hex.join(" "), text)
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from > hay.len() || needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

fn pipe() -> [RawFd; 2] {
    let mut p = [0; 2];
    // SAFETY: `p` has room for the two descriptors.
    if unsafe { libc::pipe(p.as_mut_ptr()) } != 0 {
        panic!("pipe: {}", err_text(errno()));
    }
    for fd in p {
        set_cloexec(fd, true);
    }
    p
}

fn set_cloexec(fd: RawFd, on: bool) {
    // SAFETY: plain descriptor flag calls.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        let flags = if on {
            flags | libc::FD_CLOEXEC
        } else {
            flags & !libc::FD_CLOEXEC
        };
        libc::fcntl(fd, libc::F_SETFD, flags);
    }
}

fn is_cloexec(fd: RawFd) -> String {
    // SAFETY: a flag read.
    let f = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if f < 0 {
        err_text(errno())
    } else {
        yes(f & libc::FD_CLOEXEC != 0).into()
    }
}

fn close(fd: RawFd) {
    // SAFETY: closing a descriptor this program owns.
    unsafe {
        libc::close(fd);
    }
}

fn write_all(fd: RawFd, bytes: &[u8]) -> bool {
    let mut done = 0;
    while done < bytes.len() {
        // SAFETY: the pointer and length describe the rest of `bytes`.
        let n = unsafe { libc::write(fd, bytes[done..].as_ptr().cast(), bytes.len() - done) };
        if n < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            return false;
        }
        done += n as usize;
    }
    true
}

/// Waits up to `ms` for `fd` to be readable; true when it is (or has hung up).
fn readable(fd: RawFd, ms: i32) -> bool {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd.
    let n = unsafe { libc::poll(&mut p, 1, ms) };
    n > 0
}

/// One read of up to 4096 bytes; None at end of file or error.
fn read_some(fd: RawFd) -> Option<Vec<u8>> {
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: the buffer is 4096 bytes.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        if n <= 0 {
            return None;
        }
        return Some(buf[..n as usize].to_vec());
    }
}

/// Reads one byte from a pipe, waiting at most `ms`.
fn read_byte(fd: RawFd, ms: i32) -> bool {
    readable(fd, ms) && read_some_n(fd, 1).is_some()
}

fn read_some_n(fd: RawFd, n: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; n];
    // SAFETY: the buffer is n bytes.
    let r = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), n) };
    if r <= 0 {
        None
    } else {
        buf.truncate(r as usize);
        Some(buf)
    }
}

/// Waits for `pid` for at most `ms`; the status, or None (then the child is
/// killed and reaped).
fn wait_for(pid: libc::pid_t, ms: u64) -> Option<i32> {
    let start = Instant::now();
    loop {
        let mut st = 0;
        // SAFETY: a status out-parameter.
        let r = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) };
        if r == pid {
            return Some(st);
        }
        if r < 0 {
            return None;
        }
        if start.elapsed() > Duration::from_millis(ms) {
            // SAFETY: our own child.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut st, 0);
            }
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn status_text(st: Option<i32>) -> String {
    match st {
        None => "did not end in time (killed)".into(),
        Some(st) if libc::WIFEXITED(st) => format!("exit {}", libc::WEXITSTATUS(st)),
        Some(st) if libc::WIFSIGNALED(st) => format!("signal {}", libc::WTERMSIG(st)),
        Some(st) => format!("status {st:#x}"),
    }
}

fn now_us() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0)
}

fn scratch(tag: &str) -> std::path::PathBuf {
    let base = std::env::var_os("RUNNER_TEMP")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    // SAFETY: getpid has no preconditions.
    let dir = base.join(format!(
        "facts-{tag}-{}-{}",
        unsafe { libc::getpid() },
        now_us()
    ));
    std::fs::create_dir_all(&dir).expect("scratch folder");
    dir
}

fn cstr(s: &str) -> CString {
    CString::new(s).expect("no NUL")
}

// ------------------------------------------------------------- main

/// The probes of this system and the time each may take, in seconds.
fn probes() -> Vec<(&'static str, u64)> {
    let mut v = vec![];
    if cfg!(target_os = "macos") {
        v.extend([("peer", 20), ("exit-watch", 30), ("identity", 20)]);
    }
    v.extend([("lock", 20), ("descriptors", 20)]);
    if cfg!(target_os = "macos") {
        v.push(("launchd", 90));
    }
    v.extend([("terminal", 240), ("paths", 10)]);
    v
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("all");
    let rest = &args[args.len().min(2)..];
    match cmd {
        "all" => run_all(),
        "peer" => mac::peer(),
        "exit-watch" => mac::exit_watch(),
        "identity" => mac::identity(),
        "launchd" => mac::launchd(),
        "launchd-job" => launchd_job(rest),
        "lock" => lock(),
        "descriptors" => descriptors(),
        "exec-ok" => fact(
            &format!(
                "descriptors exec-by-path {}",
                rest.first().map(String::as_str).unwrap_or("")
            ),
            "ran",
        ),
        "terminal" => terminal(),
        "echo-child" => echo_child(rest),
        "paths" => paths(),
        "sock-listen" => mac::sock_listen(rest),
        "sock-connect" => mac::sock_connect(rest),
        other => {
            eprintln!("unknown probe {other}");
            std::process::exit(2);
        }
    }
}

fn run_all() {
    let exe = std::env::current_exe().expect("own path");
    for (name, secs) in probes() {
        println!("== probe {name} (at most {secs} s)");
        flush();
        let start = Instant::now();
        let mut child = match Command::new(&exe).arg(name).process_group(0).spawn() {
            Ok(c) => c,
            Err(e) => {
                fact(name, format!("no answer (could not start: {e})"));
                continue;
            }
        };
        loop {
            match child.try_wait() {
                Ok(Some(st)) => {
                    if !st.success() {
                        fact(
                            &format!("{name} probe-exit"),
                            format!("{st} (the lines above are what it answered)"),
                        );
                    }
                    break;
                }
                Ok(None) if start.elapsed() > Duration::from_secs(secs) => {
                    // SAFETY: the probe's own process group.
                    unsafe {
                        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
                    }
                    let _ = child.wait();
                    fact(
                        name,
                        format!("no answer for what is missing above (stopped after {secs} s)"),
                    );
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => {
                    fact(name, format!("no answer (wait: {e})"));
                    break;
                }
            }
        }
        println!("== probe {name} took {} ms", start.elapsed().as_millis());
        flush();
    }
}

// ------------------------------------------------------------- pty

struct Pty {
    master: RawFd,
    slave_name: CString,
}

fn open_pty() -> Result<Pty, String> {
    // SAFETY: the calls take and return plain descriptors; `ptsname` returns
    // a pointer to a static buffer, copied at once.
    unsafe {
        let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        if m < 0 {
            return Err(format!("posix_openpt: {}", err_text(errno())));
        }
        set_cloexec(m, true);
        if libc::grantpt(m) != 0 {
            return Err(format!("grantpt: {}", err_text(errno())));
        }
        if libc::unlockpt(m) != 0 {
            return Err(format!("unlockpt: {}", err_text(errno())));
        }
        let p = libc::ptsname(m);
        if p.is_null() {
            return Err(format!("ptsname: {}", err_text(errno())));
        }
        Ok(Pty {
            master: m,
            slave_name: CStr::from_ptr(p).to_owned(),
        })
    }
}

/// Starts `argv` on the pty's slave as the product does: a new session,
/// the slave as controlling terminal (`TIOCSCTTY`) and as 0, 1 and 2.
/// `extra`, when given, becomes descriptor 3.
fn spawn_on(pty: &Pty, argv: &[&str], extra: Option<RawFd>) -> Result<libc::pid_t, String> {
    let cargs: Vec<CString> = argv.iter().map(|a| cstr(a)).collect();
    let mut ptrs: Vec<*const libc::c_char> = cargs.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // SAFETY: the slave name is a valid C string; between fork and exec the
    // child calls only async-signal-safe functions on prepared data.
    unsafe {
        let slave = libc::open(
            pty.slave_name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        if slave < 0 {
            return Err(format!("open slave: {}", err_text(errno())));
        }
        flush();
        let pid = libc::fork();
        if pid < 0 {
            return Err(format!("fork: {}", err_text(errno())));
        }
        if pid == 0 {
            libc::setsid();
            libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
            libc::dup2(slave, 0);
            libc::dup2(slave, 1);
            libc::dup2(slave, 2);
            if let Some(e) = extra {
                if e == 3 {
                    let f = libc::fcntl(3, libc::F_GETFD);
                    libc::fcntl(3, libc::F_SETFD, f & !libc::FD_CLOEXEC);
                } else {
                    libc::dup2(e, 3);
                }
            }
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            libc::execvp(ptrs[0], ptrs.as_ptr());
            libc::_exit(127);
        }
        libc::close(slave);
        Ok(pid)
    }
}

/// What came out of a master, with the time each piece arrived.
struct Stream {
    bytes: Vec<u8>,
    /// (offset in `bytes` where a piece starts, when it was read)
    pieces: Vec<(usize, Instant)>,
    ended: bool,
}

impl Stream {
    fn new() -> Self {
        Stream {
            bytes: vec![],
            pieces: vec![],
            ended: false,
        }
    }

    /// Reads what is there, waiting up to `ms` for the first byte.
    fn pump(&mut self, fd: RawFd, ms: i32) -> bool {
        if self.ended || !readable(fd, ms) {
            return false;
        }
        match read_some(fd) {
            Some(b) => {
                self.pieces.push((self.bytes.len(), Instant::now()));
                self.bytes.extend_from_slice(&b);
                true
            }
            None => {
                self.ended = true;
                false
            }
        }
    }

    /// Reads until `needle` appears after `from`, or `ms` pass; its offset.
    fn until(&mut self, fd: RawFd, needle: &[u8], from: usize, ms: u64) -> Option<usize> {
        let start = Instant::now();
        loop {
            if let Some(i) = find(&self.bytes, needle, from) {
                return Some(i);
            }
            if self.ended || start.elapsed() > Duration::from_millis(ms) {
                return None;
            }
            self.pump(fd, 20);
        }
    }

    /// Reads until nothing arrives for `quiet` ms (or `max` ms pass).
    fn settle(&mut self, fd: RawFd, quiet: i32, max: u64) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(max) {
            if !self.pump(fd, quiet) {
                return;
            }
        }
    }

    /// When the byte at `offset` was read.
    fn time_of(&self, offset: usize) -> Option<Instant> {
        self.pieces
            .iter()
            .rev()
            .find(|(o, _)| *o <= offset)
            .map(|(_, t)| *t)
    }
}

fn termios_of(fd: RawFd) -> Result<libc::termios, i32> {
    // SAFETY: termios is plain data; tcgetattr fills it.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) != 0 {
            return Err(errno());
        }
        Ok(t)
    }
}

fn lflags(t: &libc::termios) -> String {
    let l = t.c_lflag;
    let names: [(&str, libc::tcflag_t); 9] = [
        ("ECHO", libc::ECHO),
        ("ICANON", libc::ICANON),
        ("ECHOCTL", libc::ECHOCTL),
        ("ECHOE", libc::ECHOE),
        ("ECHOK", libc::ECHOK),
        ("ECHOKE", libc::ECHOKE),
        ("ECHONL", libc::ECHONL),
        ("ISIG", libc::ISIG),
        ("IEXTEN", libc::IEXTEN),
    ];
    let parts: Vec<String> = names
        .iter()
        .map(|(n, b)| format!("{n}={}", if l & b != 0 { "on" } else { "off" }))
        .collect();
    let opost = t.c_oflag & libc::OPOST != 0;
    let onlcr = t.c_oflag & libc::ONLCR != 0;
    format!(
        "{} OPOST={} ONLCR={}",
        parts.join(" "),
        if opost { "on" } else { "off" },
        if onlcr { "on" } else { "off" }
    )
}

/// The flags read on the master, and whether the slave reports the same.
fn master_flags(pty: &Pty) -> String {
    let m = match termios_of(pty.master) {
        Ok(t) => t,
        Err(e) => return format!("tcgetattr on the master failed: {}", err_text(e)),
    };
    // SAFETY: the slave name is a valid C string.
    let s = unsafe {
        libc::open(
            pty.slave_name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    let same = if s < 0 {
        format!("slave not opened: {}", err_text(errno()))
    } else {
        let r = match termios_of(s) {
            Ok(st) => {
                yes(st.c_lflag == m.c_lflag && st.c_oflag == m.c_oflag && st.c_iflag == m.c_iflag)
                    .to_string()
            }
            Err(e) => format!("slave tcgetattr failed: {}", err_text(e)),
        };
        close(s);
        r
    };
    format!("{} (slave reports the same: {same})", lflags(&m))
}

// ------------------------------------------------------------- terminal (9)

fn terminal() {
    terminal_flags();
    terminal_fionread();
    terminal_echo();
    terminal_typed_ahead();
    terminal_repeat();
}

fn terminal_flags() {
    let pty = match open_pty() {
        Ok(p) => p,
        Err(e) => return fact("terminal master-flags", format!("no answer ({e})")),
    };
    // Before anything opened the slave.
    fact(
        "terminal master-flags before-slave-opened",
        match termios_of(pty.master) {
            Ok(t) => lflags(&t),
            Err(e) => format!("tcgetattr failed: {}", err_text(e)),
        },
    );
    let script = "echo A; read x; stty -echo; echo B; read x; stty -icanon; echo C; read x; stty -echoctl; echo D; read x";
    let pid = match spawn_on(&pty, &["sh", "-c", script], None) {
        Ok(p) => p,
        Err(e) => return fact("terminal master-flags", format!("no answer ({e})")),
    };
    let mut s = Stream::new();
    let steps = [
        ("initial", b"A\r\n"),
        ("after stty -echo", b"B\r\n"),
        ("after stty -icanon", b"C\r\n"),
        ("after stty -echoctl", b"D\r\n"),
    ];
    let mut from = 0;
    for (i, (label, marker)) in steps.iter().enumerate() {
        if i > 0 {
            write_all(pty.master, b"\n");
        }
        match s.until(pty.master, *marker, from, 5000) {
            Some(at) => {
                from = at + marker.len();
                fact(
                    &format!("terminal master-flags {label}"),
                    master_flags(&pty),
                );
            }
            None => {
                fact(
                    &format!("terminal master-flags {label}"),
                    format!("no answer (marker not seen; output {})", show(&s.bytes)),
                );
                break;
            }
        }
    }
    write_all(pty.master, b"\n");
    let st = wait_for(pid, 3000);
    note(format!("flags child: {}", status_text(st)));
    close(pty.master);
}

fn terminal_fionread() {
    let pty = match open_pty() {
        Ok(p) => p,
        Err(e) => return fact("terminal fionread", format!("no answer ({e})")),
    };
    let pid = match spawn_on(&pty, &["sh", "-c", "printf 0123456789; sleep 2"], None) {
        Ok(p) => p,
        Err(e) => return fact("terminal fionread", format!("no answer ({e})")),
    };
    std::thread::sleep(Duration::from_millis(700));
    let mut n: libc::c_int = -1;
    // SAFETY: FIONREAD writes one int.
    let r = unsafe { libc::ioctl(pty.master, libc::FIONREAD as _, &mut n) };
    let mut s = Stream::new();
    s.settle(pty.master, 300, 1500);
    fact(
        "terminal fionread",
        if r == 0 {
            format!(
                "{n} bytes reported with 10 written and unread; then read {}",
                show(&s.bytes)
            )
        } else {
            format!("ioctl failed: {}", err_text(errno()))
        },
    );
    wait_for(pid, 4000);
    close(pty.master);
}

fn terminal_echo() {
    let pty = match open_pty() {
        Ok(p) => p,
        Err(e) => return fact("terminal echo", format!("no answer ({e})")),
    };
    let pid = match spawn_on(&pty, &["cat"], None) {
        Ok(p) => p,
        Err(e) => return fact("terminal echo", format!("no answer ({e})")),
    };
    std::thread::sleep(Duration::from_millis(400));
    fact("terminal echo cat-flags", master_flags(&pty));
    let inputs: [(&str, &[u8]); 3] = [
        ("hello-newline", b"hello\n"),
        ("ab-del-c-newline", b"ab\x7fc\n"),
        ("ctrl-c", b"\x03"),
    ];
    for (label, bytes) in inputs {
        let mut s = Stream::new();
        write_all(pty.master, bytes);
        s.settle(pty.master, 400, 3000);
        fact(
            &format!("terminal echo {label}"),
            format!("wrote {} read {}", show(bytes), show(&s.bytes)),
        );
    }
    fact(
        "terminal echo cat-after-ctrl-c",
        status_text(wait_for(pid, 2000)),
    );
    close(pty.master);

    // The tab on a cat of its own (the first one ended at Ctrl+C).
    let pty = match open_pty() {
        Ok(p) => p,
        Err(e) => return fact("terminal echo tab", format!("no answer ({e})")),
    };
    let pid = match spawn_on(&pty, &["cat"], None) {
        Ok(p) => p,
        Err(e) => return fact("terminal echo tab", format!("no answer ({e})")),
    };
    std::thread::sleep(Duration::from_millis(400));
    let mut s = Stream::new();
    write_all(pty.master, b"\t");
    s.settle(pty.master, 400, 3000);
    fact(
        "terminal echo tab",
        format!("wrote {} read {}", show(b"\t"), show(&s.bytes)),
    );
    // SAFETY: our own child.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    wait_for(pid, 2000);
    close(pty.master);
}

const SECRET: &[u8] = b"Zq7mWx3kPv9Lt";

fn terminal_typed_ahead() {
    let pty = match open_pty() {
        Ok(p) => p,
        Err(e) => return fact("terminal typed-ahead", format!("no answer ({e})")),
    };
    let pid = match spawn_on(
        &pty,
        &[
            "sh",
            "-c",
            "sleep 1; stty -echo; read x; stty echo; echo LEN ${#x}",
        ],
        None,
    ) {
        Ok(p) => p,
        Err(e) => return fact("terminal typed-ahead", format!("no answer ({e})")),
    };
    std::thread::sleep(Duration::from_millis(200));
    let mut s = Stream::new();
    let t0 = Instant::now();
    let mut line = SECRET.to_vec();
    line.push(b'\n');
    write_all(pty.master, &line);
    let start = Instant::now();
    while !s.ended && start.elapsed() < Duration::from_secs(5) {
        s.pump(pty.master, 100);
        if find(&s.bytes, b"LEN", 0).is_some() {
            s.settle(pty.master, 200, 1000);
            break;
        }
    }
    let at = find(&s.bytes, SECRET, 0);
    fact("terminal typed-ahead echoed", yes(at.is_some()));
    let first = s
        .pieces
        .first()
        .map(|(_, t)| t.duration_since(t0).as_micros());
    fact(
        "terminal typed-ahead first-byte-after-write-us",
        first
            .map(|u| u.to_string())
            .unwrap_or_else(|| "nothing read".into()),
    );
    fact("terminal typed-ahead output", show(&s.bytes));
    fact(
        "terminal typed-ahead child",
        status_text(wait_for(pid, 3000)),
    );
    close(pty.master);
}

/// The program for the repeated measure: for each round it writes `P<i>;`,
/// tells the parent on descriptor 3 that the write returned, then reads a
/// line from its terminal (cooked, echo on).
fn echo_child(args: &[String]) {
    let n: usize = args.first().and_then(|a| a.parse().ok()).unwrap_or(200);
    let mut line = String::new();
    for i in 0..n {
        let text = format!("P{i};");
        write_all(1, text.as_bytes());
        write_all(3, b"x");
        line.clear();
        if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
    }
}

fn terminal_repeat() {
    const ROUNDS: usize = 200;
    let pty = match open_pty() {
        Ok(p) => p,
        Err(e) => return fact("terminal repeat", format!("no answer ({e})")),
    };
    let side = pipe();
    let exe = std::env::current_exe().expect("own path");
    let exe = exe.to_string_lossy().into_owned();
    let rounds = ROUNDS.to_string();
    let pid = match spawn_on(
        &pty,
        &[exe.as_str(), "echo-child", rounds.as_str()],
        Some(side[1]),
    ) {
        Ok(p) => p,
        Err(e) => return fact("terminal repeat", format!("no answer ({e})")),
    };
    close(side[1]);
    // Two busy threads, started after the fork.
    let stop = Arc::new(AtomicBool::new(false));
    let busy: Vec<_> = (0..2)
        .map(|_| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            })
        })
        .collect();
    let mut s = Stream::new();
    let mut lat: Vec<u128> = vec![];
    let mut inverted = 0;
    let mut missing = 0;
    let mut cursor = 0;
    for i in 0..ROUNDS {
        if !read_byte(side[0], 5000) {
            missing += ROUNDS - i;
            note(format!("repeat: the program did not report round {i}"));
            break;
        }
        let out = format!("P{i};");
        let echo = format!("k{i}\r\n");
        let t0 = Instant::now();
        write_all(pty.master, format!("k{i}\n").as_bytes());
        let Some(ke) = s.until(pty.master, echo.as_bytes(), cursor, 3000) else {
            missing += 1;
            continue;
        };
        let po = s.until(pty.master, out.as_bytes(), cursor, 1000);
        match po {
            Some(p) if p < ke => {}
            Some(_) | None => inverted += 1,
        }
        if let Some(t) = s.time_of(ke) {
            lat.push(t.duration_since(t0).as_micros());
        }
        cursor = ke + echo.len();
        if let Some(p) = po {
            cursor = cursor.max(p + out.len());
        }
    }
    stop.store(true, Ordering::Relaxed);
    for b in busy {
        let _ = b.join();
    }
    lat.sort_unstable();
    if lat.is_empty() {
        fact(
            "terminal repeat echo-latency-us",
            "no answer (no echo measured)",
        );
    } else {
        fact(
            "terminal repeat echo-latency-us",
            format!(
                "rounds {} min {} median {} max {} (two busy threads, {} processors)",
                lat.len(),
                lat[0],
                lat[lat.len() / 2],
                lat[lat.len() - 1],
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(0)
            ),
        );
    }
    fact(
        "terminal repeat program-output-written-before-key-read-after-echo",
        format!("{inverted} of {ROUNDS} rounds (rounds without an echo: {missing})"),
    );
    fact("terminal repeat child", status_text(wait_for(pid, 3000)));
    close(side[0]);
    close(pty.master);
}

// ------------------------------------------------------------- lock (4)

fn lock() {
    let dir = scratch("lock");
    let path = dir.join("lockfile");
    let cpath = cstr(path.to_str().expect("utf-8 path"));
    // SAFETY: plain file and lock calls on descriptors this probe owns.
    unsafe {
        let fd = libc::open(
            cpath.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC,
            0o600,
        );
        if fd < 0 {
            return fact("lock", format!("no answer (open: {})", err_text(errno())));
        }
        fact("lock first flock-ex", rc(libc::flock(fd, libc::LOCK_EX)));
        fact(
            "lock same-description same-process flock-ex-nb",
            rc(libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB)),
        );
        flush();
        let pid = libc::fork();
        if pid == 0 {
            libc::dup2(fd, 4);
            fact(
                "lock same-description in-child-as-fd-4 flock-ex-nb",
                rc(libc::flock(4, libc::LOCK_EX | libc::LOCK_NB)),
            );
            let f2 = libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
            let r = libc::flock(f2, libc::LOCK_EX | libc::LOCK_NB);
            fact(
                "lock fresh-open in-child flock-ex-nb",
                if r == 0 {
                    "ok (got the lock)".to_string()
                } else {
                    err_text(errno())
                },
            );
            libc::_exit(0);
        }
        wait_for(pid, 5000);
        let f2 = libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        let r = libc::flock(f2, libc::LOCK_EX | libc::LOCK_NB);
        let e = errno();
        fact(
            "lock fresh-open flock-ex-nb",
            if r == 0 {
                "ok (got the lock)".to_string()
            } else {
                format!(
                    "{} (EWOULDBLOCK: {})",
                    err_text(e),
                    yes(e == libc::EWOULDBLOCK)
                )
            },
        );
        let mut fl: libc::flock = std::mem::zeroed();
        fl.l_type = libc::F_WRLCK as _;
        fl.l_whence = libc::SEEK_SET as _;
        fl.l_start = 0;
        fl.l_len = 0;
        let r = libc::fcntl(f2, libc::F_GETLK, &mut fl);
        // The constants are c_int on Linux and c_short on macOS.
        let t = fl.l_type as i64;
        let kind = if t == libc::F_UNLCK as i64 {
            "F_UNLCK (no conflicting lock seen)"
        } else if t == libc::F_WRLCK as i64 {
            "F_WRLCK"
        } else if t == libc::F_RDLCK as i64 {
            "F_RDLCK"
        } else {
            "other"
        };
        fact(
            "lock fcntl-getlk on-flock-held-file",
            if r == 0 {
                format!(
                    "l_type {kind} l_pid {} (this process {})",
                    fl.l_pid,
                    libc::getpid()
                )
            } else {
                err_text(errno())
            },
        );
        close(f2);
        close(fd);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------- descriptors (5)

fn send_fds(sock: RawFd, fds: &[RawFd]) -> Result<(), String> {
    // SAFETY: the message, its one-byte payload and its control buffer live
    // for the call; the CMSG helpers stay inside the buffer they are given.
    unsafe {
        let payload = *b"x";
        let mut iov = libc::iovec {
            iov_base: payload.as_ptr() as *mut _,
            iov_len: 1,
        };
        let data_len = std::mem::size_of_val(fds) as u32;
        let space = libc::CMSG_SPACE(data_len) as usize;
        let mut buf = vec![0u8; space];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = buf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(data_len) as _;
        std::ptr::copy_nonoverlapping(
            fds.as_ptr().cast::<u8>(),
            libc::CMSG_DATA(c),
            data_len as usize,
        );
        if libc::sendmsg(sock, &msg, 0) < 0 {
            return Err(err_text(errno()));
        }
    }
    Ok(())
}

/// Receives with room for `room` descriptors; the descriptors in the
/// control message and the message flags.
fn recv_fds(sock: RawFd, room: usize) -> Result<(Vec<RawFd>, i32), String> {
    // SAFETY: as in `send_fds`; descriptors are read out of the control
    // buffer with unaligned reads.
    unsafe {
        let mut payload = [0u8; 1];
        let mut iov = libc::iovec {
            iov_base: payload.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let space = libc::CMSG_SPACE((room * std::mem::size_of::<RawFd>()) as u32) as usize;
        let mut buf = vec![0u8; space];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = buf.as_mut_ptr().cast();
        // Exactly `room` descriptors: CMSG_SPACE may pad to room for more
        // (on Linux, CMSG_SPACE of one descriptor holds two).
        msg.msg_controllen = libc::CMSG_LEN((room * std::mem::size_of::<RawFd>()) as u32) as _;
        if libc::recvmsg(sock, &mut msg, 0) < 0 {
            return Err(err_text(errno()));
        }
        let mut out = vec![];
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(c);
                let n = ((*c).cmsg_len as usize - (data as usize - c as usize))
                    / std::mem::size_of::<RawFd>();
                for k in 0..n {
                    out.push(std::ptr::read_unaligned(data.cast::<RawFd>().add(k)));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        Ok((out, msg.msg_flags))
    }
}

/// Open descriptors: by listing /dev/fd (less the one the listing uses),
/// and by asking each number up to 4096.
fn fd_counts() -> (usize, usize) {
    let listed = std::fs::read_dir("/dev/fd")
        .map(|d| d.count().saturating_sub(1))
        .unwrap_or(0);
    // SAFETY: a flag read per number.
    let asked = (0..4096)
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0)
        .count();
    (listed, asked)
}

fn descriptors() {
    let mut sv = [0; 2];
    // SAFETY: `sv` has room for two descriptors.
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) } != 0 {
        return fact(
            "descriptors",
            format!("no answer (socketpair: {})", err_text(errno())),
        );
    }
    set_cloexec(sv[0], true);
    set_cloexec(sv[1], true);
    #[cfg(target_os = "macos")]
    {
        let one: libc::c_int = 1;
        for fd in sv {
            // SAFETY: an int option.
            let r = unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&one as *const libc::c_int).cast(),
                    4,
                )
            };
            fact("descriptors so-nosigpipe", rc(r));
        }
    }
    let null = cstr("/dev/null");
    // SAFETY: opening /dev/null.
    let (a, b) = unsafe {
        (
            libc::open(null.as_ptr(), libc::O_RDONLY),
            libc::open(null.as_ptr(), libc::O_RDONLY),
        )
    };

    // Two descriptors, room for four.
    match send_fds(sv[0], &[a, b]).and_then(|()| recv_fds(sv[1], 4)) {
        Ok((got, flags)) => {
            let cloexec: Vec<String> = got.iter().map(|fd| is_cloexec(*fd)).collect();
            fact(
                "descriptors two-sent arrived",
                format!(
                    "{} (close-on-exec on arrival: {}; MSG_CTRUNC: {})",
                    got.len(),
                    cloexec.join(", "),
                    yes(flags & libc::MSG_CTRUNC != 0)
                ),
            );
            got.into_iter().for_each(close);
        }
        Err(e) => fact("descriptors two-sent arrived", format!("no answer ({e})")),
    }

    // Three descriptors, room for one.
    // SAFETY: opening /dev/null.
    let c = unsafe { libc::open(null.as_ptr(), libc::O_RDONLY) };
    let before = fd_counts();
    match send_fds(sv[0], &[a, b, c]).and_then(|()| recv_fds(sv[1], 1)) {
        Ok((got, flags)) => {
            let after = fd_counts();
            fact(
                "descriptors three-sent room-for-one",
                format!(
                    "{} in the control message; MSG_CTRUNC {}; open descriptors by /dev/fd {} -> {}, by number {} -> {} (a rise above {} means the extra ones were installed)",
                    got.len(),
                    if flags & libc::MSG_CTRUNC != 0 {
                        "set"
                    } else {
                        "not set"
                    },
                    before.0,
                    after.0,
                    before.1,
                    after.1,
                    got.len()
                ),
            );
            got.into_iter().for_each(close);
        }
        Err(e) => fact(
            "descriptors three-sent room-for-one",
            format!("no answer ({e})"),
        ),
    }
    close(a);
    close(b);
    close(c);

    // exec of /dev/fd/N with this program.
    let exe = std::env::current_exe().expect("own path");
    let cexe = cstr(exe.to_str().expect("utf-8 path"));
    for variant in ["plain", "close-on-exec", "received"] {
        // SAFETY: opening our own executable.
        let mut fd = unsafe { libc::open(cexe.as_ptr(), libc::O_RDONLY) };
        if fd < 0 {
            fact(
                &format!("descriptors exec-by-path {variant}"),
                format!("no answer (open: {})", err_text(errno())),
            );
            continue;
        }
        match variant {
            "close-on-exec" => set_cloexec(fd, true),
            "received" => match send_fds(sv[0], &[fd]).and_then(|()| recv_fds(sv[1], 1)) {
                Ok((got, _)) if got.len() == 1 => {
                    close(fd);
                    fd = got[0];
                    note(format!(
                        "received descriptor close-on-exec: {}",
                        is_cloexec(fd)
                    ));
                }
                other => {
                    fact(
                        &format!("descriptors exec-by-path {variant}"),
                        format!("no answer (passing failed: {other:?})"),
                    );
                    close(fd);
                    continue;
                }
            },
            _ => set_cloexec(fd, false),
        }
        let path = cstr(&format!("/dev/fd/{fd}"));
        let argv0 = cexe.clone();
        let a1 = cstr("exec-ok");
        let a2 = cstr(variant);
        let argv = [argv0.as_ptr(), a1.as_ptr(), a2.as_ptr(), std::ptr::null()];
        flush();
        // SAFETY: the child only calls execv and _exit.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY: prepared C strings.
            unsafe {
                libc::execv(path.as_ptr(), argv.as_ptr());
                libc::_exit(100 + errno().min(100));
            }
        }
        let st = wait_for(pid, 5000);
        let text = match st {
            Some(s) if libc::WIFEXITED(s) && libc::WEXITSTATUS(s) >= 100 => {
                format!("exec failed: {}", err_text(libc::WEXITSTATUS(s) - 100))
            }
            other => status_text(other),
        };
        fact(&format!("descriptors exec-by-path {variant} result"), text);
        close(fd);
    }
    close(sv[0]);
    close(sv[1]);
}

// ------------------------------------------------------------- paths (11)

fn paths() {
    for p in ["/etc", "/var", "/tmp", "/etc/passwd"] {
        let answer = match std::fs::symlink_metadata(p) {
            Ok(m) if m.file_type().is_symlink() => {
                format!(
                    "a link to {}",
                    std::fs::read_link(p)
                        .map(|t| t.display().to_string())
                        .unwrap_or_else(|e| e.to_string())
                )
            }
            Ok(_) => "not a link".into(),
            Err(e) => format!("no answer ({e})"),
        };
        fact(&format!("paths {p}"), answer);
    }
    for p in ["/etc/passwd", "/var/root", "/tmp"] {
        fact(
            &format!("paths canonicalize {p}"),
            std::fs::canonicalize(p)
                .map(|c| c.display().to_string())
                .unwrap_or_else(|e| format!("failed: {e}")),
        );
    }
    match std::fs::read_to_string("/etc/passwd") {
        Ok(text) => {
            let root = text.lines().find(|l| l.starts_with("root:"));
            fact("paths /etc/passwd holds root", yes(root.is_some()));
            if let Some(line) = root {
                fact(
                    "paths /etc/passwd root home",
                    line.split(':').nth(5).unwrap_or("?"),
                );
            }
            fact(
                "paths /etc/passwd lines",
                text.lines().filter(|l| !l.starts_with('#')).count(),
            );
        }
        Err(e) => fact("paths /etc/passwd", format!("no answer ({e})")),
    }
    let name = cstr("root");
    // SAFETY: getpwnam returns a static record or null; read at once.
    unsafe {
        let pw = libc::getpwnam(name.as_ptr());
        if pw.is_null() {
            fact("paths getpwnam root", "not found");
        } else {
            fact(
                "paths getpwnam root home",
                CStr::from_ptr((*pw).pw_dir).to_string_lossy(),
            );
        }
    }
}

// ------------------------------------------------------------- launchd job (6)

/// The program of a launchd job: forks a child that (with `setsid`) leaves
/// the job's process group, writes its pid to the given file and sleeps a
/// minute; the job itself then exits.
fn launchd_job(args: &[String]) {
    let (Some(mode), Some(pidfile)) = (args.first(), args.get(1)) else {
        eprintln!("usage: launchd-job setsid|plain PIDFILE");
        std::process::exit(2);
    };
    let ready = pipe();
    flush();
    // SAFETY: the child only calls async-signal-safe functions until it has
    // written its file; then it sleeps and exits.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        if mode == "setsid" {
            // SAFETY: no preconditions.
            unsafe {
                libc::setsid();
            }
        }
        // SAFETY: no preconditions.
        let me = unsafe { libc::getpid() };
        let tmp = format!("{pidfile}.tmp");
        let _ = std::fs::write(&tmp, me.to_string());
        let _ = std::fs::rename(&tmp, pidfile);
        write_all(ready[1], b"x");
        std::thread::sleep(Duration::from_secs(60));
        // SAFETY: ends the child.
        unsafe { libc::_exit(0) };
    }
    read_byte(ready[0], 5000);
    println!("job {mode}: child {pid} started, job exits");
}

// ------------------------------------------------------------- macOS only

#[cfg(not(target_os = "macos"))]
mod mac {
    fn none(name: &str) {
        super::fact(name, "not on this system");
    }
    pub fn peer() {
        none("peer")
    }
    pub fn exit_watch() {
        none("exit-watch")
    }
    pub fn identity() {
        none("identity")
    }
    pub fn launchd() {
        none("launchd")
    }
    pub fn sock_listen(_: &[String]) {
        none("account listen")
    }
    pub fn sock_connect(_: &[String]) {
        none("account connect")
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;

    fn peer_of(fd: RawFd) -> String {
        // SAFETY: out-parameters of the right sizes.
        unsafe {
            let mut uid: libc::uid_t = 0;
            let mut gid: libc::gid_t = 0;
            let ids = if libc::getpeereid(fd, &mut uid, &mut gid) == 0 {
                format!("getpeereid uid {uid} gid {gid}")
            } else {
                format!("getpeereid failed: {}", err_text(errno()))
            };
            let mut pid: libc::pid_t = 0;
            let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
            let p = if libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            ) == 0
            {
                format!("LOCAL_PEERPID {pid}")
            } else {
                format!("LOCAL_PEERPID failed: {}", err_text(errno()))
            };
            format!("{ids}; {p}")
        }
    }

    pub fn peer() {
        let mut sv = [0; 2];
        // SAFETY: room for two descriptors.
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) } != 0 {
            return fact(
                "peer",
                format!("no answer (socketpair: {})", err_text(errno())),
            );
        }
        // SAFETY: no preconditions.
        let me = unsafe { libc::getpid() };
        fact(
            "peer before-fork end-0",
            format!("{} (this process {me})", peer_of(sv[0])),
        );
        fact(
            "peer before-fork end-1",
            format!("{} (this process {me})", peer_of(sv[1])),
        );
        let a = pipe();
        let b = pipe();
        flush();
        // SAFETY: the child uses only plain system calls and our printing.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY: no preconditions.
            let child = unsafe { libc::getpid() };
            fact(
                "peer after-fork child end-1",
                format!("{} (child {child}, parent {me})", peer_of(sv[1])),
            );
            fact(
                "peer after-fork child end-0",
                format!("{} (child {child}, parent {me})", peer_of(sv[0])),
            );
            write_all(a[1], b"x");
            read_byte(b[0], 5000);
            close(sv[0]);
            write_all(sv[1], b"y");
            fact(
                "peer child end-1 after-child-closed-end-0-and-wrote",
                format!("{} (child {child}, parent {me})", peer_of(sv[1])),
            );
            write_all(a[1], b"x");
            read_byte(b[0], 5000);
            // SAFETY: ends the child.
            unsafe { libc::_exit(0) };
        }
        read_byte(a[0], 5000);
        fact(
            "peer after-fork parent end-0",
            format!("{} (child {pid}, parent {me})", peer_of(sv[0])),
        );
        fact(
            "peer after-fork parent end-1",
            format!("{} (child {pid}, parent {me})", peer_of(sv[1])),
        );
        close(sv[1]);
        write_all(b[1], b"x");
        read_byte(sv[0], 5000);
        read_byte(a[0], 5000);
        fact(
            "peer parent end-0 after-parent-closed-end-1-and-child-wrote",
            format!("{} (child {pid}, parent {me})", peer_of(sv[0])),
        );
        write_all(b[1], b"x");
        wait_for(pid, 5000);
        fact(
            "peer parent end-0 after-child-exited",
            format!("{} (child {pid} gone)", peer_of(sv[0])),
        );
        close(sv[0]);
    }

    pub fn bsdinfo(pid: libc::pid_t) -> Result<libc::proc_bsdinfo, String> {
        // SAFETY: proc_bsdinfo is plain data; the size is passed.
        unsafe {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            );
            if n == size {
                Ok(info)
            } else {
                Err(format!(
                    "proc_pidinfo returned {n} of {size}: {}",
                    err_text(errno())
                ))
            }
        }
    }

    fn kevent_exit(kq: RawFd, pid: libc::pid_t, fflags: u32) -> libc::c_int {
        // SAFETY: one change record, no events wanted.
        unsafe {
            let mut ch: libc::kevent = std::mem::zeroed();
            ch.ident = pid as libc::uintptr_t;
            ch.filter = libc::EVFILT_PROC;
            ch.flags = libc::EV_ADD | libc::EV_ONESHOT;
            ch.fflags = fflags;
            libc::kevent(kq, &ch, 1, std::ptr::null_mut(), 0, std::ptr::null())
        }
    }

    /// Waits up to `ms` for one event; (fflags, data) when it came.
    fn kevent_wait(kq: RawFd, ms: i64) -> Option<(u32, isize)> {
        // SAFETY: room for one event; a timeout.
        unsafe {
            let mut ev: libc::kevent = std::mem::zeroed();
            let ts = libc::timespec {
                tv_sec: (ms / 1000) as _,
                tv_nsec: ((ms % 1000) * 1_000_000) as _,
            };
            let n = libc::kevent(kq, std::ptr::null(), 0, &mut ev, 1, &ts);
            if n == 1 {
                Some((ev.fflags, ev.data as isize))
            } else {
                None
            }
        }
    }

    fn watch(label: &str, kq: RawFd, pid: libc::pid_t, go: RawFd) {
        let mut r = kevent_exit(kq, pid, libc::NOTE_EXIT | libc::NOTE_EXITSTATUS);
        fact(
            &format!("exit-watch {label} register NOTE_EXIT|NOTE_EXITSTATUS"),
            rc(r),
        );
        if r != 0 {
            r = kevent_exit(kq, pid, libc::NOTE_EXIT);
            fact(
                &format!("exit-watch {label} register NOTE_EXIT alone"),
                rc(r),
            );
            if r != 0 {
                return;
            }
        }
        let t0 = Instant::now();
        write_all(go, b"x");
        match kevent_wait(kq, 5000) {
            Some((ff, data)) => {
                let exitstatus = ff & libc::NOTE_EXITSTATUS != 0;
                let decoded = if libc::WIFEXITED(data as i32) {
                    format!("exit {}", libc::WEXITSTATUS(data as i32))
                } else {
                    format!("raw {data:#x}")
                };
                fact(
                    &format!("exit-watch {label} fired"),
                    format!(
                        "yes, {} us after the exit was asked for",
                        t0.elapsed().as_micros()
                    ),
                );
                fact(
                    &format!("exit-watch {label} exit-status"),
                    format!(
                        "NOTE_EXITSTATUS in fflags: {}; data {data} ({decoded}; the process ended with exit 7)",
                        yes(exitstatus)
                    ),
                );
            }
            None => fact(
                &format!("exit-watch {label} fired"),
                "no (nothing within 5 s)",
            ),
        }
    }

    pub fn exit_watch() {
        // SAFETY: plain system calls.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return fact(
                "exit-watch",
                format!("no answer (kqueue: {})", err_text(errno())),
            );
        }
        // A grandchild whose parent exits: launchd becomes its parent.
        let pids = pipe();
        let go = pipe();
        flush();
        // SAFETY: both children use only plain system calls.
        let a = unsafe { libc::fork() };
        if a == 0 {
            let g = unsafe { libc::fork() };
            if g == 0 {
                read_byte(go[0], 20_000);
                unsafe { libc::_exit(7) };
            }
            write_all(pids[1], &g.to_ne_bytes());
            unsafe { libc::_exit(0) };
        }
        wait_for(a, 5000);
        let g = match read_some_n(pids[0], 4) {
            Some(b) if b.len() == 4 => libc::pid_t::from_ne_bytes([b[0], b[1], b[2], b[3]]),
            _ => return fact("exit-watch", "no answer (grandchild pid not read)"),
        };
        let start = Instant::now();
        let mut ppid = String::from("?");
        while start.elapsed() < Duration::from_secs(2) {
            match bsdinfo(g) {
                Ok(i) => {
                    ppid = i.pbi_ppid.to_string();
                    if i.pbi_ppid == 1 {
                        break;
                    }
                }
                Err(e) => ppid = e,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        fact(
            "exit-watch not-our-child parent-pid",
            format!("{ppid} (1 is launchd)"),
        );
        watch("not-our-child", kq, g, go[1]);

        // A direct child, for comparison.
        let go2 = pipe();
        flush();
        let c = unsafe { libc::fork() };
        if c == 0 {
            read_byte(go2[0], 20_000);
            unsafe { libc::_exit(7) };
        }
        watch("own-child", kq, c, go2[1]);
        wait_for(c, 3000);
        close(kq);
    }

    fn start_of(i: &libc::proc_bsdinfo) -> String {
        format!("{}.{:06}", i.pbi_start_tvsec, i.pbi_start_tvusec)
    }

    fn start_us(i: &libc::proc_bsdinfo) -> i128 {
        i128::from(i.pbi_start_tvsec) * 1_000_000 + i128::from(i.pbi_start_tvusec)
    }

    /// A forked child that waits on a pipe, then (when `exec`) runs
    /// `sleep 30`, else exits.
    fn waiting_child(exec: bool) -> (libc::pid_t, RawFd) {
        let go = pipe();
        let sleep = cstr("/bin/sleep");
        let thirty = cstr("30");
        let argv = [sleep.as_ptr(), thirty.as_ptr(), std::ptr::null()];
        flush();
        // SAFETY: the child uses only plain system calls and execv.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            read_byte(go[0], 30_000);
            unsafe {
                if exec {
                    libc::execv(sleep.as_ptr(), argv.as_ptr());
                }
                libc::_exit(0);
            }
        }
        close(go[0]);
        (pid, go[1])
    }

    pub fn identity() {
        // SAFETY: no preconditions.
        let (me, uid, euid) = unsafe { (libc::getpid(), libc::getuid(), libc::geteuid()) };
        // A child with the pty slave as its controlling terminal.
        let pty = match open_pty() {
            Ok(p) => p,
            Err(e) => return fact("identity", format!("no answer ({e})")),
        };
        let pid = match spawn_on(&pty, &["/bin/sleep", "30"], None) {
            Ok(p) => p,
            Err(e) => return fact("identity", format!("no answer ({e})")),
        };
        std::thread::sleep(Duration::from_millis(300));
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: a valid path and stat buffer.
        let sr = unsafe { libc::stat(pty.slave_name.as_ptr(), &mut st) };
        match (
            bsdinfo(pid),
            bsdinfo(pid).and_then(|a| {
                std::thread::sleep(Duration::from_millis(100));
                bsdinfo(pid).map(|b| (a, b))
            }),
        ) {
            (Ok(i), Ok((x, y))) => {
                fact(
                    "identity start-time",
                    format!("{} (seconds.microseconds)", start_of(&i)),
                );
                fact(
                    "identity start-time stable-across-two-reads",
                    format!(
                        "{} ({} then {})",
                        yes(start_us(&x) == start_us(&y)),
                        start_of(&x),
                        start_of(&y)
                    ),
                );
                fact(
                    "identity e_tdev vs slave st_rdev",
                    if sr == 0 {
                        format!(
                            "e_tdev {:#x}, st_rdev {:#x} of {}: equal {}",
                            i.e_tdev,
                            st.st_rdev as u32,
                            pty.slave_name.to_string_lossy(),
                            yes(i.e_tdev == st.st_rdev as u32)
                        )
                    } else {
                        format!(
                            "e_tdev {:#x}; stat of the slave failed: {}",
                            i.e_tdev,
                            err_text(errno())
                        )
                    },
                );
                fact(
                    "identity e_tpgid",
                    format!("{} (child pid {pid})", i.e_tpgid),
                );
                fact(
                    "identity accounts",
                    format!(
                        "pbi_ruid {} pbi_uid {} (this process uid {uid} euid {euid})",
                        i.pbi_ruid, i.pbi_uid
                    ),
                );
                fact("identity status of a sleeping child", i.pbi_status);
            }
            (a, b) => fact(
                "identity",
                format!("no answer ({:?} / {:?})", a.err(), b.err()),
            ),
        }
        // SAFETY: our own child.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        wait_for(pid, 2000);
        close(pty.master);
        match bsdinfo(me) {
            Ok(i) => fact(
                "identity e_tdev of a process without a terminal (this probe)",
                format!("{:#x}", i.e_tdev),
            ),
            Err(e) => fact("identity e_tdev of this probe", format!("no answer ({e})")),
        }

        // Two processes started one after the other.
        let (p1, g1) = waiting_child(false);
        let (p2, g2) = waiting_child(false);
        match (bsdinfo(p1), bsdinfo(p2)) {
            (Ok(a), Ok(b)) => fact(
                "identity start-time two-in-a-row",
                format!(
                    "{} and {}: differ {} (by {} us)",
                    start_of(&a),
                    start_of(&b),
                    yes(start_us(&a) != start_us(&b)),
                    start_us(&b) - start_us(&a)
                ),
            ),
            (a, b) => fact(
                "identity start-time two-in-a-row",
                format!("no answer ({:?} / {:?})", a.err(), b.err()),
            ),
        }
        write_all(g1, b"x");
        write_all(g2, b"x");
        wait_for(p1, 2000);
        wait_for(p2, 2000);
        close(g1);
        close(g2);

        // Across exec.
        let (p, g) = waiting_child(true);
        let before = bsdinfo(p);
        write_all(g, b"x");
        std::thread::sleep(Duration::from_millis(300));
        let after = bsdinfo(p);
        match (before, after) {
            (Ok(a), Ok(b)) => fact(
                "identity start-time unchanged-by-exec",
                format!(
                    "{} ({} then {}; name after exec {})",
                    yes(start_us(&a) == start_us(&b)),
                    start_of(&a),
                    start_of(&b),
                    unsafe { CStr::from_ptr(b.pbi_comm.as_ptr()) }.to_string_lossy()
                ),
            ),
            (a, b) => fact(
                "identity start-time unchanged-by-exec",
                format!("no answer ({:?} / {:?})", a.err(), b.err()),
            ),
        }
        unsafe { libc::kill(p, libc::SIGKILL) };
        wait_for(p, 2000);
        close(g);

        // A zombie.
        let (z, gz) = waiting_child(false);
        write_all(gz, b"x");
        std::thread::sleep(Duration::from_millis(300));
        fact(
            "identity zombie",
            match bsdinfo(z) {
                Ok(i) => format!(
                    "proc_pidinfo works; pbi_status {} (SZOMB is {}); start {}",
                    i.pbi_status,
                    libc::SZOMB,
                    start_of(&i)
                ),
                Err(e) => format!("proc_pidinfo fails: {e}"),
            },
        );
        wait_for(z, 2000);
        close(gz);

        // Our own path.
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: the buffer has the size passed.
        let n = unsafe { libc::proc_pidpath(me, buf.as_mut_ptr().cast(), buf.len() as u32) };
        let path = if n > 0 {
            String::from_utf8_lossy(&buf[..n as usize]).into_owned()
        } else {
            format!("failed: {}", err_text(errno()))
        };
        fact(
            "identity proc_pidpath of this process",
            format!(
                "{path} (current_exe {})",
                std::env::current_exe()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            ),
        );
    }

    fn launchctl(args: &[&str]) -> (i32, String) {
        match Command::new("launchctl").args(args).output() {
            Ok(o) => {
                let mut t = String::from_utf8_lossy(&o.stdout).into_owned();
                t.push_str(&String::from_utf8_lossy(&o.stderr));
                (o.status.code().unwrap_or(-1), t)
            }
            Err(e) => (-1, e.to_string()),
        }
    }

    fn one_line(s: &str) -> String {
        let t: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
        t.chars().take(300).collect()
    }

    fn alive(pid: libc::pid_t) -> bool {
        // SAFETY: a signal-0 probe.
        unsafe { libc::kill(pid, 0) == 0 || errno() == libc::EPERM }
    }

    pub fn launchd() {
        // SAFETY: no preconditions.
        let uid = unsafe { libc::getuid() };
        let gui = format!("gui/{uid}");
        let (code, _) = launchctl(&["print", &gui]);
        let domain = if code == 0 {
            gui.clone()
        } else {
            format!("user/{uid}")
        };
        fact(
            "launchd gui-domain exists",
            format!(
                "{} (launchctl print {gui} exit {code}); using {domain}",
                yes(code == 0)
            ),
        );
        let dir = scratch("launchd");
        let exe = std::env::current_exe().expect("own path");
        let variants = [(true, false), (true, true), (false, false), (false, true)];
        let mut jobs = vec![];
        for (setsid, abandon) in variants {
            let mode = if setsid { "setsid" } else { "plain" };
            let tag = format!("{mode}-{}", if abandon { "abandon" } else { "default" });
            let label = format!("local.facts.probe.{tag}.{}", now_us());
            let pidfile = dir.join(format!("{tag}.pid"));
            let log = dir.join(format!("{tag}.log"));
            let abandon_key = if abandon {
                "  <key>AbandonProcessGroup</key>\n  <true/>\n"
            } else {
                ""
            };
            let plist = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                 <plist version=\"1.0\">\n<dict>\n\
                 \x20 <key>Label</key>\n  <string>{label}</string>\n\
                 \x20 <key>ProgramArguments</key>\n  <array>\n    <string>{}</string>\n    <string>launchd-job</string>\n    <string>{mode}</string>\n    <string>{}</string>\n  </array>\n\
                 \x20 <key>RunAtLoad</key>\n  <true/>\n\
                 {abandon_key}\
                 \x20 <key>StandardOutPath</key>\n  <string>{}</string>\n\
                 \x20 <key>StandardErrorPath</key>\n  <string>{}</string>\n\
                 </dict>\n</plist>\n",
                exe.display(),
                pidfile.display(),
                log.display(),
                log.display()
            );
            let plist_path = dir.join(format!("{tag}.plist"));
            std::fs::write(&plist_path, plist).expect("plist written");
            let (code, out) = launchctl(&["bootstrap", &domain, plist_path.to_str().unwrap()]);
            fact(
                &format!("launchd {tag} bootstrap"),
                format!("exit {code} {}", one_line(&out)),
            );
            jobs.push((tag, label, pidfile, log, code == 0));
        }
        // Wait for each job's child to write its pid.
        let mut pids = vec![];
        for (tag, _, pidfile, _, ok) in &jobs {
            let start = Instant::now();
            let mut pid = None;
            while *ok && start.elapsed() < Duration::from_secs(10) {
                if let Some(p) = std::fs::read_to_string(pidfile)
                    .ok()
                    .and_then(|t| t.trim().parse::<libc::pid_t>().ok())
                {
                    pid = Some(p);
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if pid.is_none() {
                fact(
                    &format!("launchd {tag} child"),
                    "no answer (the child never wrote its pid)",
                );
            }
            pids.push(pid);
        }
        std::thread::sleep(Duration::from_secs(10));
        for ((tag, label, _, log, _), pid) in jobs.iter().zip(&pids) {
            let Some(pid) = *pid else { continue };
            let pg = bsdinfo(pid)
                .map(|i| format!("ppid {} pgid {}", i.pbi_ppid, i.pbi_pgid))
                .unwrap_or_else(|e| e);
            fact(
                &format!("launchd {tag} child alive after 10 s"),
                format!("{} (pid {pid}; {pg})", yes(alive(pid))),
            );
            let target = format!("{domain}/{label}");
            let (code, out) = launchctl(&["print", &target]);
            let keep: Vec<&str> = out
                .lines()
                .map(str::trim)
                .filter(|l| {
                    l.starts_with("state")
                        || l.starts_with("last exit")
                        || l.starts_with("pid")
                        || l.starts_with("runs")
                        || l.contains("abandon")
                })
                .collect();
            fact(
                &format!("launchd {tag} print"),
                format!("exit {code}: {}", keep.join("; ")),
            );
            if let Ok(t) = std::fs::read_to_string(log) {
                note(format!("{tag} job output: {}", one_line(&t)));
            }
            let (code, out) = launchctl(&["bootout", &target]);
            note(format!("{tag} bootout exit {code} {}", one_line(&out)));
            std::thread::sleep(Duration::from_millis(500));
            fact(
                &format!("launchd {tag} child alive after bootout"),
                yes(alive(pid)),
            );
            // SAFETY: the probe's own child process.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        for ((_, label, _, _, ok), pid) in jobs.iter().zip(&pids) {
            if *ok && pid.is_none() {
                launchctl(&["bootout", &format!("{domain}/{label}")]);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        match Command::new("sudo")
            .args(["-n", "launchctl", "print", "user/0"])
            .output()
        {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stdout).into_owned()
                    + &String::from_utf8_lossy(&o.stderr);
                fact(
                    "launchd user/0 domain",
                    format!(
                        "exit {} {}",
                        o.status.code().unwrap_or(-1),
                        one_line(&text.lines().take(6).collect::<Vec<_>>().join(" | "))
                    ),
                );
            }
            Err(e) => fact("launchd user/0 domain", format!("no answer ({e})")),
        }
    }

    pub fn sock_listen(args: &[String]) {
        use std::os::fd::AsRawFd;
        // SAFETY: bounds this helper's life.
        unsafe { libc::alarm(20) };
        let Some(path) = args.first() else { return };
        let _ = std::fs::remove_file(path);
        let l = match std::os::unix::net::UnixListener::bind(path) {
            Ok(l) => l,
            Err(e) => return fact("account listen", format!("bind failed: {e}")),
        };
        fact(
            "account listen",
            format!("bound {path} as uid {}", unsafe { libc::getuid() }),
        );
        for _ in 0..2 {
            match l.accept() {
                Ok((s, _)) => {
                    fact("account listener sees peer", peer_of(s.as_raw_fd()));
                    let _ = (&s).write_all(b"x");
                }
                Err(e) => return fact("account listen accept", format!("failed: {e}")),
            }
        }
    }

    pub fn sock_connect(args: &[String]) {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        // SAFETY: bounds this helper's life.
        unsafe { libc::alarm(10) };
        let Some(path) = args.first() else { return };
        let who = unsafe { libc::getuid() };
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(mut s) => {
                fact(
                    &format!("account connect as uid {who}"),
                    format!("ok; {}", peer_of(s.as_raw_fd())),
                );
                let mut b = [0u8; 1];
                let _ = s.read(&mut b);
            }
            Err(e) => fact(
                &format!("account connect as uid {who}"),
                format!("failed: {e}"),
            ),
        }
    }
}
