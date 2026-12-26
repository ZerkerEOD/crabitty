//! Who runs a command: the account this process runs as, and whether a
//! command was seen running with other rights (the `elevated` mark of the
//! audit log's command records).
//!
//! A look reads the pane's shell and the terminal's foreground process
//! group through the proc file system: the shell's effective uid (a shell
//! that runs as root marks everything `root-shell`), then the foreground
//! group leader's effective uid and program name. A leader that changes
//! the user (`sudo`, `doas`, `pkexec`, `su`, `run0`) runs set-uid itself,
//! so its first direct child is looked at instead. Every read can fail
//! (the process ended, or the system hides it): then nothing is claimed.
//!
//! Looks are cheap (a few small reads) and are taken by the caller from
//! its own wake: never on a pane's reader thread. [`Sampler`] says when.
//! Everything read here is what programs made of themselves: a mark is a
//! claim for the log, never a decision.
//!
//! Linux reads the proc file system, macOS the process table
//! (`crabitty_pty::process`, [`ProcTable`]); elsewhere [`look_pane`]
//! reports nothing. The parsing and [`look`] take the folder they read, so
//! tests give them a fake one; [`look_in`] takes any [`Procs`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Programs that run a command as another user. A command line whose
/// first word is one of them is marked `requested` until more is seen.
pub const ELEVATORS: [&str; 5] = ["sudo", "doas", "pkexec", "su", "run0"];

/// Most looks taken for one command.
pub const MAX_LOOKS: u8 = 10;

/// Longest account or program name kept, in bytes.
pub const MAX_NAME: usize = 64;

/// Longest machine name kept, in bytes.
pub const MAX_MACHINE: usize = 255;

/// Most bytes read from one proc or passwd file.
const MAX_READ: u64 = 1 << 20;

/// `how` of a command line that asks for another user, nothing seen.
pub const REQUESTED: &str = "requested";
/// `how` of a command seen running as root.
pub const ROOT: &str = "root";
/// `how` of a command in a pane whose own shell runs as root.
pub const ROOT_SHELL: &str = "root-shell";

/// Where a look reads: the proc folder and the passwd file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sources {
    /// The proc file system (`/proc`).
    pub proc: PathBuf,
    /// The accounts file (`/etc/passwd`).
    pub passwd: PathBuf,
}

impl Sources {
    /// This system's.
    pub fn system() -> Self {
        Self {
            proc: PathBuf::from("/proc"),
            passwd: PathBuf::from("/etc/passwd"),
        }
    }
}

/// One elevated mark: `root`, `user:<name>`, `requested` or `root-shell`,
/// and the program that changed the user when it was seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    /// What was seen.
    pub how: String,
    /// The program that changed the user (`sudo`, …), when known.
    pub by: Option<String>,
}

impl Mark {
    /// How strong the mark is: `requested` < `user:<name>` < `root` <
    /// `root-shell`.
    pub fn rank(&self) -> u8 {
        match self.how.as_str() {
            REQUESTED => 1,
            ROOT => 3,
            ROOT_SHELL => 4,
            h if h.starts_with("user:") => 2,
            _ => 0,
        }
    }
}

/// Text without control characters, trimmed and cut to `max` bytes on a
/// character boundary; `None` when nothing is left.
pub fn clean(s: &str, max: usize) -> Option<String> {
    let mut out = String::new();
    for c in s.trim().chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    let out = out.trim().to_owned();
    (!out.is_empty()).then_some(out)
}

/// The effective uid of a `/proc/<pid>/status` text: the second number of
/// its `Uid:` line.
pub fn status_euid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// The fields of a `/proc/<pid>/stat` text after the program name, which
/// may hold spaces and brackets: the text after the last `)`.
fn stat_fields(stat: &str) -> Option<Vec<&str>> {
    let rest = &stat[stat.rfind(')')? + 1..];
    Some(rest.split_whitespace().collect())
}

/// The terminal's foreground process group of a `/proc/<pid>/stat` text
/// (field 8, `tpgid`).
pub fn stat_tpgid(stat: &str) -> Option<i64> {
    stat_fields(stat)?.get(5)?.parse().ok()
}

