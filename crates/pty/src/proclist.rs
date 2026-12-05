//! Running programs of this account by name, and the parent chain of a
//! process, on Linux, macOS and Windows.
//!
//! [`find`] answers which processes of the account this process runs as
//! run one of a few named programs (the plugin host's `processes.list`).
//! [`parent_chain`] and [`parent_of`] walk a process's parents (the session
//! daemon's check that a hook call comes from inside a pane).
//!
//! Where the facts come from:
//!
//! | | Linux | macOS | Windows |
//! |---|---|---|---|
//! | the list | `/proc` | `proc_listallpids` | a Toolhelp snapshot |
//! | parent, account | `/proc/<pid>/stat`, `/proc/<pid>/status` | `proc_pidinfo` | the snapshot; the process's token |
//! | start time | clock ticks since boot (`starttime`) | microseconds since 1970 | 100 ns since 1601 (`GetProcessTimes`) |
//! | program | `/proc/<pid>/exe`, the name the kernel keeps, the first argument | the executable path and the arguments of `KERN_PROCARGS2`, the name the process table keeps | the image name |
//! | first script argument | `/proc/<pid>/cmdline` | `KERN_PROCARGS2` | the command line (`NtQueryInformationProcess`) |
//! | working folder | `/proc/<pid>/cwd` | `PROC_PIDVNODEPATHINFO` | the process parameters (`ReadProcessMemory`) |
//!
//! The start time is the unit [`crate::SessionToken`] keeps for the same
//! thing on each system: compare it only with another start time from the
//! same computer. The arguments and the environment of a process are read
//! only as far as the matching rules below need, and never returned.
//!
//! # What matches a name
//!
//! A process matches the declared name `N` when one of these holds
//! ([`match_rule`], [`installed_match`]):
//!
//! 1. **Program** ([`Rule::Program`]): the base name of its executable is
//!    `N`. On Linux and macOS also the name the process table keeps (Linux
//!    cuts it to 15 bytes: a 15-byte name that starts `N` counts) or the
//!    base name of its first argument (a program installed as a link to a
//!    file named after its version is started as `N`). On Windows only the
//!    image name, which may also be `N.exe`, `N.cmd` or `N.bat`, case
//!    aside.
//! 2. **Script** ([`Rule::Script`]): the program is a script runner
//!    (`node`, `nodejs`, `bun`, `deno`, or `python` followed by digits and
//!    dots only; `.exe` on Windows) and its first script argument, with
//!    one ending `.js`, `.mjs`, `.cjs` or `.py` removed, has the base name
//!    `N`. The first script argument is the first argument after the
//!    program that does not start with `-` (a leading `run` of `bun` and
//!    `deno` is skipped), among the first eight; an option followed by a
//!    separate value (`node -r x`) is not understood.
//! 3. **Command script** ([`Rule::CmdScript`], Windows): the program is
//!    `cmd.exe`, run with `/c` or `/k`, and the program of its command
//!    (quotes removed, up to the first `.cmd` or `.bat`) has the base name
//!    `N.cmd` or `N.bat`.
//! 4. **Installed script** ([`Rule::Installed`], Linux and macOS): the
//!    program is a script runner and its first script argument (taken in
//!    the process's working folder when it is relative) is the file that
//!    `N`, found in a folder of this process's `PATH`, is a link to, when
//!    that file has one of the script endings (an `npm` install links
//!    `bin/N` to the package's script).
//!
//! Windows limits: an `npm` install started through PowerShell's `N.ps1`
//! runs `node.exe` with the package's script directly and is found only
//! when that script is named `N`; the rule of installed scripts does not
//! apply (`npm` writes small script files there, not links).

use std::io;
use std::path::{Path, PathBuf};

/// Most parents [`parent_chain`] walks.
pub const MAX_CHAIN: usize = 64;

/// Most processes [`find`] returns.
pub const MAX_FOUND: usize = 256;

/// Most names [`find`] looks for.
pub const MAX_NAMES: usize = 32;

/// Arguments looked at for a script argument.
pub const MAX_SCRIPT_SCAN: usize = 8;

