//! `sandbox-exec`: the launcher of service plugins on Linux and macOS
//! (`docs/specs/plugins.md` 8.2, ADR 0114 and its amendments).
//!
//! The supervisor (in the window or the background session service)
//! starts this subcommand with the plugin's end of the RPC socketpair as
//! standard input. On Linux, still single-threaded, it:
//!
//! 1. checks its parent and asks for `SIGKILL` when the parent dies
//!    (`PR_SET_PDEATHSIG`; checked again afterwards, closing the race);
//! 2. marks every inherited descriptor above 2 close-on-exec, moves the
//!    channel to fd 3 and puts `/dev/null` on standard input;
//! 3. starts a new session (`setsid`: no controlling terminal);
//! 4. sets resource limits: no core files, the data limit (`RLIMIT_DATA`,
//!    which counts heap and private mappings) to the memory limit, at most
//!    256 open descriptors;
//! 5. sets no-new-privileges;
//! 6. applies Landlock at the best ABI the kernel and the crate share:
//!    read and execute in the plugin's directory, execute on its ELF
//!    interpreter only, read in the system library directories, read and
//!    write (never execute) in its data directory, nothing else; all TCP
//!    binds and connects denied (ABI 4+); abstract sockets and signals
//!    scoped (ABI 6+); pathname socket connects denied (ABI 9+);
//! 7. installs two seccomp filters: one denying (`EPERM`) process
//!    creation, debugging and kernel-attack-surface calls, every `socket`
//!    and `io_uring` (which could create sockets around the first rule);
//!    one returning `ENOSYS` for `clone3` (so the C library falls back to
//!    `clone`, whose flags the first filter can inspect) and for the x32
//!    system call range (which would bypass rules by number);
//! 8. executes the plugin with a cleared environment holding only
//!    `<ENV_PREFIX>_RPC_FD=3` and the `--env` pairs.
//!
//! When Landlock cannot be enforced and `--require-landlock` is given
//! (untrusted plugins, spec 8.4), it exits with [`EXIT_SANDBOX`] before
//! running anything of the plugin.
//!
//! On macOS the same eight steps, each with the nearest means the system
//! has (see the `macos` module): parent death through a watcher process
//! forked before the box closes, descriptors as on Linux, a new session,
//! the core and open-file limits (memory is watched by the supervisor, as
//! the kernel does not enforce a data limit there), no exec outside the
//! plugin's own folder instead of no-new-privileges, the system sandbox
//! (`sandbox_init` with a deny-by-default profile) in place of Landlock and
//! seccomp, and the same cleared environment. When the sandbox cannot be
//! applied it exits with [`EXIT_SANDBOX`] for every plugin, bundled ones
//! included: macOS has no second layer to fall back on.

// Only Linux and macOS run the launcher; elsewhere the parser and
// constants stay for the tests and the message.
#![cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]

use std::process::ExitCode;

/// Exit status: the arguments are wrong.
pub const EXIT_USAGE: u8 = 64;
/// Exit status: setting up the sandbox failed.
pub const EXIT_SETUP: u8 = 71;
/// Exit status: the sandbox this plugin needs is not available.
pub const EXIT_SANDBOX: u8 = 78;
/// Exit status: the plugin could not be executed.
pub const EXIT_EXEC: u8 = 127;

/// The parsed command line.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Args {
    /// Print what the kernel supports and exit.
    pub probe: bool,
    /// The plugin executable.
    pub program: Option<std::path::PathBuf>,
    /// Read and execute.
    pub exec_dirs: Vec<std::path::PathBuf>,
    /// Read only.
    pub read_dirs: Vec<std::path::PathBuf>,
    /// Read and write.
    pub write_dirs: Vec<std::path::PathBuf>,
    /// `RLIMIT_DATA` in bytes.
    pub memory: Option<u64>,
    /// The supervisor's process id.
    pub parent: Option<u32>,
    /// Refuse to run without Landlock.
    pub require_landlock: bool,
    /// Extra environment for the plugin.
    pub env: Vec<(String, String)>,
}