/// The process group of a `/proc/<pid>/stat` text (field 5).
pub fn stat_pgrp(stat: &str) -> Option<i64> {
    stat_fields(stat)?.get(2)?.parse().ok()
}

/// The program `command` starts with, when it is one of [`ELEVATORS`]:
/// its first word, without a folder.
pub fn elevator_of(command: &str) -> Option<&'static str> {
    let first = command.split_whitespace().next()?;
    let name = first.rsplit('/').next().unwrap_or(first);
    ELEVATORS.iter().copied().find(|e| *e == name)
}

/// Whether `name` is the program name of one of [`ELEVATORS`].
fn is_elevator(name: &str) -> bool {
    ELEVATORS.contains(&name)
}

/// Most children of an elevator followed to find the command it runs.
const MAX_ELEVATOR_STEPS: u8 = 3;

/// The `requested` mark of a command line that starts with a program
/// that changes the user.
pub fn requested(command: &str) -> Option<Mark> {
    elevator_of(command).map(|by| Mark {
        how: REQUESTED.to_owned(),
        by: Some(by.to_owned()),
    })
}

/// The kernel's host name where no file holds it: `uname` on macOS, which
/// has neither `/proc` nor `/etc/hostname`. Linux reads the files (the same
/// name), so this is `None` there.
pub fn kernel_host_name() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let name = rustix::system::uname();
        let s = name.nodename().to_string_lossy();
        let s = s.trim();
        if !s.is_empty() {
            return Some(s.to_owned());
        }
    }
    None
}

/// This computer's name, as reports of a pane's folder are compared with
/// it, looked up once: the kernel's on macOS, the files that hold it on
/// Linux, the environment on Windows.
pub fn local_host_name() -> Option<String> {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let from_file = |p: &str| {
            // On Windows this would be a folder of the current drive, which
            // any account of the computer may be able to make.
            if cfg!(windows) {
                return None;
            }
            std::fs::read_to_string(p)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        kernel_host_name()
            .or_else(|| from_file("/proc/sys/kernel/hostname"))
            .or_else(|| from_file("/etc/hostname"))
            .or_else(|| std::env::var("COMPUTERNAME").ok())
            .or_else(|| std::env::var("HOSTNAME").ok())
    })
    .clone()
}

fn read(path: &Path) -> Option<String> {
    use std::io::Read;
    let f = std::fs::File::open(path).ok()?;
    let mut s = String::new();
    f.take(MAX_READ).read_to_string(&mut s).ok()?;
    Some(s)
}

/// What a look reads of a process: from the proc file system
/// ([`Sources`]) or the process table ([`ProcTable`]).
pub trait Procs {
    /// The effective uid of `pid`.
    fn euid(&self, pid: i64) -> Option<u32>;
    /// The program name of `pid`, cleaned and cut to [`MAX_NAME`] bytes.
    fn name(&self, pid: i64) -> Option<String>;
    /// The process group of `pid` and the foreground group of its
    /// terminal (0 or less: none).
    fn groups(&self, pid: i64) -> Option<(i64, i64)>;
    /// A child of `pid` (the first the system lists).
    fn first_child(&self, pid: i64) -> Option<i64>;
    /// The name of account `uid`, else the number.
    fn account(&self, uid: u32) -> String;
}

impl Procs for Sources {
    fn euid(&self, pid: i64) -> Option<u32> {
        euid_of(self, pid)
    }

    fn name(&self, pid: i64) -> Option<String> {
        comm_of(self, pid)
    }

    fn groups(&self, pid: i64) -> Option<(i64, i64)> {
        let stat = read(&proc_file(self, pid, "stat"))?;
        Some((stat_pgrp(&stat)?, stat_tpgid(&stat)?))
    }

    fn first_child(&self, pid: i64) -> Option<i64> {
        first_child(self, pid)
    }

    fn account(&self, uid: u32) -> String {
        account_of(self, uid)
    }
}

/// The process table of macOS (`crabitty_pty::process`): the same facts
/// as the proc file system, read with `proc_pidinfo`; account names from
/// the account database (`getpwuid_r`, which knows the accounts
/// `/etc/passwd` does not hold there).
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcTable;