/// Arguments kept of a command line (the first ones).
pub const ARGS_KEPT: usize = 16;

/// The endings a script argument may have.
pub const SCRIPT_ENDINGS: &[&str] = &[".js", ".mjs", ".cjs", ".py"];

/// Folders of `PATH` looked at for an installed script.
pub const MAX_PATH_DIRS: usize = 64;

/// The longest working folder returned, in bytes; a longer one is `None`.
pub const MAX_FOLDER: usize = 4096;

/// What a process says about its program, as far as matching needs it.
/// Never shown and never returned: only compared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Program {
    /// The base name of its executable file (Windows: the image name).
    pub exe: Option<String>,
    /// The name the process table keeps (Linux and macOS).
    pub comm: Option<String>,
    /// The first [`ARGS_KEPT`] arguments, the program's own first.
    pub args: Vec<String>,
}

/// Which rule matched (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// The program's name.
    Program,
    /// A script runner's script, by its name.
    Script,
    /// `cmd.exe` running `N.cmd` or `N.bat` (Windows).
    CmdScript,
    /// A script runner's script, by the file an installed `N` links to.
    Installed,
}

/// One running program that matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Its process id.
    pub pid: u32,
    /// Its parent's process id; 0 when it has none or it cannot be read.
    pub parent: u32,
    /// When it started, in the unit of this system (module docs); 0 when
    /// the system does not tell.
    pub started: u64,
    /// Its working folder; `None` when it cannot be read.
    pub cwd: Option<PathBuf>,
    /// The declared name it matched.
    pub name: String,
    /// Its parents, nearest first ([`parent_chain`] without the process
    /// itself), ending before the first process of another account.
    pub ancestors: Vec<u32>,
}

/// Whether `name` is a name [`find`] looks for: 1 to 64 bytes of
/// `A-Z a-z 0-9 . _ -`, not starting with `.`.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn same(a: &str, b: &str, windows: bool) -> bool {
    if windows {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// `s` without the ASCII ending `suffix` (case aside on Windows).
fn without<'a>(s: &'a str, suffix: &str, windows: bool) -> Option<&'a str> {
    let cut = s.len().checked_sub(suffix.len())?;
    if !s.is_char_boundary(cut) {
        return None;
    }
    let (head, tail) = s.split_at(cut);
    same(tail, suffix, windows).then_some(head)
}

/// The last component of a path as a program wrote it (`/` on every
/// system; `\` too on Windows).
#[must_use]
pub fn base_name(path: &str, windows: bool) -> &str {
    let cut = if windows {
        path.rfind(['/', '\\'])
    } else {
        path.rfind('/')
    };
    cut.map_or(path, |i| &path[i + 1..])
}

/// Whether one word naming a program (an executable's or a process
/// table's name, a first argument's base name) is `name`.
fn names_program(word: &str, name: &str, windows: bool) -> bool {
    same(word, name, windows)
        || (windows
            && [".exe", ".cmd", ".bat"]
                .iter()
                .any(|e| without(word, e, true).is_some_and(|w| same(w, name, true))))
}

/// The runner a program word names (`node`, `bun`, `deno`, `python3.12`,
/// ...), lower case on Windows and without `.exe` there; `None` when it is
/// none.
#[must_use]
pub fn runner(word: &str, windows: bool) -> Option<String> {
    let w = if windows {
        without(word, ".exe", true)
            .unwrap_or(word)
            .to_ascii_lowercase()
    } else {
        word.to_owned()
    };
    let python = w
        .strip_prefix("python")
        .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
    (python || matches!(w.as_str(), "node" | "nodejs" | "bun" | "deno")).then_some(w)
}

/// The runner a process runs as (by its executable, else, on Linux and
/// macOS, the name the process table keeps).
fn runner_of(p: &Program, windows: bool) -> Option<String> {
    let by_exe = p.exe.as_deref().and_then(|e| runner(e, windows));
    if windows {
        return by_exe;
    }
    by_exe.or_else(|| p.comm.as_deref().and_then(|c| runner(c, false)))
}

