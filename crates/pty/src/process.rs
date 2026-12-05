//! Facts about processes where the system has no proc file system
//! (macOS): a process's parent, group, terminal foreground group, owner,
//! name, state, start time and controlling terminal; its command line; its current folder; the session it
//! belongs to; the list of every process; and an account's login shell.
//!
//! Linux reads these from `/proc` in the crates that ask, without
//! `unsafe`. macOS has no `/proc`: its answers come from `libproc`
//! (`proc_pidinfo`, `proc_listallpids`), `sysctl` and `getpwuid_r`, which
//! only this crate may call (`sys/facts.rs`, one narrow function per fact,
//! each `unsafe` block with its argument). What each call answers is
//! turned into a fact here, by plain functions over bytes and numbers that
//! every platform compiles and tests, so the parsing that macOS runs is
//! checked on Linux today with made-up and hostile buffers.
//!
//! Every answer is something a program may have made of itself (its name,
//! its arguments, the folder it moved to): untrusted, only shown or
//! compared, never run. Where the system cannot tell a fact, the answer is
//! `None`, as a failed read of `/proc` is on Linux.
//!
//! Layouts and constants are those the `libc` crate (0.2.191) declares
//! for Apple targets; `sys/facts.rs` names the file and line of each and
//! checks the sizes at compile time.

use std::ffi::OsString;
use std::path::PathBuf;

/// `p_stat` of a process that ended and waits to be reaped (`SZOMB` in
/// `<sys/proc.h>`; `libc` 0.2.191 `src/unix/bsd/apple/mod.rs:4467`).
pub const SZOMB: u32 = 5;

/// Most arguments of a command line kept.
pub const MAX_ARGS: usize = 32;

/// Largest command-line buffer asked for, in bytes. The system's own limit
/// (`KERN_ARGMAX`) is used when it is smaller.
pub const MAX_ARGS_BYTES: usize = 4 << 20;

/// Longest login shell path kept, in bytes.
pub const MAX_SHELL: usize = 4096;

/// The terminal device of a process that has no controlling terminal
/// (`NODEV` in `<sys/types.h>`: macOS reports it as `0xffffffff`).
pub const NO_TERMINAL: u32 = u32::MAX;

/// What the system's process table says of one process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    /// The parent's process id (0 for the first process).
    pub ppid: u32,
    /// The process group.
    pub pgid: u32,
    /// The foreground process group of the process's controlling
    /// terminal; `None` when it has none (or the system says 0).
    pub tpgid: Option<u32>,
    /// The effective uid.
    pub euid: u32,
    /// The real uid.
    pub ruid: u32,
    /// The process ended and waits to be reaped.
    pub ended: bool,
    /// When the process started, in microseconds since the epoch. With
    /// the process id it names one process: an id is reused, a start time
    /// with it is not.
    pub started_us: u64,
    /// The device number of the process's controlling terminal; `None`
    /// when it has none.
    pub terminal: Option<u32>,
    /// The program's name as the process table keeps it (the longer name
    /// when there is one, else the short one), without control
    /// characters; `None` when empty. Untrusted.
    pub name: Option<String>,
}

/// The fields of macOS's `struct proc_bsdinfo` that [`Facts`] is made of,
/// copied out one by one so that the interpretation is plain code.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BsdInfo {
    /// `pbi_status` (`p_stat`).
    pub status: u32,
    /// `pbi_ppid`.
    pub ppid: u32,
    /// `pbi_pgid`.
    pub pgid: u32,
    /// `e_tpgid`.
    pub tpgid: u32,
    /// `pbi_uid` (the effective uid).
    pub uid: u32,
    /// `pbi_ruid`.
    pub ruid: u32,
    /// `pbi_comm` (`MAXCOMLEN` bytes, NUL-terminated when shorter).
    pub comm: [u8; 16],
    /// `pbi_name` (`2 * MAXCOMLEN` bytes, NUL-terminated when shorter).
    pub name: [u8; 32],
    /// `pbi_start_tvsec` and `pbi_start_tvusec` as one count of
    /// microseconds ([`start_us`]).
    pub started_us: u64,
    /// `e_tdev`: the controlling terminal's device, [`NO_TERMINAL`] for
    /// none.
    pub tdev: u32,
}