/// Parses `sandbox-exec` arguments.
pub fn parse(args: &[String]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match arg.as_str() {
            "--probe" => a.probe = true,
            "--require-landlock" => a.require_landlock = true,
            "--program" => a.program = Some(value("--program")?.into()),
            "--exec" => a.exec_dirs.push(value("--exec")?.into()),
            "--read" => a.read_dirs.push(value("--read")?.into()),
            "--write" => a.write_dirs.push(value("--write")?.into()),
            "--memory" => {
                a.memory = Some(
                    value("--memory")?
                        .parse()
                        .map_err(|_| "--memory takes a number of bytes".to_owned())?,
                )
            }
            "--parent" => {
                a.parent = Some(
                    value("--parent")?
                        .parse()
                        .map_err(|_| "--parent takes a process id".to_owned())?,
                )
            }
            "--env" => {
                let kv = value("--env")?;
                let (k, v) = kv
                    .split_once('=')
                    .ok_or_else(|| "--env takes KEY=VALUE".to_owned())?;
                if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                    return Err(format!("bad environment name {k:?}"));
                }
                a.env.push((k.to_owned(), v.to_owned()));
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if !a.probe {
        let program = a.program.as_ref().ok_or("--program is required")?;
        if !program.is_absolute() {
            return Err("--program must be absolute".into());
        }
        for d in a.exec_dirs.iter().chain(&a.read_dirs).chain(&a.write_dirs) {
            if !d.is_absolute() {
                return Err(format!("{} is not absolute", d.display()));
            }
        }
        if a.memory.is_none() || a.parent.is_none() {
            return Err("--memory and --parent are required".into());
        }
    }
    Ok(a)
}

/// The ELF interpreter (`PT_INTERP`) of a 64-bit little-endian
/// executable, `None` for a static one. Bounded reads; never panics.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn elf_interpreter(bytes: &[u8]) -> Result<Option<std::path::PathBuf>, String> {
    let field = |o: usize, n: usize| bytes.get(o..o.checked_add(n)?);
    let u16_at =
        |o: usize| -> Option<u16> { Some(u16::from_le_bytes(field(o, 2)?.try_into().ok()?)) };
    let u32_at =
        |o: usize| -> Option<u32> { Some(u32::from_le_bytes(field(o, 4)?.try_into().ok()?)) };
    let u64_at =
        |o: usize| -> Option<u64> { Some(u64::from_le_bytes(field(o, 8)?.try_into().ok()?)) };
    if bytes.get(..4) != Some(b"\x7fELF") || bytes.get(4) != Some(&2) || bytes.get(5) != Some(&1) {
        return Err("not a 64-bit little-endian ELF executable".into());
    }
    let bad = || "malformed ELF header".to_owned();
    let phoff = usize::try_from(u64_at(0x20).ok_or_else(bad)?).map_err(|_| bad())?;
    let phentsize = usize::from(u16_at(0x36).ok_or_else(bad)?);
    let phnum = usize::from(u16_at(0x38).ok_or_else(bad)?);
    if phentsize < 56 || phnum > 256 {
        return Err(bad());
    }
    for i in 0..phnum {
        let base = phoff
            .checked_add(i.checked_mul(phentsize).ok_or_else(bad)?)
            .ok_or_else(bad)?;
        if u32_at(base).ok_or_else(bad)? != 3 {
            continue;
        }
        let at = |d: usize| base.checked_add(d).and_then(u64_at).ok_or_else(bad);
        let off = usize::try_from(at(8)?).map_err(|_| bad())?;
        let len = usize::try_from(at(32)?).map_err(|_| bad())?;
        if len == 0 || len > 4096 {
            return Err(bad());
        }
        let raw = bytes
            .get(off..off.checked_add(len).ok_or_else(bad)?)
            .ok_or_else(bad)?;
        let raw = raw.split(|b| *b == 0).next().unwrap_or_default();
        let s = std::str::from_utf8(raw).map_err(|_| bad())?;
        if !s.starts_with('/') {
            return Err(bad());
        }
        return Ok(Some(s.into()));
    }
    Ok(None)
}

/// Runs the subcommand; returns only on failure.
pub fn main(args: &[String]) -> ExitCode {
    let a = match parse(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("sandbox-exec: {e}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    #[cfg(target_os = "linux")]
    {
        if a.probe {
            return linux::probe();
        }
        linux::run(&a)
    }
    #[cfg(target_os = "macos")]
    {
        if a.probe {
            return macos::probe();
        }
        macos::run(&a)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = a;
        eprintln!("sandbox-exec: only Linux and macOS use this launcher");
        ExitCode::from(EXIT_SANDBOX)
    }
}

/// What every plugin on macOS may read besides its own folders: the
/// dynamic loader, the system libraries and the shared cache of them (on
/// macOS 13 and newer in the cryptex of the operating system), the time
/// zone files, and the null and random devices. Paths as the system
/// resolves them (`/etc` and `/var` are links into `/private`). The
/// counterpart of Linux's `/usr/lib`, `/lib` and `ld.so.cache`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const MACOS_SYSTEM_READ: &[&str] = &[
    "/usr/lib",
    "/System/Library",
    "/System/Volumes/Preboot/Cryptexes/OS",
    "/System/Cryptexes/OS",
    "/private/var/db/timezone",
    "/usr/share/zoneinfo",
    "/private/etc/localtime",
    "/dev/null",
    "/dev/urandom",
    "/dev/random",
];

/// Where the loader may map code from: the system libraries (and their
/// shared cache). The plugin's own folders are added per launch.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const MACOS_SYSTEM_CODE: &[&str] = &[
    "/usr/lib",
    "/System/Library",
    "/System/Volumes/Preboot/Cryptexes/OS",
    "/System/Cryptexes/OS",
];

/// A path as a string of the sandbox profile language. Only absolute,
/// UTF-8 paths without quotes, backslashes or control characters are
/// accepted (nothing needs escaping, so nothing can break out of the
/// string); anything else is refused, never escaped.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn profile_string(p: &std::path::Path) -> Result<String, String> {
    let s = p
        .to_str()
        .ok_or_else(|| format!("{} is not UTF-8", p.display()))?;
    if !s.starts_with('/') {
        return Err(format!("{s} is not absolute"));
    }
    if s.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
        return Err(format!(
            "{} holds a quote, a backslash or a control character",
            s.escape_debug()
        ));
    }
    Ok(format!("\"{s}\""))
}

/// ` (subpath "…")` for each path, as one string.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn subpaths(paths: &[std::path::PathBuf]) -> Result<String, String> {
    let mut out = String::new();
    for p in paths {
        out.push_str(" (subpath ");
        out.push_str(&profile_string(p)?);
        out.push(')');
    }
    Ok(out)
}