/// The first script argument of a runner's arguments (`args[0]` is the
/// runner itself; module docs, rule 2).
#[must_use]
pub fn script_argument<'a>(args: &'a [String], runner: &str) -> Option<&'a str> {
    let mut words = args
        .iter()
        .skip(1)
        .take(MAX_SCRIPT_SCAN)
        .map(String::as_str)
        .peekable();
    if matches!(runner, "bun" | "deno") && words.peek() == Some(&"run") {
        words.next();
    }
    words.find(|w| !w.is_empty() && !w.starts_with('-'))
}

/// A script's base name without one of [`SCRIPT_ENDINGS`].
fn script_stem(script: &str, windows: bool) -> &str {
    let base = base_name(script, windows);
    SCRIPT_ENDINGS
        .iter()
        .find_map(|e| without(base, e, windows))
        .unwrap_or(base)
}

/// The program `cmd.exe` runs with `/c` or `/k` (module docs, rule 3): the
/// text after the switch, quotes removed, up to and with the first `.cmd`
/// or `.bat` that ends a word.
#[must_use]
pub fn cmd_script(args: &[String]) -> Option<String> {
    let mut rest = args.iter().skip(1);
    loop {
        let w = rest.next()?;
        if w.eq_ignore_ascii_case("/c") || w.eq_ignore_ascii_case("/k") {
            break;
        }
        if !w.starts_with('/') {
            return None;
        }
    }
    let text: String = rest
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| *c != '"')
        .collect();
    let text = text.trim_start();
    // ASCII lower case keeps every byte where it was.
    let lower = text.to_ascii_lowercase();
    let at = lower.match_indices('.').map(|(i, _)| i).find(|&i| {
        let tail = &lower[i..];
        (tail.starts_with(".cmd") || tail.starts_with(".bat"))
            && tail[4..].chars().next().is_none_or(char::is_whitespace)
    })?;
    Some(text[..at + 4].to_owned())
}

/// Which rule makes the process with `program` one of `name` (rules 1 to
/// 3 of the module docs; rule 4 is [`installed_match`]). `windows`: the
/// rules of Windows (tests pass both).
#[must_use]
pub fn match_rule(name: &str, program: &Program, windows: bool) -> Option<Rule> {
    if let Some(exe) = &program.exe
        && names_program(exe, name, windows)
    {
        return Some(Rule::Program);
    }
    if !windows {
        if let Some(comm) = &program.comm
            && (comm == name
                || (comm.len() == 15 && name.len() > 15 && name.starts_with(comm.as_str())))
        {
            return Some(Rule::Program);
        }
        if let Some(arg0) = program.args.first()
            && base_name(arg0, false) == name
        {
            return Some(Rule::Program);
        }
    }
    if let Some(r) = runner_of(program, windows)
        && let Some(script) = script_argument(&program.args, &r)
        && same(script_stem(script, windows), name, windows)
    {
        return Some(Rule::Script);
    }
    if windows
        && program
            .exe
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd.exe"))
        && let Some(cmd) = cmd_script(&program.args)
    {
        let base = base_name(&cmd, true);
        if [".cmd", ".bat"]
            .iter()
            .any(|e| without(base, e, true).is_some_and(|s| same(s, name, true)))
        {
            return Some(Rule::CmdScript);
        }
    }
    None
}

/// The script argument of a runner process, for [`installed_match`]; `None`
/// when the process runs no runner or no script.
#[must_use]
pub fn runner_script(program: &Program, windows: bool) -> Option<&str> {
    let r = runner_of(program, windows)?;
    script_argument(&program.args, &r)
}

/// Rule 4 of the module docs: the declared name whose installed script is
/// `script` (made absolute in `cwd` when it is relative, then resolved).
/// `installed`: (name, the canonical file the installed name links to).
#[must_use]
pub fn installed_match<'a>(
    installed: &'a [(String, PathBuf)],
    script: &str,
    cwd: Option<&Path>,
) -> Option<&'a str> {
    if installed.is_empty() {
        return None;
    }
    let p = Path::new(script);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd?.join(p)
    };
    let canonical = std::fs::canonicalize(abs).ok()?;
    installed
        .iter()
        .find(|(_, target)| *target == canonical)
        .map(|(n, _)| n.as_str())
}