/// A start time given as seconds and microseconds, as one count of
/// microseconds. Saturates instead of wrapping, so that two different
/// answers never come out equal by overflow (a saturated value is
/// compared like any other and only ever equals itself).
#[must_use]
pub fn start_us(sec: u64, usec: u64) -> u64 {
    sec.saturating_mul(1_000_000).saturating_add(usec)
}

impl BsdInfo {
    /// The facts these fields say.
    #[must_use]
    pub fn facts(&self) -> Facts {
        let name = shown_name(until_nul(&self.name)).or_else(|| shown_name(until_nul(&self.comm)));
        Facts {
            ppid: self.ppid,
            pgid: self.pgid,
            tpgid: (self.tpgid > 0).then_some(self.tpgid),
            euid: self.uid,
            ruid: self.ruid,
            ended: self.status == SZOMB,
            started_us: self.started_us,
            terminal: (self.tdev != NO_TERMINAL).then_some(self.tdev),
            name,
        }
    }
}

/// The bytes of a fixed C character array up to its first NUL, or all of
/// them when it has none.
#[must_use]
pub fn until_nul(bytes: &[u8]) -> &[u8] {
    bytes
        .iter()
        .position(|&b| b == 0)
        .map_or(bytes, |n| &bytes[..n])
}

/// A name for showing: lossy UTF-8, control characters dropped, trimmed;
/// `None` when nothing is left.
fn shown_name(bytes: &[u8]) -> Option<String> {
    let s: String = String::from_utf8_lossy(bytes)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

/// The arguments in a `KERN_PROCARGS2` buffer, at most `max_args` of them.
///
/// The layout (`sysctl` `KERN_PROCARGS2`, as Apple's own `ps` reads it;
/// from memory, not verified against a Mac): a C `int` holding `argc` in
/// the machine's byte order, the executable's path with its NUL, NUL
/// padding, then `argc` NUL-terminated arguments, then the environment.
///
/// `None` for a buffer too short to hold `argc`, a negative `argc`, or an
/// executable path without its NUL. Never more than `argc` arguments, so
/// the environment that follows is never read as arguments; when the
/// buffer ends before `argc` arguments, the complete ones found are
/// returned and a last one without its NUL is dropped. An empty first
/// argument cannot be told from the padding and is skipped with it.
#[must_use]
pub fn parse_procargs2(buf: &[u8], max_args: usize) -> Option<Vec<&[u8]>> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    let argc = usize::try_from(argc).ok()?;
    let rest = &buf[4..];
    let path_end = rest.iter().position(|&b| b == 0)?;
    let mut at = path_end;
    while rest.get(at) == Some(&0) {
        at += 1;
    }
    let mut rest = &rest[at..];
    let want = argc.min(max_args);
    let mut args = Vec::with_capacity(want.min(MAX_ARGS));
    while args.len() < want {
        let Some(n) = rest.iter().position(|&b| b == 0) else {
            break;
        };
        args.push(&rest[..n]);
        rest = &rest[n + 1..];
    }
    Some(args)
}

/// The script a command line runs, when it looks like the kernel's own
/// start of a `#!` script: the word after the interpreter (after one
/// option word the `#!` line may add), and only when it is a path (holds a
/// `/`, as the kernel passes the path the script was started by). A
/// person's `sh x.sh` names a script without a folder and is not one.
#[must_use]
pub fn script_candidate<'a>(args: &[&'a [u8]]) -> Option<&'a [u8]> {
    let mut rest = args.get(1..)?.iter();
    let first = *rest.next()?;
    let candidate = if first.starts_with(b"-") {
        *rest.next()?
    } else {
        first
    };
    candidate.contains(&b'/').then_some(candidate)
}