#[cfg(target_os = "macos")]
impl ProcTable {
    fn facts(pid: i64) -> Option<crabitty_pty::process::Facts> {
        crabitty_pty::process::facts(u32::try_from(pid).ok()?)
            .ok()
            .flatten()
            .filter(|f| !f.ended)
    }
}

#[cfg(target_os = "macos")]
impl Procs for ProcTable {
    fn euid(&self, pid: i64) -> Option<u32> {
        Some(Self::facts(pid)?.euid)
    }

    fn name(&self, pid: i64) -> Option<String> {
        clean(&Self::facts(pid)?.name?, MAX_NAME)
    }

    fn groups(&self, pid: i64) -> Option<(i64, i64)> {
        let f = Self::facts(pid)?;
        Some((i64::from(f.pgid), f.tpgid.map_or(0, i64::from)))
    }

    /// The child with the lowest id: the process table cannot say which
    /// was started first, and an elevator has one child.
    fn first_child(&self, pid: i64) -> Option<i64> {
        let parent = u32::try_from(pid).ok()?;
        crabitty_pty::process::all_pids()
            .ok()?
            .into_iter()
            .filter(|p| *p != parent)
            .filter(|p| Self::facts(i64::from(*p)).is_some_and(|f| f.ppid == parent))
            .min()
            .map(i64::from)
    }

    fn account(&self, uid: u32) -> String {
        crabitty_pty::process::account_name(uid)
            .and_then(|n| clean(&n, MAX_NAME))
            .unwrap_or_else(|| uid.to_string())
    }
}

fn proc_file(src: &Sources, pid: i64, name: &str) -> PathBuf {
    src.proc.join(pid.to_string()).join(name)
}

fn euid_of(src: &Sources, pid: i64) -> Option<u32> {
    status_euid(&read(&proc_file(src, pid, "status"))?)
}

fn comm_of(src: &Sources, pid: i64) -> Option<String> {
    clean(&read(&proc_file(src, pid, "comm"))?, MAX_NAME)
}

fn first_child(src: &Sources, pid: i64) -> Option<i64> {
    let path = src
        .proc
        .join(pid.to_string())
        .join("task")
        .join(pid.to_string())
        .join("children");
    read(&path)?
        .split_whitespace()
        .find_map(|c| c.parse::<i64>().ok().filter(|c| *c > 0))
}

/// The name of account `uid` in a passwd text, when it is a plain name.
fn passwd_name(text: &str, uid: u32) -> Option<String> {
    let name = crabitty_config::sharing::passwd_name(text, uid)?;
    let plain = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '$'));
    (plain && !name.is_empty())
        .then(|| clean(name, MAX_NAME))
        .flatten()
}

/// The name of account `uid` from `src`'s passwd file, else the number.
fn account_of(src: &Sources, uid: u32) -> String {
    read(&src.passwd)
        .and_then(|t| passwd_name(&t, uid))
        .unwrap_or_else(|| uid.to_string())
}

/// One look at a pane whose shell is `shell`, for a process that runs as
/// `own_uid`: what is seen now, or `None` (nothing other than the pane's
/// own account, or a read failed).
pub fn look(src: &Sources, shell: u32, own_uid: u32) -> Option<Mark> {
    look_in(src, shell, own_uid)
}

/// [`look`] through any [`Procs`].
pub fn look_in(src: &dyn Procs, shell: u32, own_uid: u32) -> Option<Mark> {
    let shell = i64::from(shell);
    if src.euid(shell)? == 0 {
        return Some(Mark {
            how: ROOT_SHELL.to_owned(),
            by: None,
        });
    }
    let (own_group, tpgid) = src.groups(shell)?;
    if tpgid <= 0 || tpgid == own_group || tpgid == shell {
        return None;
    }
    let name = src.name(tpgid);
    let leader = src.euid(tpgid)?;
    let euid = if name.as_deref().is_some_and(is_elevator) {
        // It runs set-uid: the command it started says who it became. With
        // a terminal of its own for the command (sudo's default), sudo's
        // child is a second sudo that watches the command: follow first
        // children while they are still the elevator, a few steps at most.
        let mut pid = src.first_child(tpgid)?;
        let mut steps = 0;
        while src.name(pid).as_deref().is_some_and(is_elevator) {
            steps += 1;
            if steps > MAX_ELEVATOR_STEPS {
                return None;
            }
            pid = src.first_child(pid)?;
        }
        src.euid(pid)?
    } else {
        leader
    };
    if euid == 0 {
        Some(Mark {
            how: ROOT.to_owned(),
            by: name,
        })
    } else if euid != own_uid {
        Some(Mark {
            how: format!("user:{}", src.account(euid)),
            by: name,
        })
    } else {
        None
    }
}