/// For each of `names`, the canonical file that `name` in the first of
/// `dirs` holding it resolves to, when that file has a script ending
/// (module docs, rule 4).
#[must_use]
pub fn installed_in(dirs: &[PathBuf], names: &[&str]) -> Vec<(String, PathBuf)> {
    names
        .iter()
        .filter_map(|n| {
            let file = dirs
                .iter()
                .take(MAX_PATH_DIRS)
                .filter(|d| d.is_absolute())
                .map(|d| d.join(n))
                .find(|p| p.is_file())?;
            let target = std::fs::canonicalize(file).ok()?;
            let tname = target.file_name()?.to_str()?;
            SCRIPT_ENDINGS
                .iter()
                .any(|e| tname.ends_with(e))
                .then(|| ((*n).to_owned(), target))
        })
        .collect()
}

/// [`installed_in`] over this process's `PATH` (Linux and macOS; nothing
/// on Windows, module docs).
fn installed(names: &[&str]) -> Vec<(String, PathBuf)> {
    if cfg!(windows) {
        return Vec::new();
    }
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).take(MAX_PATH_DIRS).collect();
    installed_in(&dirs, names)
}

/// The chain of `pid` and its parents, nearest first, through `parent`
/// (`None`: no such process, `Some(0)`: it has no parent). At most
/// [`MAX_CHAIN`] parents; a parent that ended before it was read ends the
/// chain (the chain is shorter, never an error); a repeated id ends it.
/// Empty when `pid` is 0 or does not exist.
#[must_use]
pub fn walk(pid: u32, parent: &dyn Fn(u32) -> Option<u32>) -> Vec<u32> {
    let mut chain = Vec::new();
    if pid == 0 {
        return chain;
    }
    let Some(mut next) = parent(pid) else {
        return chain;
    };
    chain.push(pid);
    while next != 0 && chain.len() <= MAX_CHAIN && !chain.contains(&next) {
        let Some(after) = parent(next) else {
            break;
        };
        chain.push(next);
        next = after;
    }
    chain
}

/// The parent of `pid`: `Some(0)` when it has none (or it cannot be
/// told), `None` when there is no such process (or the system does not
/// say). On Windows a parent id that names a process younger than `pid`
/// (the number of an ended parent given again) counts as none.
#[must_use]
pub fn parent_of(pid: u32) -> Option<u32> {
    if pid == 0 {
        return None;
    }
    imp::parent_of(pid)
}

/// `pid` and its parents, nearest first ([`walk`] over [`parent_of`]):
/// `[pid, parent, grandparent, ...]`, at most [`MAX_CHAIN`] parents.
/// Empty when there is no such process. A process that ends during the
/// walk ends the chain there.
#[must_use]
pub fn parent_chain(pid: u32) -> Vec<u32> {
    walk(pid, &parent_of)
}

/// Whether a process whose real and effective users are `real` and
/// `effective` runs as the account `me` (Linux and macOS): both must be
/// `me`, so a program that changed to another user (a set-user program
/// such as `sudo`) is not this account's.
#[must_use]
pub fn account_keeps(real: u32, effective: u32, me: u32) -> bool {
    real == me && effective == me
}

/// Whether `pid` runs as the account this process runs as (Linux and
/// macOS: real and effective user both this process's effective user;
/// Windows: the user of its token is this process's).
#[must_use]
pub fn same_account(pid: u32) -> bool {
    pid != 0 && imp::same_account(pid)
}