/// Whether the first bytes of a file are a `#!` line that names its
/// interpreter directly (not through `env`, after which Linux, too, names
/// the program `env` started rather than the script).
#[must_use]
pub fn direct_interpreter(head: &[u8]) -> bool {
    let Some(line) = head.strip_prefix(b"#!") else {
        return false;
    };
    let line = line.split(|&b| b == b'\n').next().unwrap_or(line);
    let Some(word) = line
        .split(|b| b.is_ascii_whitespace())
        .find(|w| !w.is_empty())
    else {
        return false;
    };
    let name = word.rsplit(|&b| b == b'/').next().unwrap_or(word);
    !name.is_empty() && name != b"env"
}

/// The name Linux gives a process that runs a `#!` script (the script's
/// file name), from its command line: `None` when it runs no script.
/// macOS names such a process after its interpreter; this is what makes
/// `program` the same on both. The script's first bytes are read through
/// `head` (at most 256 of a regular file, never waiting).
#[must_use]
pub fn script_name(
    args: &[&[u8]],
    folder: Option<&std::path::Path>,
    head: &dyn Fn(&std::path::Path) -> Option<Vec<u8>>,
) -> Option<String> {
    use std::os::unix::ffi::OsStrExt as _;
    let candidate = script_candidate(args)?;
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(candidate));
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        folder?.join(path)
    };
    if !direct_interpreter(&head(&path)?) {
        return None;
    }
    shown_name(until_nul(path.file_name()?.as_bytes()))
}

/// The first bytes (at most 256) of the regular file at `path`, opened
/// without waiting (a FIFO or a device never blocks here) and checked to
/// be a regular file before anything is read.
#[must_use]
pub fn file_head(path: &std::path::Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOCTTY).bits() as i32)
        .open(path)
        .ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut head = Vec::with_capacity(256);
    f.take(256).read_to_end(&mut head).ok()?;
    Some(head)
}

