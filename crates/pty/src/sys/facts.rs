//! The system calls behind [`crate::process`]: one narrow function per
//! fact, so that a first run on a Mac shows which one is wrong. Allowed to
//! use `unsafe`; each block carries its argument. Everything these
//! functions get back is turned into facts by the plain functions of
//! [`crate::process`], which every platform tests.
//!
//! Sources. Declarations: the `libc` crate 0.2.191, `src/unix/bsd/apple/mod.rs`
//! (cited by line below) and `src/unix/bsd/mod.rs` (`getpwuid_r`, :785;
//! `struct passwd`, :34). Behaviour (return values, error numbers, buffer
//! sizes): Apple's `<libproc.h>`, `<sys/proc_info.h>` and `sysctl(3)` as I
//! remember them. There is no SDK and no network here, so every statement
//! about behaviour below is **from memory and has not been checked on a
//! Mac**; the sizes are checked against `libc`'s declarations at compile
//! time.

#![allow(unsafe_code)]

use std::io;

/// A field of an account's entry in the account database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccountField {
    /// `pw_name`.
    Name,
    /// `pw_shell`.
    Shell,
    /// `pw_dir`.
    Home,
}

/// The login shell (`pw_shell`) of account `uid` as raw bytes;
/// `Ok(None)` when the database has no such account or no shell.
pub(crate) fn account_shell(uid: u32) -> io::Result<Option<Vec<u8>>> {
    account_field(uid, AccountField::Shell)
}

/// A field of account `uid`'s entry as raw bytes; `Ok(None)` when the
/// database has no such account or the field is not set.
///
/// `getpwuid_r(3)` (POSIX): the strings the filled `struct passwd` points
/// to are stored in the caller's buffer; `ERANGE` asks for a larger one.
/// The buffer starts at 1 KiB and grows to at most 64 KiB. The field is
/// read out of our own buffer by offset, so nothing outside it is read
/// even if the library pointed elsewhere (then: `Ok(None)`).
pub(crate) fn account_field(uid: u32, field: AccountField) -> io::Result<Option<Vec<u8>>> {
    let mut size = 1024usize;
    loop {
        let mut buf: Vec<libc::c_char> = vec![0; size];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call: `pwd` is a
        // zero-initialised `struct passwd` owned by this frame, `buf` holds
        // `buf.len()` bytes and outlives the call, `result` is a local the
        // function writes. `getpwuid_r` is thread-safe (that is what the
        // `_r` is for) and writes only into these three.
        let r = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &raw mut result,
            )
        };
        if r == libc::ERANGE && size < 64 * 1024 {
            size *= 4;
            continue;
        }
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r));
        }
        if result.is_null() {
            return Ok(None);
        }
        // SAFETY: all-zero is a valid `struct passwd` (integers and raw
        // pointers), and on success the call filled it in place.
        let pwd = unsafe { pwd.assume_init() };
        let at = match field {
            AccountField::Name => pwd.pw_name,
            AccountField::Shell => pwd.pw_shell,
            AccountField::Home => pwd.pw_dir,
        };
        if at.is_null() {
            return Ok(None);
        }
        let start = buf.as_ptr() as usize;
        let Some(offset) = (at as usize).checked_sub(start).filter(|o| *o < buf.len()) else {
            return Ok(None);
        };
        let bytes: Vec<u8> = buf[offset..]
            .iter()
            .map(|&c| c as u8)
            .take_while(|&b| b != 0)
            .collect();
        return Ok(Some(bytes));
    }
}

#[cfg(target_os = "macos")]
pub(crate) use apple::*;

#[cfg(target_os = "macos")]
mod apple {
    use std::ffi::c_int;
    use std::io;
    use std::mem::{MaybeUninit, size_of};
    use std::path::PathBuf;

    use crate::process::BsdInfo;