/// The processes of this account that run one of `names` (module docs),
/// by process id, at most [`MAX_FOUND`]. Names that are not
/// [`valid_name`] are ignored, and at most [`MAX_NAMES`] are looked for.
///
/// # Errors
/// The list of processes could not be read.
pub fn find(names: &[&str]) -> io::Result<Vec<Found>> {
    let names: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| valid_name(n))
        .take(MAX_NAMES)
        .collect();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let windows = cfg!(windows);
    let installed = installed(&names);
    let mut out: Vec<Found> = Vec::new();
    for seen in imp::listed()? {
        let mut matched = names
            .iter()
            .find(|n| match_rule(n, &seen.program, windows).is_some())
            .map(|n| (*n).to_owned());
        let mut cwd = None;
        if matched.is_none()
            && !installed.is_empty()
            && let Some(script) = runner_script(&seen.program, windows)
        {
            cwd = imp::folder(seen.pid);
            matched = installed_match(&installed, script, cwd.as_deref()).map(str::to_owned);
        }
        let Some(name) = matched else {
            continue;
        };
        if !seen.account.unwrap_or_else(|| same_account(seen.pid)) {
            continue;
        }
        let cwd = cwd
            .or_else(|| imp::folder(seen.pid))
            .filter(|c| c.as_os_str().len() <= MAX_FOLDER);
        let ancestors = parent_chain(seen.pid)
            .into_iter()
            .skip(1)
            .take_while(|p| same_account(*p))
            .collect();
        out.push(Found {
            pid: seen.pid,
            parent: seen.parent,
            started: seen.started.unwrap_or_else(|| imp::started(seen.pid)),
            cwd,
            name,
            ancestors,
        });
    }
    out.sort_by_key(|f| f.pid);
    out.truncate(MAX_FOUND);
    Ok(out)
}

/// One process as a system's listing sees it, before matching.
#[derive(Clone, Debug)]
struct Seen {
    pid: u32,
    parent: u32,
    /// `None`: asked after a match.
    started: Option<u64>,
    program: Program,
    /// Whether it runs as this account; `None`: asked after a match.
    account: Option<bool>,
}

// ------------------------------------------------------------ Linux text

/// What one `/proc/<pid>/stat` line says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatLine {
    /// The name the kernel keeps (between the first `(` and the last `)`).
    pub comm: String,
    /// The state letter.
    pub state: char,
    /// The parent's id.
    pub ppid: u32,
    /// `starttime`, clock ticks since boot.
    pub start: u64,
}

impl StatLine {
    /// The process ended and waits to be reaped, or is dead.
    #[must_use]
    pub fn ended(&self) -> bool {
        matches!(self.state, 'Z' | 'X' | 'x')
    }
}

/// Largest `/proc/<pid>/stat` read.
pub const MAX_STAT: usize = 4096;

/// Parses a `/proc/<pid>/stat` line. The name may hold spaces and
/// parentheses: the fields after it start after the last `)`.
#[must_use]
pub fn parse_stat(line: &str) -> Option<StatLine> {
    if line.len() > MAX_STAT {
        return None;
    }
    let open = line.find('(')?;
    let close = line.rfind(')')?;
    if close < open {
        return None;
    }
    let comm = line[open + 1..close].to_owned();
    let mut f = line[close + 1..].split_ascii_whitespace();
    let mut state = f.next()?.chars();
    let s = state.next()?;
    if state.next().is_some() {
        return None;
    }
    let ppid: u32 = f.next()?.parse().ok()?;
    // Fields 5 to 21 come before `starttime` (field 22).
    let start: u64 = f.nth(17)?.parse().ok()?;
    Some(StatLine {
        comm,
        state: s,
        ppid,
        start,
    })
}

/// The real and effective user of a `/proc/<pid>/status` text (its `Uid:`
/// line).
#[must_use]
pub fn parse_status_uids(text: &str) -> Option<(u32, u32)> {
    let line = text.lines().find(|l| l.starts_with("Uid:"))?;
    let mut f = line["Uid:".len()..].split_ascii_whitespace();
    let real = f.next()?.parse().ok()?;
    let effective = f.next()?.parse().ok()?;
    Some((real, effective))
}