/// [`look`] at this system's pane `shell`: the proc file system on Linux,
/// the process table on macOS; `None` elsewhere.
pub fn look_pane(shell: u32) -> Option<Mark> {
    #[cfg(target_os = "linux")]
    {
        look(&Sources::system(), shell, own_uid()?)
    }
    #[cfg(target_os = "macos")]
    {
        look_in(&ProcTable, shell, own_uid()?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = shell;
        None
    }
}

/// The uid this process runs as: the owner of `/proc/self` (no `unsafe`
/// needed); on macOS, which has no `/proc`, the effective uid. `None`
/// where that cannot be read.
pub fn own_uid() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        Some(rustix::process::geteuid().as_raw())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::fs::MetadataExt;
        static UID: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
        *UID.get_or_init(|| std::fs::metadata("/proc/self").ok().map(|m| m.uid()))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The account this process runs as, which owns its panes: the passwd
/// name of [`own_uid`], else the login name the environment gives.
/// Cleaned and cut to [`MAX_NAME`] bytes.
pub fn local_account() -> Option<String> {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let from_passwd = own_uid()
            .and_then(|uid| read(&Sources::system().passwd).and_then(|t| passwd_name(&t, uid)));
        from_passwd.or_else(|| {
            ["USER", "LOGNAME", "USERNAME"]
                .iter()
                .find_map(|v| std::env::var(v).ok().and_then(|s| clean(&s, MAX_NAME)))
        })
    })
    .clone()
}

/// This machine's name, cleaned and cut to [`MAX_MACHINE`] bytes.
pub fn machine_name() -> Option<String> {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        kernel_host_name()
            .and_then(|s| clean(&s, MAX_MACHINE))
            .or_else(|| {
                ["/proc/sys/kernel/hostname", "/etc/hostname"]
                    .iter()
                    .find_map(|p| read(Path::new(p)).and_then(|s| clean(&s, MAX_MACHINE)))
            })
            .or_else(|| {
                ["COMPUTERNAME", "HOSTNAME"]
                    .iter()
                    .find_map(|v| std::env::var(v).ok().and_then(|s| clean(&s, MAX_MACHINE)))
            })
    })
    .clone()
}

/// When to look at a running command, and the strongest mark seen: at
/// its start, 150 ms, 1 s and 5 s after it, then every 5 s, at most
/// [`MAX_LOOKS`] looks.
#[derive(Clone, Debug)]
pub struct Sampler {
    start: Instant,
    looks: u8,
    best: Option<Mark>,
}

impl Sampler {
    /// A command that started at `start` with `command` (its line): the
    /// sampler, and the `requested` mark when the line asks for another
    /// user (to be told at once; a mark seen later replaces it).
    pub fn new(start: Instant, command: Option<&str>) -> (Self, Option<Mark>) {
        let first = command.and_then(requested);
        (
            Self {
                start,
                looks: 0,
                best: first.clone(),
            },
            first,
        )
    }

    /// [`Sampler::new`] for a command in a pane the terminal connected
    /// with ssh: the local program in the pane's foreground is ssh, not
    /// the command, so no look is ever taken (a `sudo ssh` would otherwise
    /// mark every command of the host as root). The `requested` mark the
    /// line itself shows stays.
    pub fn requested_only(start: Instant, command: Option<&str>) -> (Self, Option<Mark>) {
        let (mut s, first) = Self::new(start, command);
        s.stop();
        (s, first)
    }