    // The sizes `libc` declares, worked out by hand from its field lists
    // (aarch64, 8-byte alignment of the `u64` and `i64` fields):
    // `proc_bsdinfo` (mod.rs:669) is 12 `u32`, 16 + 32 name bytes, 6 more
    // 32-bit fields and two `u64`: 136 bytes. `vinfo_stat` (:1015) is 136,
    // `vnode_info` (:1041) 152, `vnode_info_path` (:1050) 152 + 1024
    // (`MAXPATHLEN`), `proc_vnodepathinfo` (:1059) twice that: 2352. Apple's
    // headers give the same numbers as far as I remember
    // (`PROC_PIDTBSDINFO_SIZE`, `PROC_PIDVNODEPATHINFO_SIZE`); unverified.
    const _: () = assert!(size_of::<libc::proc_bsdinfo>() == 136);
    const _: () = assert!(size_of::<libc::proc_vnodepathinfo>() == 2352);
    const _: () = assert!(libc::SZOMB == crate::process::SZOMB);
    const _: () = assert!(libc::MAXCOMLEN == 16);

    /// `proc_pidinfo` into `T`: `Ok(Some)` when the system filled all of
    /// it, `Ok(None)` for no such process (`ESRCH`).
    ///
    /// `proc_pidinfo` returns the number of bytes it wrote, or 0 (the
    /// library turns the system call's -1 into 0) with `errno` set
    /// (from memory, `<libproc.h>`). A short answer is an error, never a
    /// half-read structure.
    ///
    /// # Safety
    /// `T` must be plain data for which every bit pattern is valid
    /// (integers and integer arrays only), as `proc_bsdinfo` and
    /// `proc_vnodepathinfo` are.
    unsafe fn pid_info<T>(pid: u32, flavor: c_int) -> io::Result<Option<T>> {
        let Ok(pid) = c_int::try_from(pid) else {
            return Ok(None);
        };
        if pid <= 0 {
            return Ok(None);
        }
        let size = c_int::try_from(size_of::<T>()).map_err(|_| io::ErrorKind::InvalidInput)?;
        let mut out = MaybeUninit::<T>::zeroed();
        // SAFETY: `out` is owned by this frame and `size` bytes long, the
        // size we pass; the call writes at most `buffersize` bytes into
        // `buffer` and reads nothing through it. `arg` 0 is what both
        // flavours used here take.
        let n = unsafe { libc::proc_pidinfo(pid, flavor, 0, out.as_mut_ptr().cast(), size) };
        if n <= 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::ESRCH) => Ok(None),
                Some(0) | None => Err(io::Error::other("the process table gave no answer")),
                _ => Err(e),
            };
        }
        if n != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the process table gave a short answer",
            ));
        }
        // SAFETY: zero-initialised and then fully written by the call; the
        // caller promised every bit pattern is a valid `T`.
        Ok(Some(unsafe { out.assume_init() }))
    }

    /// `proc_pidinfo(pid, PROC_PIDTBSDINFO)` (flavour 3, mod.rs:3983): the
    /// process's state, parent, group, terminal group, uids, names, start
    /// time and controlling terminal. Allowed for any process of any
    /// account (from memory: `ps` reads it without privilege). A process
    /// that ended and waits to be reaped is not found (`ESRCH`, seen on
    /// macOS 15 in the project's macOS workflow); `SZOMB` is still read as
    /// not alive should a system answer with it.
    ///
    /// Seen on that run: the start time (`pbi_start_tvsec`,
    /// `pbi_start_tvusec`) has microsecond precision, is the same on every
    /// read, differs for two processes started 552 µs apart and does not
    /// change at `exec`; `e_tdev` equals `st_rdev` of the terminal
    /// `ptsname` names, and is `0xffffffff` for a process without one.
    pub(crate) fn bsd_info(pid: u32) -> io::Result<Option<BsdInfo>> {
        // SAFETY: `proc_bsdinfo` holds only integers and `c_char` arrays.
        let Some(i) = (unsafe { pid_info::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO)? })
        else {
            return Ok(None);
        };
        let mut comm = [0u8; 16];
        for (d, s) in comm.iter_mut().zip(i.pbi_comm.iter()) {
            *d = *s as u8;
        }
        let mut name = [0u8; 32];
        for (d, s) in name.iter_mut().zip(i.pbi_name.iter()) {
            *d = *s as u8;
        }
        Ok(Some(BsdInfo {
            status: i.pbi_status,
            ppid: i.pbi_ppid,
            pgid: i.pbi_pgid,
            tpgid: i.e_tpgid,
            uid: i.pbi_uid,
            ruid: i.pbi_ruid,
            comm,
            name,
            started_us: crate::process::start_us(i.pbi_start_tvsec, i.pbi_start_tvusec),
            tdev: i.e_tdev,
        }))
    }

    /// `proc_pidpath(getpid())` (`<libproc.h>`; mod.rs:5501): the path of
    /// the executable this process runs, as the system names it (seen on
    /// macOS 15: the real path, the same as `current_exe`). `None` when the
    /// call fails or the answer is not an absolute path.
    pub(crate) fn own_path() -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt as _;
        const SIZE: usize = 4096;
        const _: () = assert!(SIZE as c_int == libc::PROC_PIDPATHINFO_MAXSIZE);
        let pid = rustix::process::getpid().as_raw_nonzero().get();
        let mut buf = vec![0u8; SIZE];
        // SAFETY: `buf` holds `SIZE` bytes and outlives the call, which
        // writes at most `buffersize` bytes into it (the path and its NUL)
        // and keeps no pointer; `SIZE` fits in `u32`. It returns the
        // path's length, or 0 or less on an error.
        let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), SIZE as u32) };
        let n = usize::try_from(n).ok().filter(|n| *n > 0 && *n < SIZE)?;
        buf.truncate(n);
        let path = crate::process::until_nul(&buf);
        (path.first() == Some(&b'/')).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
    }

    /// `proc_pidinfo(pid, PROC_PIDVNODEPATHINFO)` (flavour 9, mod.rs:3986):
    /// the current folder's path (`pvi_cdir.vip_path`, `MAXPATHLEN` =
    /// 1024 bytes, NUL-terminated). Only for processes of this account
    /// (from memory: another account's answers `EPERM`). A folder whose
    /// path is longer than 1024 bytes has no path here (unverified what
    /// the system then answers: an empty path reads as unknown).
    pub(crate) fn current_folder(pid: u32) -> io::Result<Option<PathBuf>> {
        // SAFETY: `proc_vnodepathinfo` holds only integers and integer
        // arrays.
        let Some(v) =
            (unsafe { pid_info::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO)? })
        else {
            return Ok(None);
        };
        let bytes: Vec<u8> = v
            .pvi_cdir
            .vip_path
            .iter()
            .flatten()
            .map(|&c| c as u8)
            .collect();
        Ok(crate::process::folder_from(&bytes))
    }

    /// `sysctl` `{CTL_KERN, KERN_ARGMAX}` (mod.rs:3594, :3610): the
    /// largest argument and environment area, which bounds a
    /// `KERN_PROCARGS2` answer.
    fn arg_max() -> io::Result<usize> {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut value: c_int = 0;
        let mut len = size_of::<c_int>();
        // SAFETY: `mib` names two levels and lives through the call;
        // `value` is a `c_int` and `len` says so; no new value is set
        // (null, 0).
        let r = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&raw mut value).cast(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        if len != size_of::<c_int>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the argument limit came back in another size",
            ));
        }
        usize::try_from(value)
            .ok()
            .filter(|v| *v > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no argument limit"))
    }

    /// `sysctl` `{CTL_KERN, KERN_PROCARGS2, pid}` (mod.rs:3977): the raw
    /// argument area of `pid` (see [`crate::process::parse_procargs2`]),
    /// at most `KERN_ARGMAX` and at most [`crate::process::MAX_ARGS_BYTES`]
    /// bytes. `Ok(None)` when the system does not give it: no such process
    /// (`ESRCH`), or `EINVAL`, which (from memory) it answers for a
    /// process that ended, one of another account, and when the buffer is
    /// too small for the area.
    pub(crate) fn procargs2(pid: u32) -> io::Result<Option<Vec<u8>>> {
        let Ok(pid) = c_int::try_from(pid) else {
            return Ok(None);
        };
        if pid <= 0 {
            return Ok(None);
        }
        let size = arg_max()?.min(crate::process::MAX_ARGS_BYTES);
        let mut buf = vec![0u8; size];
        let mut len = size;
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: `mib` names three levels and lives through the call;
        // `buf` holds `len` bytes, and the system writes at most `len`
        // bytes and stores in `len` how many it wrote; no new value is
        // set (null, 0).
        let r = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::ESRCH | libc::EINVAL) => Ok(None),
                _ => Err(e),
            };
        }
        buf.truncate(len.min(size));
        Ok(Some(buf))
    }

    /// Most process ids listed (far above any Mac's process limit).
    const MAX_PIDS: usize = 1 << 20;

    /// `proc_pid_rusage(pid, RUSAGE_INFO_V2)` (`<libproc.h>`; `libc`
    /// 0.2.191 `src/unix/bsd/apple/mod.rs` lines 1126 and 4251): the
    /// process's physical footprint in bytes (`ri_phys_footprint`, the
    /// figure Activity Monitor shows as memory). `Ok(None)` for no such
    /// process. The macOS launcher of service plugins has no enforced data
    /// limit (the kernel ignores `RLIMIT_DATA` for mapped memory), so the
    /// service reads this to end a plugin over its memory limit.
    pub(crate) fn phys_footprint(pid: u32) -> io::Result<Option<u64>> {
        let Ok(pid) = c_int::try_from(pid) else {
            return Ok(None);
        };
        if pid <= 0 {
            return Ok(None);
        }
        let mut out = MaybeUninit::<libc::rusage_info_v2>::zeroed();
        // SAFETY: `out` is owned by this frame and is a `rusage_info_v2`,
        // the structure the flavour `RUSAGE_INFO_V2` writes (and nothing
        // more); it holds only integers and byte arrays, so every bit
        // pattern is valid.
        let r =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, out.as_mut_ptr().cast()) };
        if r != 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::ESRCH) => Ok(None),
                _ => Err(e),
            };
        }
        // SAFETY: zero-initialised and written by the call that succeeded.
        Ok(Some(unsafe { out.assume_init() }.ri_phys_footprint))
    }

    /// `proc_listallpids` (mod.rs:5469): every process id.
    ///
    /// From memory (`<libproc.h>`): with a null buffer it answers how
    /// many processes there are, and with a buffer it fills it and answers
    /// how many it wrote. Whether that count is of ids or of bytes is not
    /// verified, so neither is trusted further than the buffer: the buffer
    /// is zeroed, the count is cut to its length and zeroes are dropped
    /// ([`crate::process::pids_from`]). A buffer the answer filled to the
    /// last slot may have been too small: it is tried again twice as
    /// large, at most three times, then the listing fails rather than
    /// answer with part of the list.
    pub(crate) fn all_pids() -> io::Result<Vec<u32>> {
        // SAFETY: a null buffer of size 0 asks for the count only; nothing
        // is written.
        let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if n <= 0 {
            let e = io::Error::last_os_error();
            return Err(if e.raw_os_error().unwrap_or(0) == 0 {
                io::Error::other("the process list gave no answer")
            } else {
                e
            });
        }
        let n = usize::try_from(n).unwrap_or(MAX_PIDS);
        let mut cap = n.saturating_add(n / 4).saturating_add(64).min(MAX_PIDS);
        for _ in 0..3 {
            let mut buf: Vec<c_int> = vec![0; cap];
            let bytes = c_int::try_from(cap * size_of::<c_int>())
                .map_err(|_| io::Error::other("the process list is too long"))?;
            // SAFETY: `buf` holds `cap` zeroed `c_int`, `bytes` bytes, and
            // outlives the call, which writes at most `bytes` bytes.
            let got = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
            if got < 0 {
                return Err(io::Error::last_os_error());
            }
            if usize::try_from(got).unwrap_or(usize::MAX) < cap {
                return Ok(crate::process::pids_from(&buf, got));
            }
            if cap == MAX_PIDS {
                break;
            }
            cap = cap.saturating_mul(2).min(MAX_PIDS);
        }
        Err(io::Error::other(
            "the process list did not fit the space given for it",
        ))
    }
}