/// [`script_name`] of process `pid` (macOS: its command line and current
/// folder from the process table); `None` elsewhere or when it runs no
/// script.
#[must_use]
pub fn running_script(pid: u32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let raw = command_line(pid)?;
        let args: Vec<&[u8]> = raw.iter().map(Vec::as_slice).collect();
        script_name(&args, current_folder(pid).as_deref(), &file_head)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// A folder from a fixed C path buffer (`vip_path`, `MAXPATHLEN` bytes):
/// the bytes up to the first NUL, when they make an absolute path; `None`
/// for an empty or relative one.
#[must_use]
pub fn folder_from(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = until_nul(bytes);
    (path.first() == Some(&b'/')).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
}

/// A login shell from the bytes of a `pw_shell` field: an absolute path
/// of at most [`MAX_SHELL`] bytes without control characters; `None`
/// otherwise.
#[must_use]
pub fn shell_from(bytes: &[u8]) -> Option<OsString> {
    use std::os::unix::ffi::OsStrExt as _;
    let ok = bytes.first() == Some(&b'/')
        && bytes.len() <= MAX_SHELL
        && !bytes.iter().any(|b| b.is_ascii_control());
    ok.then(|| std::ffi::OsStr::from_bytes(bytes).to_owned())
}

/// The process ids in a buffer the system filled, given the count it
/// reported: never more than the buffer holds, whatever the count says
/// (a negative one counts as none), and without 0 or negative ids.
#[must_use]
pub fn pids_from(buf: &[i32], reported: i32) -> Vec<u32> {
    let n = usize::try_from(reported).unwrap_or(0).min(buf.len());
    buf[..n]
        .iter()
        .filter_map(|&p| u32::try_from(p).ok().filter(|p| *p > 0))
        .collect()
}

/// The process groups to end for terminal session `session`, from
/// `(group, session, ended)` of each process: every group with a live
/// member in that session, each once, ascending; never group 0 or 1 and
/// never `own` (the caller's group).
#[must_use]
pub fn select_groups(
    entries: impl IntoIterator<Item = (u32, u32, bool)>,
    session: u32,
    own: u32,
) -> Vec<u32> {
    let mut groups: Vec<u32> = entries
        .into_iter()
        .filter(|&(group, s, ended)| s == session && !ended && group > 1 && group != own)
        .map(|(group, _, _)| group)
        .collect();
    groups.sort_unstable();
    groups.dedup();
    groups
}

/// What the system says of process `pid`; `Ok(None)` when there is no
/// such process. macOS: `proc_pidinfo` with `PROC_PIDTBSDINFO`.
///
/// # Errors
/// The system refused or gave a short answer; elsewhere
/// [`std::io::ErrorKind::Unsupported`].
pub fn facts(pid: u32) -> std::io::Result<Option<Facts>> {
    #[cfg(target_os = "macos")]
    {
        Ok(crate::sys::facts::bsd_info(pid)?.map(|i| i.facts()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        Err(unsupported())
    }
}

/// The session (the process id of its leader) process `pid` belongs to;
/// `Ok(None)` when there is no such process. `getsid(2)`, on every Unix.
///
/// # Errors
/// The system refused (for example a process it does not let this one
/// see).
pub fn session_of(pid: u32) -> std::io::Result<Option<u32>> {
    let Some(p) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return Ok(None);
    };
    match rustix::process::getsid(Some(p)) {
        Ok(s) => Ok(Some(s.as_raw_nonzero().get().unsigned_abs())),
        Err(rustix::io::Errno::SRCH) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The arguments process `pid` was started with (at most [`MAX_ARGS`],
/// raw bytes); `None` when the system does not tell them (no such
/// process, one that ended, another account's). macOS: `sysctl`
/// `KERN_PROCARGS2`; elsewhere `None`.
#[must_use]
pub fn command_line(pid: u32) -> Option<Vec<Vec<u8>>> {
    #[cfg(target_os = "macos")]
    {
        let raw = crate::sys::facts::procargs2(pid).ok()??;
        let args = parse_procargs2(&raw, MAX_ARGS)?;
        Some(args.into_iter().map(<[u8]>::to_vec).collect())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// The current folder of process `pid`; `None` when the system does not
/// tell it. macOS: `proc_pidinfo` with `PROC_PIDVNODEPATHINFO`, which
/// answers for processes of this account only; elsewhere `None`.
#[must_use]
pub fn current_folder(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        crate::sys::facts::current_folder(pid).ok()?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// Every process id the system lists now (macOS: `proc_listallpids`).
///
/// # Errors
/// The list could not be read whole; elsewhere
/// [`std::io::ErrorKind::Unsupported`].
pub fn all_pids() -> std::io::Result<Vec<u32>> {
    #[cfg(target_os = "macos")]
    {
        crate::sys::facts::all_pids()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(unsupported())
    }
}

/// The physical memory footprint of process `pid` in bytes (macOS:
/// `proc_pid_rusage`); `Ok(None)` when there is no such process.
///
/// # Errors
/// The system refused; elsewhere [`std::io::ErrorKind::Unsupported`].
pub fn memory_footprint(pid: u32) -> std::io::Result<Option<u64>> {
    #[cfg(target_os = "macos")]
    {
        crate::sys::facts::phys_footprint(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        Err(unsupported())
    }
}

/// The login shell of account `uid` from the system's account database
/// (`getpwuid_r(3)`, which on macOS asks Directory Services, not only
/// `/etc/passwd`); `None` when the account or its shell is unknown or the
/// shell is not a plain absolute path. Every Unix.
#[must_use]
pub fn account_shell(uid: u32) -> Option<OsString> {
    crate::sys::facts::account_shell(uid)
        .ok()
        .flatten()
        .and_then(|b| shell_from(&b))
}

/// The name of account `uid` in the system's account database
/// (`getpwuid_r(3)`; on macOS Directory Services, which holds the
/// accounts `/etc/passwd` does not): a plain name of at most 64 bytes
/// (letters, digits, `.`, `_`, `-`, `$`), else `None`. Every Unix.
#[must_use]
pub fn account_name(uid: u32) -> Option<String> {
    let bytes = crate::sys::facts::account_field(uid, crate::sys::facts::AccountField::Name)
        .ok()
        .flatten()?;
    let plain = !bytes.is_empty()
        && bytes.len() <= 64
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'$'));
    plain.then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// The home folder of account `uid` in the system's account database
/// (`getpwuid_r(3)`): an absolute path without control characters, else
/// `None`. Every Unix.
#[must_use]
pub fn account_home(uid: u32) -> Option<PathBuf> {
    let bytes = crate::sys::facts::account_field(uid, crate::sys::facts::AccountField::Home)
        .ok()
        .flatten()?;
    shell_from(&bytes).map(PathBuf::from)
}

#[cfg(not(target_os = "macos"))]
fn unsupported() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "this system's process table is read elsewhere",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn procargs(argc: i32, rest: &[u8]) -> Vec<u8> {
        let mut b = argc.to_ne_bytes().to_vec();
        b.extend_from_slice(rest);
        b
    }

    #[test]
    fn procargs2_gives_the_arguments_and_never_the_environment() {
        let b = procargs(
            2,
            b"/bin/sleep\0\0\0\0\0\0sleep\x0030\0PATH=/bin\0SECRET=x\0\0ptr_munge=\0",
        );
        let args = parse_procargs2(&b, MAX_ARGS).unwrap();
        assert_eq!(args, [&b"sleep"[..], b"30"]);
        // No padding at all.
        let b = procargs(1, b"/bin/sh\0sh\0HOME=/\0");
        assert_eq!(parse_procargs2(&b, MAX_ARGS).unwrap(), [&b"sh"[..]]);
        // At most `max_args`.
        let b = procargs(3, b"/x\0\0a\0b\0c\0");
        assert_eq!(parse_procargs2(&b, 2).unwrap(), [&b"a"[..], b"b"]);
        // An empty argument after the first is kept as one.
        let b = procargs(3, b"/x\0\0a\0\0c\0ENV=1\0");
        assert_eq!(parse_procargs2(&b, 8).unwrap(), [&b"a"[..], b"", b"c"]);
        // No arguments at all.
        let b = procargs(0, b"/x\0\0\0\0ENV=1\0");
        assert!(parse_procargs2(&b, 8).unwrap().is_empty());
    }

    #[test]
    fn hostile_procargs2_buffers_are_refused_or_cut_short() {
        // Shorter than `argc`.
        assert_eq!(parse_procargs2(&[], 8), None);
        assert_eq!(parse_procargs2(&[1, 0, 0], 8), None);
        // A negative `argc`.
        assert_eq!(parse_procargs2(&procargs(-1, b"/x\0a\0"), 8), None);
        assert_eq!(parse_procargs2(&procargs(i32::MIN, b"/x\0a\0"), 8), None);
        // An executable path without its NUL.
        assert_eq!(parse_procargs2(&procargs(1, b"/bin/sh"), 8), None);
        assert_eq!(parse_procargs2(&procargs(1, b""), 8), None);
        // `argc` larger than what is there: the complete ones only.
        let b = procargs(i32::MAX, b"/x\0\0a\0b\0unterminated");
        assert_eq!(parse_procargs2(&b, 8).unwrap(), [&b"a"[..], b"b"]);
        let b = procargs(5, b"/x\0\0\0\0");
        assert!(parse_procargs2(&b, 8).unwrap().is_empty());
        // Only padding after the path, to the end.
        let b = procargs(2, b"/x\0");
        assert!(parse_procargs2(&b, 8).unwrap().is_empty());
        // Nothing but bytes that are not NUL after `argc`.
        let b = procargs(3, &[0xff; 64]);
        assert_eq!(parse_procargs2(&b, 8), None);
    }

    #[test]
    fn folders_and_shells_must_be_absolute_and_plain() {
        let mut path = [0u8; 1024];
        path[..9].copy_from_slice(b"/Users/me");
        assert_eq!(folder_from(&path), Some(PathBuf::from("/Users/me")));
        assert_eq!(folder_from(&[0u8; 1024]), None);
        assert_eq!(folder_from(b"relative\0/x"), None);
        // No NUL at all: the whole buffer.
        assert_eq!(folder_from(b"/abc"), Some(PathBuf::from("/abc")));
        assert_eq!(shell_from(b"/bin/zsh"), Some("/bin/zsh".into()));
        assert_eq!(shell_from(b""), None);
        assert_eq!(shell_from(b"zsh"), None);
        assert_eq!(shell_from(b"/bin/zsh\n"), None);
        assert_eq!(shell_from(b"/bin/\x1b[31mzsh"), None);
        assert_eq!(shell_from(&[b'/'; MAX_SHELL + 1]), None);
        assert!(shell_from(&[b'/'; MAX_SHELL]).is_some());
    }

    #[test]
    fn bsd_info_gives_facts() {
        let mut i = BsdInfo {
            status: 2,
            ppid: 1,
            pgid: 300,
            tpgid: 301,
            uid: 501,
            ruid: 501,
            started_us: start_us(1_796_435_097, 994_002),
            tdev: 0x1000_0000,
            ..BsdInfo::default()
        };
        i.comm[..4].copy_from_slice(b"sudo");
        let f = i.facts();
        assert_eq!(
            f,
            Facts {
                ppid: 1,
                pgid: 300,
                tpgid: Some(301),
                euid: 501,
                ruid: 501,
                ended: false,
                started_us: 1_796_435_097_994_002,
                terminal: Some(0x1000_0000),
                name: Some("sudo".into()),
            }
        );
        // The longer name wins; a full array without a NUL is read whole.
        i.name = [b'n'; 32];
        assert_eq!(i.facts().name.unwrap().len(), 32);
        // Control characters are dropped; only them is no name.
        i.name = [0; 32];
        i.name[..5].copy_from_slice(b"a\x1bb\nc");
        assert_eq!(i.facts().name.as_deref(), Some("abc"));
        i.name = [0; 32];
        i.name[0] = 0x07;
        i.comm = [0; 16];
        assert_eq!(i.facts().name, None);
        // No terminal: no foreground group and no terminal device.
        // Ended: a zombie.
        i.tpgid = 0;
        i.tdev = NO_TERMINAL;
        i.status = SZOMB;
        let f = i.facts();
        assert_eq!(f.tpgid, None);
        assert_eq!(f.terminal, None);
        assert!(f.ended);
    }

    /// Broken, this would let two different start times read as one (a
    /// wrapped product) or move a start time by its microseconds.
    #[test]
    fn a_start_time_is_one_count_of_microseconds_that_never_wraps() {
        assert_eq!(start_us(0, 0), 0);
        assert_eq!(start_us(1, 1), 1_000_001);
        assert_eq!(start_us(1_796_435_097, 994_002), 1_796_435_097_994_002);
        assert_eq!(start_us(u64::MAX / 1_000_000 + 1, 0), u64::MAX);
        assert_eq!(start_us(u64::MAX / 1_000_000, 999_999_999), u64::MAX);
        assert_ne!(start_us(2, 0), start_us(1, 999_999));
    }

    #[test]
    fn a_script_is_named_as_linux_names_it() {
        let head = |want: &'static [u8]| {
            move |p: &std::path::Path| {
                (p == std::path::Path::new("/w/bin/probe") || p == std::path::Path::new("/w/probe"))
                    .then(|| want.to_vec())
            }
        };
        let sh = head(b"#!/bin/sh\nexec sleep 1\n");
        // The kernel's start of a script: interpreter, then the path.
        let args: [&[u8]; 3] = [b"/bin/sh", b"/w/bin/probe", b"x"];
        assert_eq!(script_name(&args, None, &sh).as_deref(), Some("probe"));
        // With the option word a `#!` line may add.
        let args: [&[u8]; 3] = [b"/bin/bash", b"-e", b"/w/bin/probe"];
        assert_eq!(script_name(&args, None, &sh).as_deref(), Some("probe"));
        // A relative path, against the process's folder.
        let args: [&[u8]; 2] = [b"sh", b"./probe"];
        assert_eq!(
            script_name(&args, Some(std::path::Path::new("/w")), &sh).as_deref(),
            Some("probe")
        );
        assert_eq!(script_name(&args, None, &sh), None, "no folder known");
        // `sh x` typed by a person, a program with plain arguments, a
        // file that is no script, `#!/usr/bin/env`: the interpreter's name
        // stands, as on Linux.
        let args: [&[u8]; 2] = [b"sh", b"probe"];
        assert_eq!(
            script_name(&args, Some(std::path::Path::new("/w")), &sh),
            None
        );
        let args: [&[u8]; 2] = [b"/bin/sleep", b"30"];
        assert_eq!(script_name(&args, None, &sh), None);
        let args: [&[u8]; 2] = [b"/bin/sh", b"/w/bin/probe"];
        assert_eq!(script_name(&args, None, &head(b"\x7fELF")), None);
        assert_eq!(
            script_name(&args, None, &head(b"#!/usr/bin/env bash\n")),
            None
        );
        assert_eq!(script_name(&args, None, &|_| None), None, "unreadable");
        let alone: [&[u8]; 1] = [b"/bin/sh"];
        assert_eq!(script_name(&alone, None, &sh), None);
        assert!(direct_interpreter(b"#! /usr/bin/python3 -u\n"));
        assert!(!direct_interpreter(b"#!\n"));
        assert!(!direct_interpreter(b"# comment\n"));
    }

    #[test]
    fn a_file_head_is_read_only_from_a_regular_file() {
        let dir = std::env::temp_dir().join(format!("pty-head-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("s");
        std::fs::write(&f, vec![b'#'; 1000]).unwrap();
        assert_eq!(file_head(&f).map(|h| h.len()), Some(256));
        assert_eq!(file_head(&dir), None, "a folder");
        assert_eq!(file_head(&dir.join("none")), None);
        // A FIFO with no writer: opening it does not wait.
        let fifo = dir.join("p");
        let made = std::process::Command::new("mkfifo")
            .arg("-m")
            .arg("600")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        if made {
            assert_eq!(file_head(&fifo), None);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reported_counts_never_reach_past_the_buffer() {
        let buf = [5, 0, -3, 7, 9];
        assert_eq!(pids_from(&buf, 4), [5, 7]);
        assert_eq!(pids_from(&buf, 99), [5, 7, 9]);
        assert!(pids_from(&buf, -1).is_empty());
        assert!(pids_from(&buf, i32::MIN).is_empty());
        assert!(pids_from(&[], 3).is_empty());
    }

    #[test]
    fn groups_are_those_of_live_members_of_the_session_only() {
        let entries = [
            (40, 40, false), // the leader's group
            (41, 40, false), // a job
            (41, 40, false), // the same job again
            (42, 40, true),  // ended, waiting to be reaped
            (50, 50, false), // another session
            (1, 40, false),  // never 1
            (0, 40, false),  // never 0
            (7, 40, false),  // the caller's own group
        ];
        assert_eq!(select_groups(entries, 40, 7), [40, 41]);
        assert!(select_groups(entries, 99, 7).is_empty());
        assert!(select_groups([], 40, 7).is_empty());
    }

    /// The account database answers through the same call macOS uses: on
    /// Linux too, where nothing else asks it. An account the database does
    /// not hold (a container may run as one) has no shell.
    #[test]
    fn an_account_shell_comes_from_the_account_database() {
        if let Some(shell) = account_shell(0) {
            assert!(shell.as_encoded_bytes().starts_with(b"/"), "{shell:?}");
        }
        // Far from every uid an account database hands out (macOS's
        // `nobody` is -2).
        assert_eq!(account_shell(u32::MAX - 7), None);
        // Root is named `root` on every Unix this builds for.
        assert_eq!(account_name(0).as_deref(), Some("root"));
        assert_eq!(account_name(u32::MAX - 7), None);
        if let Some(home) = account_home(0) {
            assert!(home.is_absolute(), "{home:?}");
        }
    }

    #[test]
    fn the_session_of_a_process_is_asked_by_number() {
        let me = std::process::id();
        let mine = rustix::process::getsid(None).unwrap();
        assert_eq!(
            session_of(me).unwrap(),
            Some(mine.as_raw_nonzero().get().unsigned_abs())
        );
        assert_eq!(session_of(0).unwrap(), None);
        assert_eq!(session_of(u32::MAX).unwrap(), None);
    }
}