    fn offset(n: u8) -> Duration {
        match n {
            0 => Duration::ZERO,
            1 => Duration::from_millis(150),
            2 => Duration::from_secs(1),
            n => Duration::from_secs(5 * u64::from(n - 2)),
        }
    }

    /// When the next look is due; `None` after the last.
    pub fn due(&self) -> Option<Instant> {
        (self.looks < MAX_LOOKS).then(|| self.start + Self::offset(self.looks))
    }

    /// Counts one look that saw `seen`: the mark to tell when it is
    /// stronger than every mark before.
    pub fn record(&mut self, seen: Option<Mark>) -> Option<Mark> {
        self.looks = self.looks.saturating_add(1);
        let seen = seen?;
        if self.best.as_ref().is_some_and(|b| b.rank() >= seen.rank()) {
            return None;
        }
        self.best = Some(seen.clone());
        Some(seen)
    }

    /// No more looks (no process to look at).
    pub fn stop(&mut self) {
        self.looks = MAX_LOOKS;
    }

    /// The strongest mark seen (or the `requested` one).
    pub fn strongest(&self) -> Option<&Mark> {
        self.best.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake proc folder and passwd file.
    struct Fake {
        root: PathBuf,
    }

    impl Fake {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "elevation-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("proc")).unwrap();
            std::fs::write(
                root.join("passwd"),
                "root:x:0:0:root:/root:/bin/bash\n\
                 me:x:1000:1000::/home/me:/bin/bash\n\
                 postgres:x:120:120::/var/lib/postgresql:/bin/sh\n",
            )
            .unwrap();
            Self { root }
        }

        fn src(&self) -> Sources {
            Sources {
                proc: self.root.join("proc"),
                passwd: self.root.join("passwd"),
            }
        }

        /// Process `pid` named `comm`, in group `pgrp`, terminal group
        /// `tpgid`, effective uid `euid`.
        fn process(&self, pid: i64, comm: &str, pgrp: i64, tpgid: i64, euid: u32) {
            let d = self.root.join("proc").join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("stat"),
                format!("{pid} ({comm}) S 1 {pgrp} {pgrp} 34816 {tpgid} 4194560 0 0 0"),
            )
            .unwrap();
            std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(
                d.join("status"),
                format!("Name:\t{comm}\nUmask:\t0022\nUid:\t1000\t{euid}\t{euid}\t{euid}\nGid:\t1000\t1000\t1000\t1000\n"),
            )
            .unwrap();
        }

        fn children(&self, pid: i64, kids: &str) {
            let d = self
                .root
                .join("proc")
                .join(pid.to_string())
                .join("task")
                .join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("children"), kids).unwrap();
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn status_uid_line_parsed() {
        let s = "Name:\tbash\nUid:\t1000\t0\t0\t0\nGid:\t1\t1\t1\t1\n";
        assert_eq!(
            status_euid(s),
            Some(0),
            "the second number is the effective uid"
        );
        assert_eq!(status_euid("Uid:\t1000\t1001\t1\t1\n"), Some(1001));
        assert_eq!(status_euid("Name:\tx\n"), None);
        assert_eq!(status_euid("Uid:\t1000\n"), None);
        assert_eq!(status_euid("Uid:\t1000\tx\n"), None);
    }

    #[test]
    fn foreground_group_read_from_stat() {
        // A program name with spaces and brackets cannot shift the fields.
        let s = "4242 (my (odd) prog) name) S 1 4242 4242 34816 5150 4194560 0";
        assert_eq!(stat_tpgid(s), Some(5150));
        assert_eq!(stat_pgrp(s), Some(4242));
        assert_eq!(stat_tpgid("4242 bash S 1"), None, "no program name");
        assert_eq!(stat_tpgid("4242 (bash) S 1 2"), None, "too short");
        let f = Fake::new("stat");
        f.process(100, "ba sh)(", 100, 200, 1000);
        f.process(200, "top", 200, 200, 1000);
        assert_eq!(look(&f.src(), 100, 1000), None, "same account");
        f.process(200, "top", 200, 200, 0);
        assert_eq!(
            look(&f.src(), 100, 1000),
            Some(Mark {
                how: ROOT.into(),
                by: Some("top".into())
            })
        );
        // The shell itself in the foreground: nothing runs.
        f.process(100, "bash", 100, 100, 1000);
        assert_eq!(look(&f.src(), 100, 1000), None);
    }