/// The macOS sandbox profile of one plugin: everything denied, then read
/// and code in its program's folders (`exec`, where it may also execute
/// programs), read in `read`, read and write in `write` (never executable),
/// read of [`MACOS_SYSTEM_READ`], code from [`MACOS_SYSTEM_CODE`], metadata
/// of every path (as Landlock, which does not confine `stat`), the list of
/// names in the root folder (every program's start needs it), writing to
/// `/dev/null`, signals to itself only, facts about itself only, and
/// reading system settings (`sysctl`) except those about processes. No
/// network, no new processes, no services of other programs (Mach
/// lookups), no shared memory.
///
/// The folders must be canonical: the system matches the paths it
/// resolved, so a folder named through a link would match nothing.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn seatbelt_profile(
    exec: &[std::path::PathBuf],
    read: &[std::path::PathBuf],
    write: &[std::path::PathBuf],
) -> Result<String, String> {
    let fixed = |l: &[&str]| -> Vec<std::path::PathBuf> {
        l.iter().map(std::path::PathBuf::from).collect()
    };
    let system_read = subpaths(&fixed(MACOS_SYSTEM_READ))?;
    let system_code = subpaths(&fixed(MACOS_SYSTEM_CODE))?;
    let exec_dirs = subpaths(exec)?;
    let read_dirs = subpaths(read)?;
    let write_dirs = subpaths(write)?;
    // Reading the root folder itself (not below it): every program's start
    // reads it, and one that may not ends at once (`SIGABRT`; seen on
    // macOS 15.8 in the project's macOS workflow). It shows only the names
    // of the top-level folders.
    let mut prof = String::from(
        "(version 1)\n(deny default)\n(allow file-read-metadata)\n\
         (allow file-read-data (literal \"/\"))\n",
    );
    prof.push_str(&format!("(allow file-read*{system_read})\n"));
    prof.push_str(&format!(
        "(allow file-map-executable{system_code}{exec_dirs})\n"
    ));
    if !exec.is_empty() {
        prof.push_str(&format!("(allow file-read*{exec_dirs})\n"));
        prof.push_str(&format!("(allow process-exec{exec_dirs})\n"));
    }
    if !read.is_empty() {
        prof.push_str(&format!("(allow file-read*{read_dirs})\n"));
    }
    if !write.is_empty() {
        prof.push_str(&format!("(allow file-read* file-write*{write_dirs})\n"));
    }
    prof.push_str("(allow file-write-data (literal \"/dev/null\"))\n");
    prof.push_str("(allow signal (target self))\n");
    prof.push_str("(allow sysctl-read)\n");
    // `(deny default)` does not cover these on macOS 15.8: without the
    // rules below a boxed program listed every process and read another
    // process's facts, current folder, and command line with its
    // environment (`KERN_PROCARGS2`), the service's included (seen in the
    // project's macOS workflow). The later rule wins.
    prof.push_str("(deny process-info*)\n");
    prof.push_str("(allow process-info* (target self))\n");
    prof.push_str("(deny sysctl-read (sysctl-name-prefix \"kern.proc\"))\n");
    Ok(prof)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::os::fd::AsFd;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;

    use landlock::{
        ABI, Access, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible, LandlockStatus,
        PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, Scope,
    };
    use rustix::process::{Resource, Rlimit, Signal};
    use seccompiler::{
        SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule, TargetArch, sock_filter,
    };

    use super::{Args, EXIT_EXEC, EXIT_SANDBOX, EXIT_SETUP};

    /// The newest Landlock ABI this build knows; the crate downgrades to
    /// what the kernel offers (best effort).
    const ABI_TARGET: ABI = ABI::V9;

    /// System library locations granted read access (when they exist).
    const SYSTEM_READ: &[&str] = &[
        "/usr/lib",
        "/usr/lib64",
        "/usr/lib32",
        "/lib",
        "/lib64",
        "/lib32",
        "/etc/ld.so.cache",
        "/etc/localtime",
        "/usr/share/zoneinfo",
    ];

    fn fail(code: u8, msg: impl std::fmt::Display) -> ExitCode {
        eprintln!("sandbox-exec: {msg}");
        ExitCode::from(code)
    }

    /// `--probe`: one line, `landlock-abi=<kernel> landlock-effective=<n>
    /// seccomp=<0|1>`. Restricts this short-lived process itself to learn
    /// the ABI (the crate reports it only after enforcement).
    pub(super) fn probe() -> ExitCode {
        let seccomp = std::fs::read_to_string("/proc/self/status")
            .is_ok_and(|s| s.lines().any(|l| l.starts_with("Seccomp:")));
        let status = Ruleset::default()
            .handle_access(AccessFs::Execute)
            .and_then(|r| r.create())
            .and_then(|r| r.restrict_self());
        let (kernel, effective) = match status.map(|s| s.landlock) {
            Ok(LandlockStatus::Available {
                effective_abi,
                kernel_abi,
            }) => (
                kernel_abi.unwrap_or(effective_abi as i32),
                effective_abi as i32,
            ),
            _ => (0, 0),
        };
        println!(
            "landlock-abi={kernel} landlock-effective={effective} seccomp={}",
            u8::from(seccomp)
        );
        ExitCode::SUCCESS
    }

    pub(super) fn run(a: &Args) -> ExitCode {
        let (Some(program), Some(memory), Some(parent)) = (&a.program, a.memory, a.parent) else {
            return fail(EXIT_SETUP, "incomplete arguments");
        };
        // 1. Parent death.
        let parent_ok =
            || rustix::process::getppid().map(|p| p.as_raw_nonzero().get() as u32) == Some(parent);
        if !parent_ok() {
            return fail(EXIT_SETUP, "the supervisor is gone");
        }
        if let Err(e) = rustix::process::set_parent_process_death_signal(Some(Signal::KILL)) {
            return fail(EXIT_SETUP, format!("PR_SET_PDEATHSIG: {e}"));
        }
        if !parent_ok() {
            return fail(EXIT_SETUP, "the supervisor is gone");
        }

        // The interpreter, read before descriptors are rearranged.
        let interp = match std::fs::read(program)
            .map_err(|e| e.to_string())
            .and_then(|b| super::elf_interpreter(&b))
        {
            Ok(i) => i,
            Err(e) => return fail(EXIT_EXEC, format!("{}: {e}", program.display())),
        };

        // 2. Descriptors.
        let stdin = std::io::stdin();
        let is_socket = rustix::fs::fstat(stdin.as_fd()).is_ok_and(|st| {
            rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::Socket
        });
        if !is_socket {
            return fail(EXIT_SETUP, "standard input is not the RPC socket");
        }
        if let Err(e) = sys::cloexec_from(3) {
            return fail(EXIT_SETUP, format!("closing inherited descriptors: {e}"));
        }
        if let Err(e) = sys::stdin_to_fd3() {
            return fail(EXIT_SETUP, format!("moving the channel: {e}"));
        }
        match std::fs::File::open("/dev/null") {
            Ok(null) => {
                if let Err(e) = rustix::stdio::dup2_stdin(&null) {
                    return fail(EXIT_SETUP, format!("stdin: {e}"));
                }
            }
            Err(e) => return fail(EXIT_SETUP, format!("/dev/null: {e}")),
        }

        // 3. Session.
        let _ = rustix::process::setsid();

        // 4. Limits.
        let limit = |r, v: u64| {
            rustix::process::setrlimit(
                r,
                Rlimit {
                    current: Some(v),
                    maximum: Some(v),
                },
            )
        };
        for (r, v, name) in [
            (Resource::Core, 0, "RLIMIT_CORE"),
            (Resource::Data, memory, "RLIMIT_DATA"),
            (Resource::Nofile, 256, "RLIMIT_NOFILE"),
        ] {
            if let Err(e) = limit(r, v) {
                return fail(EXIT_SETUP, format!("{name}: {e}"));
            }
        }

        // 5. No new privileges (Landlock and seccomp need it unprivileged).
        if let Err(e) = rustix::thread::set_no_new_privs(true) {
            return fail(EXIT_SETUP, format!("PR_SET_NO_NEW_PRIVS: {e}"));
        }

        // 6. Landlock.
        let report = match landlock(a, interp.as_deref()) {
            Ok(r) => r,
            Err(e) => return fail(EXIT_SETUP, format!("landlock: {e}")),
        };
        if report.enforced_abi == 0 && a.require_landlock {
            return fail(
                EXIT_SANDBOX,
                "needs Landlock, which this kernel does not offer (untrusted service plugin refused)",
            );
        }

        // 7. seccomp.
        let seccomp = match seccomp() {
            Ok(()) => "on".to_owned(),
            Err(e) if a.require_landlock => {
                return fail(EXIT_SANDBOX, format!("needs seccomp: {e}"));
            }
            Err(e) => format!("unavailable ({e})"),
        };
        eprintln!(
            "sandbox-exec: landlock {} (kernel ABI {}, enforced ABI {}), seccomp {seccomp}",
            report.status, report.kernel_abi, report.enforced_abi
        );

        // 8. Execute.
        let mut cmd = std::process::Command::new(program);
        cmd.env_clear().env(
            format!(
                "{}{}",
                crabitty_brand::ENV_PREFIX,
                crabitty_plugin_rpc::RPC_FD_ENV_SUFFIX
            ),
            crabitty_plugin_rpc::RPC_FD.to_string(),
        );
        for (k, v) in &a.env {
            cmd.env(k, v);
        }
        if let Some(d) = a.write_dirs.first() {
            cmd.current_dir(d);
        }
        let e = cmd.exec();
        fail(EXIT_EXEC, format!("{}: {e}", program.display()))
    }

    struct Report {
        status: &'static str,
        kernel_abi: i32,
        enforced_abi: i32,
    }

    /// Opened paths that exist, each with whether it is a directory (a
    /// rule on a file may only carry file rights; anything else would make
    /// the crate drop rights and report partial enforcement).
    fn existing(paths: impl IntoIterator<Item = PathBuf>) -> Vec<(PathFd, bool)> {
        paths
            .into_iter()
            .filter_map(|p| {
                let dir = std::fs::metadata(&p).ok()?.is_dir();
                Some((PathFd::new(&p).ok()?, dir))
            })
            .collect()
    }

    fn rule((fd, dir): (PathFd, bool), access: BitFlags<AccessFs>) -> PathBeneath<PathFd> {
        let access = if dir {
            access
        } else {
            access & AccessFs::from_file(ABI_TARGET)
        };
        PathBeneath::new(fd, access)
    }

    fn landlock(a: &Args, interp: Option<&Path>) -> Result<Report, landlock::RulesetError> {
        let all = AccessFs::from_all(ABI_TARGET);
        let read: BitFlags<AccessFs> = AccessFs::ReadFile | AccessFs::ReadDir;
        let exec = read | AccessFs::Execute;
        let write = all & !AccessFs::Execute;

        let mut ruleset = Ruleset::default()
            .set_compatibility(CompatLevel::BestEffort)
            .handle_access(all)?
            .handle_access(AccessNet::from_all(ABI_TARGET))?
            .scope(Scope::from_all(ABI_TARGET))?
            .create()?;
        for fd in existing(a.exec_dirs.iter().cloned()) {
            ruleset = ruleset.add_rule(rule(fd, exec))?;
        }
        let read_paths = SYSTEM_READ
            .iter()
            .map(PathBuf::from)
            .chain(a.read_dirs.iter().cloned());
        for fd in existing(read_paths) {
            ruleset = ruleset.add_rule(rule(fd, read))?;
        }
        if let Some(i) = interp {
            // The kernel opens the interpreter for execution too; granting
            // execute on this one file rather than on a library directory
            // keeps every other program in those directories unexecutable.
            for fd in existing([i.to_path_buf()]) {
                ruleset = ruleset.add_rule(rule(fd, AccessFs::Execute | AccessFs::ReadFile))?;
            }
        }
        for fd in existing([PathBuf::from("/dev/null")]) {
            ruleset = ruleset.add_rule(rule(fd, AccessFs::ReadFile | AccessFs::WriteFile))?;
        }
        for fd in existing(a.write_dirs.iter().cloned()) {
            ruleset = ruleset.add_rule(rule(fd, write))?;
        }
        let status = ruleset.restrict_self()?;
        let (kernel_abi, effective) = match status.landlock {
            LandlockStatus::Available {
                effective_abi,
                kernel_abi,
            } => (
                kernel_abi.unwrap_or(effective_abi as i32),
                effective_abi as i32,
            ),
            _ => (0, 0),
        };
        let (label, enforced_abi) = match status.ruleset {
            RulesetStatus::FullyEnforced => ("fully enforced", effective),
            RulesetStatus::PartiallyEnforced => ("partially enforced", effective),
            RulesetStatus::NotEnforced => ("not enforced", 0),
        };
        Ok(Report {
            status: label,
            kernel_abi,
            enforced_abi,
        })
    }

    #[cfg(target_arch = "x86_64")]
    const ARCH: (TargetArch, u32) = (TargetArch::x86_64, 0xC000_003E);
    #[cfg(target_arch = "aarch64")]
    const ARCH: (TargetArch, u32) = (TargetArch::aarch64, 0xC000_00B7);

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn denied_calls() -> Vec<i64> {
        let mut v = vec![
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_pidfd_getfd,
            libc::SYS_kcmp,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_pivot_root,
            libc::SYS_chroot,
            libc::SYS_move_mount,
            libc::SYS_open_tree,
            libc::SYS_fsopen,
            libc::SYS_fsconfig,
            libc::SYS_fsmount,
            libc::SYS_fspick,
            libc::SYS_mount_setattr,
            libc::SYS_unshare,
            libc::SYS_setns,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_keyctl,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_userfaultfd,
            libc::SYS_kexec_load,
            libc::SYS_kexec_file_load,
            libc::SYS_init_module,
            libc::SYS_finit_module,
            libc::SYS_delete_module,
            libc::SYS_open_by_handle_at,
            libc::SYS_name_to_handle_at,
            libc::SYS_fanotify_init,
            libc::SYS_swapon,
            libc::SYS_swapoff,
            libc::SYS_reboot,
            libc::SYS_acct,
            libc::SYS_quotactl,
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
            libc::SYS_socket,
        ];
        #[cfg(target_arch = "x86_64")]
        v.extend([
            libc::SYS_fork,
            libc::SYS_vfork,
            libc::SYS_iopl,
            libc::SYS_ioperm,
        ]);
        v
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn seccomp() -> Result<(), String> {
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = denied_calls()
            .into_iter()
            .map(|nr| (nr, Vec::new()))
            .collect();
        // `clone` without CLONE_THREAD creates a process; threads stay
        // allowed (Go and Rust runtimes need them).
        let new_process = SeccompCondition::new(
            0,
            SeccompCmpArgLen::Qword,
            SeccompCmpOp::MaskedEq(libc::CLONE_THREAD as u64),
            0,
        )
        .and_then(|c| SeccompRule::new(vec![c]))
        .map_err(|e| e.to_string())?;
        rules.insert(libc::SYS_clone, vec![new_process]);
        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(libc::EPERM as u32),
            ARCH.0,
        )
        .map_err(|e| e.to_string())?;
        let program: seccompiler::BpfProgram = filter
            .try_into()
            .map_err(|e: seccompiler::BackendError| e.to_string())?;
        seccompiler::apply_filter(&program).map_err(|e| e.to_string())?;
        seccompiler::apply_filter(&enosys_filter()).map_err(|e| e.to_string())?;
        Ok(())
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    fn seccomp() -> Result<(), String> {
        Err("no filter for this architecture".into())
    }

    /// `clone3` and the x32 range (system call numbers with bit 30 set,
    /// which share the x86-64 audit architecture) return `ENOSYS`.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn enosys_filter() -> Vec<sock_filter> {
        const LD_W_ABS: u16 = 0x20;
        const JEQ_K: u16 = 0x15;
        const JGE_K: u16 = 0x35;
        const RET_K: u16 = 0x06;
        const ALLOW: u32 = 0x7fff_0000;
        const ERRNO: u32 = 0x0005_0000;
        let i = |code, jt, jf, k| sock_filter { code, jt, jf, k };
        vec![
            // A = seccomp_data.arch
            i(LD_W_ABS, 0, 0, 4),
            // other architectures: the first filter already kills them
            i(JEQ_K, 0, 5, ARCH.1),
            // A = seccomp_data.nr
            i(LD_W_ABS, 0, 0, 0),
            i(JGE_K, 2, 0, 0x4000_0000),
            i(JEQ_K, 1, 0, libc::SYS_clone3 as u32),
            i(RET_K, 0, 0, ALLOW),
            i(RET_K, 0, 0, ERRNO | libc::ENOSYS as u32),
            i(RET_K, 0, 0, ALLOW),
        ]
    }

    /// The two descriptor operations with no safe equivalent.
    #[allow(unsafe_code)]
    mod sys {
        use std::io;

        /// Marks every descriptor from `first` up close-on-exec.
        pub(super) fn cloexec_from(first: u32) -> io::Result<()> {
            // SAFETY: `close_range` with CLOSE_RANGE_CLOEXEC only sets a
            // flag on descriptors; it closes nothing, so no object in this
            // process loses a descriptor it owns. Integer arguments only.
            let r = unsafe {
                libc::syscall(
                    libc::SYS_close_range,
                    first,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                )
            };
            if r == 0 {
                return Ok(());
            }
            // Kernels before 5.11: walk the open descriptors instead.
            let fds: Vec<i32> = std::fs::read_dir("/proc/self/fd")?
                .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                .filter(|fd: &i32| *fd >= first as i32)
                .collect();
            for fd in fds {
                // SAFETY: F_SETFD on a number that may since have been
                // closed (the directory's own descriptor) fails with EBADF
                // and changes nothing; integer arguments only.
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
            Ok(())
        }

        /// Duplicates standard input (the channel) to descriptor 3,
        /// without close-on-exec.
        pub(super) fn stdin_to_fd3() -> io::Result<()> {
            // SAFETY: `dup2` takes integers. Descriptor 3 is not owned by
            // any object in this process: this single-threaded launcher
            // has opened nothing that is still open, and whatever was
            // inherited at 3 belongs to no one here (it was just marked
            // close-on-exec); `dup2` replaces it atomically.
            let r = unsafe { libc::dup2(0, crabitty_plugin_rpc::RPC_FD) };
            if r == crabitty_plugin_rpc::RPC_FD {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }
}

/// The macOS launcher. The same eight steps as Linux's, each with the
/// nearest means the system has.
#[cfg(target_os = "macos")]
mod macos {
    use std::os::fd::AsFd;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::ExitCode;

    use rustix::process::{Resource, Rlimit};

    use super::{Args, EXIT_EXEC, EXIT_SANDBOX, EXIT_SETUP};

    fn fail(code: u8, msg: impl std::fmt::Display) -> ExitCode {
        eprintln!("sandbox-exec: {msg}");
        ExitCode::from(code)
    }

    /// `--probe`: one line, `seatbelt=<0|1>`: whether this system applies
    /// a sandbox profile (tried on this short-lived process itself with a
    /// profile that allows everything).
    pub(super) fn probe() -> ExitCode {
        let ok = sys::sandbox_init("(version 1)\n(allow default)\n").is_ok();
        println!("seatbelt={}", u8::from(ok));
        ExitCode::SUCCESS
    }

    /// The folders that exist, canonical (the sandbox matches the paths
    /// the system resolved; a temporary folder under `/var` is really
    /// under `/private/var`).
    fn canonical(paths: &[PathBuf]) -> Vec<PathBuf> {
        paths
            .iter()
            .filter_map(|p| std::fs::canonicalize(p).ok())
            .collect()
    }

    pub(super) fn run(a: &Args) -> ExitCode {
        let (Some(program), Some(memory), Some(parent)) = (&a.program, a.memory, a.parent) else {
            return fail(EXIT_SETUP, "incomplete arguments");
        };
        // 1. Parent death: checked here; enforced by the watcher (below).
        let service = match i32::try_from(parent) {
            Ok(p) if p > 1 => p,
            _ => return fail(EXIT_SETUP, "bad supervisor process id"),
        };
        let parent_ok =
            || rustix::process::getppid().map(|p| p.as_raw_nonzero().get()) == Some(service);
        if !parent_ok() {
            return fail(EXIT_SETUP, "the supervisor is gone");
        }

        // 2. Descriptors: only 0 to 2 and the channel at 3 reach the plugin.
        let is_socket = rustix::fs::fstat(std::io::stdin().as_fd()).is_ok_and(|st| {
            rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::Socket
        });
        if !is_socket {
            return fail(EXIT_SETUP, "standard input is not the RPC socket");
        }
        // Closed, not marked: the watcher forked below never executes, so
        // a close-on-exec mark would leave it holding whatever this process
        // inherited (a terminal's end, another program's pipe) for the
        // plugin's whole life.
        if let Err(e) = crabitty_pty::close_from(3) {
            return fail(EXIT_SETUP, format!("closing inherited descriptors: {e}"));
        }
        if let Err(e) = sys::stdin_to_fd3() {
            return fail(EXIT_SETUP, format!("moving the channel: {e}"));
        }
        match std::fs::File::open("/dev/null") {
            Ok(null) => {
                if let Err(e) = rustix::stdio::dup2_stdin(&null) {
                    return fail(EXIT_SETUP, format!("stdin: {e}"));
                }
            }
            Err(e) => return fail(EXIT_SETUP, format!("/dev/null: {e}")),
        }

        // 3. Session.
        let _ = rustix::process::setsid();

        // 4. Limits: no core files, 256 open descriptors. Not the memory
        // limit: macOS refuses `RLIMIT_DATA` and `RLIMIT_AS` of 256 MiB
        // (`EINVAL`) and holds no mapped memory to either (measured on
        // macOS 15.8 in the project's macOS workflow); the supervisor reads
        // the plugin's footprint instead (`plugin-host`, `service.rs`).
        let _ = memory;
        let limit = |r, v: u64| {
            rustix::process::setrlimit(
                r,
                Rlimit {
                    current: Some(v),
                    maximum: Some(v),
                },
            )
        };
        for (r, v, name) in [
            (Resource::Core, 0, "RLIMIT_CORE"),
            (Resource::Nofile, 256, "RLIMIT_NOFILE"),
        ] {
            if let Err(e) = limit(r, v) {
                return fail(EXIT_SETUP, format!("{name}: {e}"));
            }
        }

        // 5. No new privileges: macOS has no such switch. The profile lets
        // the plugin execute only programs in its own folder, which holds
        // files of this account, so no exec can gain privileges.

        // 6. and 7. The profile, built before anything is forked so that a
        // bad path fails here.
        let exec = canonical(&a.exec_dirs);
        let read = canonical(&a.read_dirs);
        let write = canonical(&a.write_dirs);
        let profile = match super::seatbelt_profile(&exec, &read, &write) {
            Ok(p) => p,
            Err(e) => return fail(EXIT_SETUP, format!("sandbox profile: {e}")),
        };

        // 1. (continued) The watcher: a process forked while this one is
        // single-threaded and before the box closes, that ends the plugin
        // when the service ends.
        let watcher = match sys::start_watcher(service) {
            Ok(pid) => pid,
            Err(e) => return fail(EXIT_SETUP, format!("parent watcher: {e}")),
        };

        if let Err(e) = sys::sandbox_init(&profile) {
            // Every trust level: without the sandbox nothing confines the
            // plugin at all (macOS has no second layer like seccomp).
            sys::stop_watcher(watcher);
            return fail(
                EXIT_SANDBOX,
                format!(
                    "the macOS sandbox refused the plugin's profile ({e}); the plugin was not started"
                ),
            );
        }
        eprintln!(
            "sandbox-exec: seatbelt applied (deny by default, {} folders), parent watcher {watcher}, \
             limits core 0 and 256 open files, memory watched by the supervisor",
            exec.len() + read.len() + write.len()
        );

        // 8. Execute.
        let mut cmd = std::process::Command::new(program);
        cmd.env_clear().env(
            format!(
                "{}{}",
                crabitty_brand::ENV_PREFIX,
                crabitty_plugin_rpc::RPC_FD_ENV_SUFFIX
            ),
            crabitty_plugin_rpc::RPC_FD.to_string(),
        );
        for (k, v) in &a.env {
            cmd.env(k, v);
        }
        if let Some(d) = a.write_dirs.first() {
            cmd.current_dir(d);
        }
        let e = cmd.exec();
        fail(EXIT_EXEC, format!("{}: {e}", program.display()))
    }

    /// The calls with no safe form: moving the channel, the system sandbox
    /// and the watcher process.
    #[allow(unsafe_code)]
    mod sys {
        use std::ffi::{CStr, CString, c_char, c_int};
        use std::io;

        // `<sandbox.h>`: deprecated by Apple since macOS 10.8 but present
        // and honoured on the systems this runs on (verified by the macOS
        // workflow's tests); part of `libSystem`, which every program
        // links.
        unsafe extern "C" {
            #[link_name = "sandbox_init"]
            fn sys_sandbox_init(
                profile: *const c_char,
                flags: u64,
                errorbuf: *mut *mut c_char,
            ) -> c_int;
            #[link_name = "sandbox_free_error"]
            fn sys_sandbox_free_error(errorbuf: *mut c_char);
        }

        /// Applies `profile` (the profile language as text; flags 0) to
        /// this process and everything it executes. Irreversible.
        pub(super) fn sandbox_init(profile: &str) -> Result<(), String> {
            let text = CString::new(profile).map_err(|_| "NUL in the profile".to_owned())?;
            let mut err: *mut c_char = std::ptr::null_mut();
            // SAFETY: `text` is a NUL-terminated string that lives across
            // the call; `err` is a valid place for the library to store a
            // pointer to its own error string, which is read and freed
            // with `sandbox_free_error` below and not used after.
            let r = unsafe { sys_sandbox_init(text.as_ptr(), 0, &mut err) };
            if r == 0 {
                return Ok(());
            }
            let msg = if err.is_null() {
                format!("status {r}")
            } else {
                // SAFETY: on failure the library sets `err` to a
                // NUL-terminated string it allocated; it is only read here.
                let m = unsafe { CStr::from_ptr(err) }
                    .to_string_lossy()
                    .into_owned();
                // SAFETY: the library's own error string, freed once with
                // its own function and not used afterwards (`m` is a copy).
                unsafe { sys_sandbox_free_error(err) };
                m
            };
            Err(msg)
        }

        /// Duplicates standard input (the channel) to descriptor 3,
        /// without close-on-exec.
        pub(super) fn stdin_to_fd3() -> io::Result<()> {
            // SAFETY: `dup2` takes integers. Descriptor 3 is not owned by
            // any object in this process: this single-threaded launcher
            // has opened nothing that is still open, and whatever was
            // inherited at 3 belongs to no one here (it was just marked
            // close-on-exec); `dup2` replaces it atomically.
            let r = unsafe { libc::dup2(0, crabitty_plugin_rpc::RPC_FD) };
            if r == crabitty_plugin_rpc::RPC_FD {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }

        /// Forks the watcher and returns its process id. The watcher waits
        /// for the service (`service`) or the plugin (this process, whose
        /// id survives the exec) to end; when the service ends first it
        /// kills the plugin. It is this process's child, unsandboxed, holds
        /// no descriptor of it, and the sandboxed plugin cannot signal it.
        pub(super) fn start_watcher(service: c_int) -> io::Result<c_int> {
            let plugin = std::process::id() as c_int;
            // SAFETY: this launcher is single-threaded (it runs before the
            // plugin tool starts any thread), so the child is a complete
            // copy with no lock held by another thread; the child runs
            // only `watch`, which makes async-signal-safe system calls and
            // ends with `_exit`, never returning into Rust code.
            let pid = unsafe { libc::fork() };
            match pid {
                -1 => Err(io::Error::last_os_error()),
                0 => watch(service, plugin),
                p => Ok(p),
            }
        }

        /// Ends a watcher that is no longer needed (the launcher fails).
        pub(super) fn stop_watcher(pid: c_int) {
            // SAFETY: integers only; `pid` is this process's own child,
            // not reaped yet, so the number cannot name another process.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
        }

        /// `EVFILT_PROC` with `NOTE_EXIT` for `pid` on `kq`: `Ok(false)`
        /// when there is no such process (it has ended).
        fn watch_exit(kq: c_int, pid: c_int) -> Result<bool, c_int> {
            let change = libc::kevent {
                ident: pid as libc::uintptr_t,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_ONESHOT,
                fflags: libc::NOTE_EXIT,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            loop {
                // SAFETY: one change read from this frame, no event list
                // (registration only, errors come back as -1 and errno),
                // no timeout.
                let r = unsafe {
                    libc::kevent(kq, &change, 1, std::ptr::null_mut(), 0, std::ptr::null())
                };
                if r == 0 {
                    return Ok(true);
                }
                let e = io::Error::last_os_error().raw_os_error().unwrap_or(0);
                match e {
                    libc::EINTR => continue,
                    libc::ESRCH => return Ok(false),
                    other => return Err(other),
                }
            }
        }

        /// Signals the watcher ignores: whatever reaches its group or
        /// session by accident (a terminal's hang-up, a stop request) must
        /// not end it. `SIGKILL` and `SIGSTOP` cannot be ignored; the
        /// sandbox keeps the plugin from sending any signal to it.
        const IGNORED: [c_int; 13] = [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGUSR1,
            libc::SIGUSR2,
            libc::SIGPIPE,
            libc::SIGALRM,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGXCPU,
            libc::SIGXFSZ,
        ];

        /// The watcher's whole life. Async-signal-safe calls only.
        fn watch(service: c_int, plugin: c_int) -> ! {
            // Hold nothing of the launcher: above all not the channel,
            // whose end the service must see when the plugin ends. The
            // launcher closed every inherited descriptor from 3 up before
            // the fork, so 0 to 3 are all it has.
            for fd in 0..=3 {
                // SAFETY: closing numbers this child owns as a copy; no
                // Rust object of the child is used after this.
                unsafe { libc::close(fd) };
            }
            // A session and group of its own: a signal the plugin sends to
            // its group or session does not include the watcher.
            // SAFETY: no arguments; this child leads no group yet.
            unsafe { libc::setsid() };
            for sig in IGNORED {
                // SAFETY: integers only; `SIG_IGN` installs no handler.
                unsafe { libc::signal(sig, libc::SIG_IGN) };
            }
            let kill_plugin = || {
                // SAFETY: integers only. The plugin is this process's
                // parent while `getppid` names it, so the number cannot
                // have been reused for another process.
                unsafe {
                    if libc::getppid() == plugin {
                        libc::kill(plugin, libc::SIGKILL);
                    }
                    libc::_exit(0)
                }
            };
            // SAFETY: no arguments.
            let kq = unsafe { libc::kqueue() };
            if kq < 0 {
                // Cannot watch: fail closed.
                kill_plugin();
            }
            match watch_exit(kq, service) {
                Ok(true) => {}
                // The service already ended, or it cannot be watched.
                Ok(false) | Err(_) => kill_plugin(),
            }
            match watch_exit(kq, plugin) {
                Ok(true) => {}
                // SAFETY: no arguments; the plugin is gone.
                Ok(false) => unsafe { libc::_exit(0) },
                Err(_) => kill_plugin(),
            }
            let mut ev = libc::kevent {
                ident: 0,
                filter: 0,
                flags: 0,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            loop {
                // SAFETY: no changes, one event written into `ev` in this
                // frame, no timeout (waits until one of the two ends).
                let n =
                    unsafe { libc::kevent(kq, std::ptr::null(), 0, &mut ev, 1, std::ptr::null()) };
                if n == 1 {
                    if ev.ident == service as libc::uintptr_t {
                        kill_plugin();
                    }
                    // The plugin ended.
                    // SAFETY: no arguments.
                    unsafe { libc::_exit(0) };
                }
                if n < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    kill_plugin();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    // The launcher runs only on Linux (it refuses elsewhere; Windows
    // service plugins use AppContainer, covered by plugin-host's
    // tests/service_windows.rs), and its paths are Unix paths.
    #[cfg(unix)]
    #[test]
    fn arguments() {
        let a = parse(&s(&[
            "--program",
            "/p/bin/x",
            "--exec",
            "/p",
            "--write",
            "/d",
            "--memory",
            "1024",
            "--parent",
            "7",
            "--require-landlock",
            "--env",
            "A_B=c=d",
        ]))
        .unwrap();
        assert_eq!(a.program.as_deref(), Some(std::path::Path::new("/p/bin/x")));
        assert_eq!(a.env, vec![("A_B".to_owned(), "c=d".to_owned())]);
        assert!(a.require_landlock);
        for bad in [
            &["--program", "rel"][..],
            &["--program", "/x"],
            &[
                "--program",
                "/x",
                "--memory",
                "1",
                "--parent",
                "1",
                "--exec",
                "rel",
            ],
            &["--env", "=x"],
            &["--env", "A-B=x"],
            &["--memory", "lots"],
            &["--frobnicate"],
        ] {
            assert!(parse(&s(bad)).is_err(), "{bad:?}");
        }
        assert!(parse(&s(&["--probe"])).unwrap().probe);
    }

    /// The macOS profile (built and checked on every system; applied only
    /// on macOS): everything denied first; the data folder readable and
    /// writable but never executable; the plugin's folder readable and
    /// executable; nothing for the network, new processes or other
    /// programs' services; paths that could break out of a string refused.
    #[test]
    fn the_macos_profile_denies_by_default_and_never_executes_data() {
        use std::path::PathBuf;
        let exec = [PathBuf::from("/Users/a b/plugins/x")];
        let write = [PathBuf::from("/Users/a b/data/x")];
        let p = seatbelt_profile(&exec, &[], &write).unwrap();
        let lines: Vec<&str> = p.lines().collect();
        assert_eq!(lines[0], "(version 1)");
        assert_eq!(lines[1], "(deny default)");
        let with = |op: &str| -> Vec<&str> {
            lines
                .iter()
                .copied()
                .filter(|l| l.starts_with(&format!("(allow {op}")))
                .collect()
        };
        let data = "(subpath \"/Users/a b/data/x\")";
        let plugin = "(subpath \"/Users/a b/plugins/x\")";
        assert!(
            with("file-read* file-write*")
                .iter()
                .any(|l| l.contains(data))
        );
        for op in ["process-exec", "file-map-executable"] {
            assert!(with(op).iter().all(|l| !l.contains(data)), "{op}");
            assert!(with(op).iter().any(|l| l.contains(plugin)), "{op}");
        }
        for absent in [
            "network",
            "process-fork",
            "mach-lookup",
            "ipc-posix",
            "(allow default)",
            "iokit",
        ] {
            assert!(!p.contains(absent), "{absent}");
        }
        assert!(p.contains("(allow signal (target self))"));
        // Facts about other processes: denied after the general allows.
        let deny_info = p.find("(deny process-info*)").unwrap();
        assert!(deny_info < p.find("(allow process-info* (target self))").unwrap());
        assert!(
            p.find("(allow sysctl-read)").unwrap()
                < p.find("(deny sysctl-read (sysctl-name-prefix \"kern.proc\"))")
                    .unwrap()
        );
        for bad in ["/a\"b", "/a\\b", "/a\nb", "rel/x"] {
            assert!(
                seatbelt_profile(&[PathBuf::from(bad)], &[], &[]).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn interpreter_of_this_test_binary() {
        let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        if cfg!(all(
            target_os = "linux",
            target_pointer_width = "64",
            target_endian = "little"
        )) {
            let i = elf_interpreter(&me).unwrap();
            // Dynamically linked test binaries name ld.so.
            assert!(i.is_some_and(|p| p.to_string_lossy().contains("ld")));
        }
        // Hostile headers never panic.
        assert!(elf_interpreter(b"").is_err());
        assert!(elf_interpreter(b"\x7fELF\x02\x01").is_err());
        let mut h = vec![0u8; 64];
        h[..6].copy_from_slice(b"\x7fELF\x02\x01");
        h[0x20..0x28].copy_from_slice(&u64::MAX.to_le_bytes());
        h[0x36] = 56;
        h[0x38] = 1;
        assert!(elf_interpreter(&h).is_err());
        h[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        h.extend_from_slice(&[0; 56]);
        h[64] = 3;
        h[72..80].copy_from_slice(&u64::MAX.to_le_bytes());
        h[96..104].copy_from_slice(&8u64.to_le_bytes());
        assert!(elf_interpreter(&h).is_err());
    }
}