/// The arguments in a `/proc/<pid>/cmdline` buffer (NUL-separated), at
/// most [`ARGS_KEPT`], lossy UTF-8.
#[must_use]
pub fn split_cmdline(buf: &[u8]) -> Vec<String> {
    let buf = buf.strip_suffix(&[0]).unwrap_or(buf);
    if buf.is_empty() {
        return Vec::new();
    }
    buf.split(|&b| b == 0)
        .take(ARGS_KEPT)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect()
}

/// The executable's base name from the target of `/proc/<pid>/exe` (a
/// replaced file reads `<path> (deleted)`).
#[must_use]
pub fn exe_name(target: &Path) -> Option<String> {
    let name = target.file_name()?.to_string_lossy();
    let name = name.strip_suffix(" (deleted)").unwrap_or(&name);
    (!name.is_empty()).then(|| name.to_owned())
}

/// The executable path in a macOS `KERN_PROCARGS2` buffer (after the `argc`
/// word, up to its NUL); `None` when the buffer is too short or the path
/// has no NUL.
#[must_use]
pub fn procargs2_exec_path(buf: &[u8]) -> Option<&[u8]> {
    let rest = buf.get(4..)?;
    let end = rest.iter().position(|&b| b == 0)?;
    (end > 0).then(|| &rest[..end])
}

// -------------------------------------------------------------- systems

#[cfg(target_os = "linux")]
mod imp {
    use std::io::{self, Read as _};
    use std::path::PathBuf;

    use super::{Program, Seen};

    /// Largest `/proc/<pid>/status` and `/proc/<pid>/cmdline` read.
    const MAX_READ: usize = 8192;

    fn read_small(path: &str, max: usize) -> Option<Vec<u8>> {
        let f = std::fs::File::open(path).ok()?;
        let mut buf = Vec::with_capacity(512);
        f.take(max as u64).read_to_end(&mut buf).ok()?;
        Some(buf)
    }

    fn stat(pid: u32) -> Option<super::StatLine> {
        let b = read_small(&format!("/proc/{pid}/stat"), super::MAX_STAT + 1)?;
        super::parse_stat(&String::from_utf8_lossy(&b))
    }

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    fn uids(pid: u32) -> Option<(u32, u32)> {
        let b = read_small(&format!("/proc/{pid}/status"), MAX_READ)?;
        super::parse_status_uids(&String::from_utf8_lossy(&b))
    }