    #[test]
    fn sudo_text_marks_requested() {
        for line in [
            "sudo ls",
            "  /usr/bin/sudo -u x ls",
            "doas sh",
            "run0 id",
            "su -",
        ] {
            let m = requested(line).unwrap_or_else(|| panic!("{line}"));
            assert_eq!(m.how, REQUESTED);
        }
        assert_eq!(requested("sudo apt").unwrap().by.as_deref(), Some("sudo"));
        assert_eq!(requested("sudoku"), None);
        assert_eq!(requested("echo sudo"), None);
        assert_eq!(requested(""), None);
        // Seen as root later: the stronger mark replaces it; a weaker one
        // after that changes nothing.
        let t = Instant::now();
        let (mut s, first) = Sampler::new(t, Some("sudo make install"));
        assert_eq!(first.as_ref().map(|m| m.how.as_str()), Some(REQUESTED));
        assert_eq!(s.record(None), None);
        let root = Mark {
            how: ROOT.into(),
            by: Some("sudo".into()),
        };
        assert_eq!(s.record(Some(root.clone())), Some(root.clone()));
        assert_eq!(s.record(Some(root.clone())), None, "no change, no event");
        let user = Mark {
            how: "user:x".into(),
            by: None,
        };
        assert_eq!(s.record(Some(user)), None);
        assert_eq!(s.strongest(), Some(&root));
        // The schedule: start, 150 ms, 1 s, 5 s, then every 5 s; ten looks.
        let (mut s, none) = Sampler::new(t, Some("ls"));
        assert!(none.is_none());
        let mut at = Vec::new();
        while let Some(d) = s.due() {
            at.push(d.duration_since(t).as_millis());
            s.record(None);
        }
        assert_eq!(
            at,
            [
                0, 150, 1000, 5000, 10_000, 15_000, 20_000, 25_000, 30_000, 35_000
            ]
        );
    }

    #[test]
    fn own_shell_root_is_root_shell() {
        let f = Fake::new("rootshell");
        f.process(100, "bash", 100, 100, 0);
        assert_eq!(
            look(&f.src(), 100, 1000),
            Some(Mark {
                how: ROOT_SHELL.into(),
                by: None
            })
        );
        // Whatever runs in it.
        f.process(100, "bash", 100, 300, 0);
        f.process(300, "ls", 300, 300, 1000);
        assert_eq!(look(&f.src(), 100, 1000).unwrap().how, ROOT_SHELL);
    }

    #[test]
    fn another_account_is_user_name() {
        let f = Fake::new("user");
        f.process(100, "bash", 100, 200, 1000);
        // sudo runs set-uid root; its child is the command, as postgres.
        f.process(200, "sudo", 200, 200, 0);
        f.process(201, "psql", 200, 200, 120);
        f.children(200, "201 ");
        assert_eq!(
            look(&f.src(), 100, 1000),
            Some(Mark {
                how: "user:postgres".into(),
                by: Some("sudo".into())
            })
        );
        // An account without a passwd entry: its number.
        f.process(201, "psql", 200, 200, 4321);
        assert_eq!(look(&f.src(), 100, 1000).unwrap().how, "user:4321");
        // The child runs as root.
        f.process(201, "make", 200, 200, 0);
        assert_eq!(
            look(&f.src(), 100, 1000),
            Some(Mark {
                how: ROOT.into(),
                by: Some("sudo".into())
            })
        );
        // sudo with a terminal of its own for the command: its child is
        // a second sudo (as root) that watches the command, and that
        // one's child is the command, as postgres. The command says who.
        f.process(201, "sudo", 201, 200, 0);
        f.process(202, "psql", 202, 202, 120);
        f.children(201, "202");
        assert_eq!(
            look(&f.src(), 100, 1000),
            Some(Mark {
                how: "user:postgres".into(),
                by: Some("sudo".into())
            })
        );
        // The watcher exists and the command does not yet: no claim.
        f.children(201, "");
        assert_eq!(look(&f.src(), 100, 1000), None);
        // sudo still asking for the password: no child yet, no claim.
        f.children(200, "");
        assert_eq!(look(&f.src(), 100, 1000), None);
        // A program that is no elevator running as another account.
        f.process(200, "daemon", 200, 200, 120);
        assert_eq!(look(&f.src(), 100, 1000).unwrap().how, "user:postgres");
    }

