//! `sandbox-exec`: the Linux launcher of service plugins
//! (`docs/specs/plugins.md` 8.2, ADR 0114 and its amendments).
//!
//! The GUI's supervisor starts this subcommand with the plugin's end of
//! the RPC socketpair as standard input. Still single-threaded, it:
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

// Only Linux runs the launcher; elsewhere the parser and constants stay
// for the tests and the message.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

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
    #[cfg(not(target_os = "linux"))]
    {
        let _ = a;
        eprintln!("sandbox-exec: only Linux uses this launcher");
        ExitCode::from(EXIT_SANDBOX)
    }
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
                hermitty_brand::ENV_PREFIX,
                hermitty_plugin_rpc::RPC_FD_ENV_SUFFIX
            ),
            hermitty_plugin_rpc::RPC_FD.to_string(),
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
            let r = unsafe { libc::dup2(0, hermitty_plugin_rpc::RPC_FD) };
            if r == hermitty_plugin_rpc::RPC_FD {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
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