    pub(super) fn listed() -> io::Result<Vec<Seen>> {
        let me = me();
        let mut out = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let Ok(entry) = entry else { continue };
            let Some(pid) = entry
                .file_name()
                .to_str()
                .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|n| n.parse::<u32>().ok())
                .filter(|p| *p != 0)
            else {
                continue;
            };
            // A process may end at any point below: it is then left out.
            let Some(st) = stat(pid) else { continue };
            if st.ended() || !uids(pid).is_some_and(|(r, e)| super::account_keeps(r, e, me)) {
                continue;
            }
            let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .and_then(|t| super::exe_name(&t));
            let args = read_small(&format!("/proc/{pid}/cmdline"), MAX_READ)
                .map(|b| super::split_cmdline(&b))
                .unwrap_or_default();
            out.push(Seen {
                pid,
                parent: st.ppid,
                started: Some(st.start),
                program: Program {
                    exe,
                    comm: Some(st.comm),
                    args,
                },
                account: Some(true),
            });
        }
        Ok(out)
    }

    pub(super) fn parent_of(pid: u32) -> Option<u32> {
        stat(pid).map(|s| s.ppid)
    }

    pub(super) fn same_account(pid: u32) -> bool {
        let me = me();
        uids(pid).is_some_and(|(r, e)| super::account_keeps(r, e, me))
    }

    pub(super) fn folder(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    pub(super) fn started(pid: u32) -> u64 {
        stat(pid).map_or(0, |s| s.start)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::io;
    use std::path::PathBuf;

    use super::{Program, Seen};
    use crate::process;

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    pub(super) fn listed() -> io::Result<Vec<Seen>> {
        let me = me();
        let mut out = Vec::new();
        for pid in process::all_pids()? {
            // A process may end at any point below: it is then left out.
            let Ok(Some(f)) = process::facts(pid) else {
                continue;
            };
            if f.ended || !super::account_keeps(f.ruid, f.euid, me) {
                continue;
            }
            let raw = crate::sys::facts::procargs2(pid).ok().flatten();
            let (exe, args) = match raw.as_deref() {
                Some(b) => (
                    super::procargs2_exec_path(b).map(|p| {
                        let p = String::from_utf8_lossy(p);
                        super::base_name(&p, false).to_owned()
                    }),
                    process::parse_procargs2(b, super::ARGS_KEPT)
                        .map(|a| {
                            a.iter()
                                .map(|x| String::from_utf8_lossy(x).into_owned())
                                .collect::<Vec<String>>()
                        })
                        .unwrap_or_default(),
                ),
                None => (None, Vec::new()),
            };
            out.push(Seen {
                pid,
                parent: f.ppid,
                started: Some(f.started_us),
                program: Program {
                    exe: exe.filter(|e| !e.is_empty()),
                    comm: f.name,
                    args,
                },
                account: Some(true),
            });
        }
        Ok(out)
    }

    pub(super) fn parent_of(pid: u32) -> Option<u32> {
        process::facts(pid).ok().flatten().map(|f| f.ppid)
    }

    pub(super) fn same_account(pid: u32) -> bool {
        let me = me();
        process::facts(pid)
            .ok()
            .flatten()
            .is_some_and(|f| !f.ended && super::account_keeps(f.ruid, f.euid, me))
    }

    pub(super) fn folder(pid: u32) -> Option<PathBuf> {
        process::current_folder(pid)
    }

    pub(super) fn started(pid: u32) -> u64 {
        process::facts(pid)
            .ok()
            .flatten()
            .map_or(0, |f| f.started_us)
    }
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::path::PathBuf;

    use super::{Program, Seen};
    use crate::sys::{winlist, winproc};

    pub(super) fn listed() -> io::Result<Vec<Seen>> {
        let rows = winlist::rows()
            .ok_or_else(|| io::Error::other("the list of processes could not be read"))?;
        let mut out = Vec::new();
        for (pid, parent, name) in rows {
            if pid == 0 {
                continue;
            }
            // The command line is read only where a rule needs it.
            let needs_args =
                super::runner(&name, true).is_some() || name.eq_ignore_ascii_case("cmd.exe");
            // The account is asked before another process's command line
            // is read: a process of another account is left out unread.
            let (args, account) = if needs_args {
                if !winlist::same_account(pid) {
                    continue;
                }
                let args = winproc::command_line(pid)
                    .map(|mut a| {
                        a.truncate(super::ARGS_KEPT);
                        a
                    })
                    .unwrap_or_default();
                (args, Some(true))
            } else {
                (Vec::new(), None)
            };
            out.push(Seen {
                pid,
                parent,
                started: None,
                program: Program {
                    exe: Some(name),
                    comm: None,
                    args,
                },
                account,
            });
        }
        Ok(out)
    }

    pub(super) fn parent_of(pid: u32) -> Option<u32> {
        winlist::parent_of(pid)
    }

    pub(super) fn same_account(pid: u32) -> bool {
        winlist::same_account(pid)
    }

    pub(super) fn folder(pid: u32) -> Option<PathBuf> {
        winproc::current_folder(pid)
    }

    pub(super) fn started(pid: u32) -> u64 {
        winlist::created(pid).unwrap_or(0)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use std::io;
    use std::path::PathBuf;

    use super::Seen;

    pub(super) fn listed() -> io::Result<Vec<Seen>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the list of processes is not available on this system",
        ))
    }

    pub(super) fn parent_of(pid: u32) -> Option<u32> {
        let _ = pid;
        None
    }

    pub(super) fn same_account(pid: u32) -> bool {
        let _ = pid;
        false
    }

    pub(super) fn folder(pid: u32) -> Option<PathBuf> {
        let _ = pid;
        None
    }

    pub(super) fn started(pid: u32) -> u64 {
        let _ = pid;
        0
    }
}

#[cfg(test)]
mod tests;