    #[test]
    fn a_vanished_process_claims_nothing() {
        let f = Fake::new("gone");
        assert_eq!(look(&f.src(), 100, 1000), None, "no shell");
        f.process(100, "bash", 100, 200, 1000);
        assert_eq!(look(&f.src(), 100, 1000), None, "no leader");
        f.process(200, "sudo", 200, 200, 0);
        assert_eq!(look(&f.src(), 100, 1000), None, "no children file");
        f.children(200, "201");
        assert_eq!(look(&f.src(), 100, 1000), None, "the child is gone");
        // A status without a Uid line.
        std::fs::write(f.root.join("proc/100/status"), "Name:\tbash\n").unwrap();
        assert_eq!(look(&f.src(), 100, 1000), None);
    }

    /// The process table answers as the proc file system does: this test
    /// process's own uid and name, its group, and a child it started.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_process_table_answers_for_a_look() {
        let me = i64::from(std::process::id());
        let t = ProcTable;
        assert_eq!(t.euid(me), own_uid());
        assert!(t.name(me).is_some_and(|n| !n.is_empty()));
        let (group, _) = t.groups(me).expect("its groups");
        assert_eq!(
            group,
            i64::from(rustix::process::getpgrp().as_raw_nonzero().get())
        );
        // A shell whose one child is `sleep`: that child is found.
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 3 & wait"])
            .spawn()
            .expect("a child");
        let sh = i64::from(child.id());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = None;
        while seen.is_none() && Instant::now() < deadline {
            seen = t
                .first_child(sh)
                .and_then(|c| t.name(c))
                .filter(|n| n == "sleep");
            if seen.is_none() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(seen.as_deref(), Some("sleep"), "the child is found");
        assert_eq!(t.account(0), "root");
        // A shell of this account running a program of this account: no
        // mark (the same account), and a process that is gone: none.
        assert_eq!(look_in(&t, std::process::id(), own_uid().unwrap()), None);
        assert_eq!(look_in(&t, u32::MAX - 1, 501), None);
    }

    /// Broken, this shows a command in a pane the terminal connected with
    /// ssh looked at for elevated rights (the local foreground program is
    /// ssh, so a `sudo ssh` would mark every remote command root), or the
    /// `requested` mark of its own line lost.
    #[test]
    fn a_connected_panes_command_is_never_looked_at() {
        let now = Instant::now();
        let (s, first) = Sampler::requested_only(now, Some("ls -l"));
        assert_eq!(s.due(), None, "no look is due");
        assert_eq!(first, None);
        let (s, first) = Sampler::requested_only(now, Some("sudo -i"));
        assert_eq!(s.due(), None);
        let first = first.expect("the line's own mark stays");
        assert_eq!(s.strongest(), Some(&first));
        // An ordinary command is looked at at once.
        let (s, _) = Sampler::new(now, Some("ls -l"));
        assert_eq!(s.due(), Some(now));
    }

    #[test]
    fn names_are_cleaned_and_bounded() {
        assert_eq!(clean("  a\x1b[1mb\n", 64).as_deref(), Some("a[1mb"));
        assert_eq!(clean("\x07", 64), None);
        assert_eq!(clean(&"é".repeat(100), 5).as_deref(), Some("éé"));
        assert_eq!(passwd_name("e\x1bvil:x:5:5::/:/bin/sh\n", 5), None);
        assert_eq!(
            passwd_name("me:x:1000:1000::/home/me:/bin/sh\n", 1000).as_deref(),
            Some("me")
        );
    }
}
