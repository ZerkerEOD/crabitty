//! Probes 5 to 7: a second account, a pipe between the two accounts, and
//! the list of pipes.
//!
//! - `facts runas <user> <ms> <command line>`: starts a command as `user`
//!   with `CreateProcessWithLogonW` (password from `FACTS_GUEST_PW`) and
//!   waits for it.
//! - `facts p6server <user> <pipe name> <seconds>`: serves the pipe with a
//!   DACL that admits `user` with read, write, read-attributes, read-control
//!   and synchronize only, and reports who each client is.
//! - `facts guestprobe <pipe name> <tag>`: the client side, run as the
//!   other account.
//! - `facts listpipes <tag> [other pipe name]`.

use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_NOT_ALL_ASSIGNED, ERROR_PIPE_CONNECTED, HANDLE, LocalFree,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupAccountNameW, LookupPrivilegeValueW,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, RevertToSelf, SE_IMPERSONATE_NAME,
    SE_PRIVILEGE_REMOVED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FindClose, FindFirstFileW,
    FindNextFileW, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, PIPE_ACCESS_INBOUND, ReadFile,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WIN32_FIND_DATAW, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    ImpersonateNamedPipeClient, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, CreateProcessWithLogonW, GetCurrentProcess, GetCurrentThread,
    GetExitCodeProcess, LOGON_WITH_PROFILE, OpenProcess, OpenProcessToken, OpenThreadToken,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW, WaitForSingleObject,
};

use crate::pc::Sd;
use crate::util::{
    Owned, fact, last_error, note, own_sid, print_token, random_hex, sid_string, token_facts, wide,
};

/// Access a guest is given on the pipe, and asks for when it opens it.
const GUEST_ACCESS: u32 = 0x0012_0083;

pub fn runas(args: &[String]) {
    let (Some(user), Some(ms)) = (
        args.first(),
        args.get(1).and_then(|m| m.parse::<u32>().ok()),
    ) else {
        fact("p5.runas", "no answer (usage)");
        return;
    };
    let command_line = args.get(2..).map(|a| a.join(" ")).unwrap_or_default();
    let password = std::env::var("FACTS_GUEST_PW").unwrap_or_default();
    let (u, d, p) = (wide(user), wide("."), wide(&password));
    let mut cmd = wide(&command_line);
    let dir = std::env::var("FACTS_GUEST_DIR").ok().map(|s| wide(&s));
    let si = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: all strings are NUL-terminated; the command line is mutable;
    // `si` and `pi` are valid.
    let ok = unsafe {
        CreateProcessWithLogonW(
            u.as_ptr(),
            d.as_ptr(),
            p.as_ptr(),
            LOGON_WITH_PROFILE,
            std::ptr::null(),
            cmd.as_mut_ptr(),
            CREATE_NO_WINDOW,
            std::ptr::null(),
            dir.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        println!("RUNAS started=no error={}", last_error());
        return;
    }
    let process = Owned(pi.hProcess);
    drop(Owned(pi.hThread));
    // SAFETY: our handle to the started process.
    let w = unsafe { WaitForSingleObject(process.raw(), ms) };
    let mut code = 0u32;
    // SAFETY: as above.
    unsafe { GetExitCodeProcess(process.raw(), &mut code) };
    println!(
        "RUNAS started=yes finished={} exit={code}",
        if w == WAIT_OBJECT_0 { "yes" } else { "no" }
    );
}

fn account_sid(name: &str) -> Option<String> {
    let w = wide(name);
    let mut sid = vec![0u8; 256];
    let mut sid_len = sid.len() as u32;
    let mut dom = vec![0u16; 256];
    let mut dom_len = dom.len() as u32;
    let mut used = 0;
    // SAFETY: buffers and their lengths are passed.
    let ok = unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            w.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut sid_len,
            dom.as_mut_ptr(),
            &mut dom_len,
            &mut used,
        )
    };
    if ok == 0 {
        None
    } else {
        Some(sid_string(sid.as_mut_ptr().cast()))
    }
}

fn drop_impersonate_privilege() -> String {
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: the current-process pseudo handle; `tok` is writable.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut tok,
        )
    } == 0
    {
        return format!("no (OpenProcessToken error {})", last_error());
    }
    let tok = Owned(tok);
    let mut tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES::default()],
    };
    // SAFETY: a constant name; the LUID is writable.
    if unsafe {
        LookupPrivilegeValueW(
            std::ptr::null(),
            SE_IMPERSONATE_NAME,
            &mut tp.Privileges[0].Luid,
        )
    } == 0
    {
        return format!("no (lookup error {})", last_error());
    }
    tp.Privileges[0].Attributes = SE_PRIVILEGE_REMOVED;
    // SAFETY: `tp` holds one entry.
    let ok = unsafe {
        AdjustTokenPrivileges(
            tok.raw(),
            0,
            &tp,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    let e = last_error();
    let after = crate::util::privilege_state(tok.raw(), SE_IMPERSONATE_NAME);
    if ok == 0 {
        format!("no (error {e}); now {after}")
    } else if e == ERROR_NOT_ALL_ASSIGNED {
        format!("not held to begin with; now {after}")
    } else {
        format!("removed; now {after}")
    }
}

fn wait_io(h: HANDLE, ov: &OVERLAPPED, ms: u32) -> Result<u32, u32> {
    // SAFETY: `ov.hEvent` is an open event of the operation.
    let w = unsafe { WaitForSingleObject(ov.hEvent, ms) };
    if w != WAIT_OBJECT_0 {
        // SAFETY: cancels the operation `ov` belongs to.
        unsafe { CancelIoEx(h, ov) };
    }
    let mut n = 0u32;
    // SAFETY: waits for the operation to finish either way.
    if unsafe { GetOverlappedResult(h, ov, &mut n, 1) } == 0 {
        Err(last_error())
    } else {
        Ok(n)
    }
}

pub fn p6server(args: &[String]) {
    let (Some(user), Some(name), Some(secs)) = (
        args.first(),
        args.get(1),
        args.get(2).and_then(|s| s.parse::<u64>().ok()),
    ) else {
        fact("p6.server", "no answer (usage)");
        return;
    };
    crate::util::watchdog(secs + 30);
    let Some(guest) = account_sid(user) else {
        fact(
            "p6.server.guest_sid",
            format!("no answer (LookupAccountNameW error {})", last_error()),
        );
        return;
    };
    fact("p6.server.guest_sid", &guest);
    let own = own_sid();
    fact("p6.server.own_sid", &own);
    fact(
        "p6.server.se_impersonate_privilege_removed_before_serving",
        drop_impersonate_privilege(),
    );
    let sddl = format!("O:{own}D:P(A;;GA;;;{own})(A;;0x00120083;;;{guest})");
    let sd = match Sd::from_sddl(&sddl) {
        Ok(sd) => sd,
        Err(e) => {
            fact("p6.server.pipe_created", format!("no ({e})"));
            return;
        }
    };
    let sa = sd.attributes();
    let path = wide(&format!("\\\\.\\pipe\\{name}"));
    // SAFETY: NUL-terminated name; `sa` points at a live descriptor.
    let pipe = unsafe {
        CreateNamedPipeW(
            path.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            &sa,
        )
    };
    let Some(pipe) = Owned::new(pipe) else {
        fact(
            "p6.server.pipe_created",
            format!("no (error {})", last_error()),
        );
        return;
    };
    fact("p6.server.pipe_created", format!("yes ({sddl})"));
    // SAFETY: a manual-reset event with default security.
    let Some(ev) = Owned::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) })
    else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut untagged = 0;
    while Instant::now() < deadline {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        let mut ov = OVERLAPPED {
            hEvent: ev.raw(),
            ..Default::default()
        };
        // SAFETY: `ov` outlives the operation (waited for in `wait_io`).
        let connected = unsafe { ConnectNamedPipe(pipe.raw(), &mut ov) } != 0 || {
            let e = last_error();
            e == ERROR_PIPE_CONNECTED
                || (e == ERROR_IO_PENDING && wait_io(pipe.raw(), &ov, left).is_ok())
        };
        if !connected {
            break;
        }
        // Read one byte: the client's tag.
        let mut byte = [0u8; 1];
        let mut n = 0u32;
        let mut rov = OVERLAPPED {
            hEvent: ev.raw(),
            ..Default::default()
        };
        // SAFETY: `rov` and `byte` outlive the read (waited for below).
        let started = unsafe { ReadFile(pipe.raw(), byte.as_mut_ptr(), 1, &mut n, &mut rov) } != 0
            || last_error() == ERROR_IO_PENDING;
        let got = started
            && wait_io(pipe.raw(), &rov, 10_000)
                .map(|n| n == 1)
                .unwrap_or(false);
        let tag = if got {
            (byte[0] as char).to_string()
        } else {
            untagged += 1;
            format!("untagged{untagged}")
        };
        let prefix = format!("p6.server.client_{tag}");
        if got {
            serve_one(&prefix, pipe.raw());
            // Answer so the client knows it may end.
            let ack = [b'K'];
            let mut wov = OVERLAPPED {
                hEvent: ev.raw(),
                ..Default::default()
            };
            // SAFETY: `wov` and `ack` outlive the write.
            if unsafe { WriteFile(pipe.raw(), ack.as_ptr(), 1, &mut n, &mut wov) } != 0
                || last_error() == ERROR_IO_PENDING
            {
                let _ = wait_io(pipe.raw(), &wov, 5000);
            }
            std::thread::sleep(Duration::from_millis(300));
        } else {
            fact(
                &format!("{prefix}.read_first_byte"),
                "no (the client sent nothing)",
            );
        }
        // SAFETY: the connected server end.
        unsafe { DisconnectNamedPipe(pipe.raw()) };
    }
    note("p6 server finished");
}

fn serve_one(prefix: &str, pipe: HANDLE) {
    // SAFETY: one byte was read from this pipe end.
    if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
        fact(
            &format!("{prefix}.impersonate_named_pipe_client"),
            format!("no (error {})", last_error()),
        );
    } else {
        fact(&format!("{prefix}.impersonate_named_pipe_client"), "yes");
        let mut t: HANDLE = std::ptr::null_mut();
        // SAFETY: the current thread's pseudo handle; `t` is writable.
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut t) };
        let err = last_error();
        // SAFETY: undoes the impersonation of this thread.
        let reverted = unsafe { RevertToSelf() } != 0;
        if opened == 0 {
            fact(
                &format!("{prefix}.open_thread_token"),
                format!("no (error {err})"),
            );
        } else {
            let t = Owned(t);
            fact(&format!("{prefix}.open_thread_token"), "yes");
            print_token(prefix, &token_facts(t.raw(), true));
        }
        fact(
            &format!("{prefix}.revert_to_self"),
            if reverted { "yes" } else { "no" },
        );
    }
    // The approach in use today: the client's process id, then its process.
    let mut pid = 0u32;
    // SAFETY: `pid` is writable.
    if unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) } == 0 {
        fact(
            &format!("{prefix}.pid_approach"),
            format!("no (GetNamedPipeClientProcessId error {})", last_error()),
        );
        return;
    }
    // SAFETY: plain call; the handle is checked.
    let Some(process) =
        Owned::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
    else {
        fact(
            &format!("{prefix}.pid_approach"),
            format!(
                "pid {pid}; OpenProcess(QUERY_LIMITED) error {}",
                last_error()
            ),
        );
        return;
    };
    let mut t: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is open with QUERY_LIMITED; `t` is writable.
    if unsafe { OpenProcessToken(process.raw(), TOKEN_QUERY, &mut t) } == 0 {
        fact(
            &format!("{prefix}.pid_approach"),
            format!(
                "pid {pid}; OpenProcess yes; OpenProcessToken error {}",
                last_error()
            ),
        );
        return;
    }
    let t = Owned(t);
    fact(
        &format!("{prefix}.pid_approach"),
        format!(
            "pid {pid}; OpenProcess yes; OpenProcessToken yes; user {}",
            token_facts(t.raw(), false).user
        ),
    );
}

fn open_pipe(path: &[u16], access: u32) -> Result<Owned, u32> {
    // SAFETY: NUL-terminated name; identification-level quality of service.
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            std::ptr::null_mut(),
        )
    };
    Owned::new(h).ok_or_else(last_error)
}

pub fn guestprobe(args: &[String]) {
    crate::util::watchdog(60);
    let (Some(name), Some(tag)) = (args.first(), args.get(1)) else {
        return;
    };
    crate::who::run(&[format!("p5.as_guest_{tag}")]);
    let path = wide(&format!("\\\\.\\pipe\\{name}"));
    let prefix = format!("p6.guest_{tag}");
    match open_pipe(&path, GUEST_ACCESS) {
        Err(e) => fact(
            &format!("{prefix}.open_with_exact_rights"),
            format!("no (error {e})"),
        ),
        Ok(h) => {
            fact(&format!("{prefix}.open_with_exact_rights"), "yes");
            let mut owner: PSID = std::ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: `h` is open with READ_CONTROL; the out pointers are
            // writable; the descriptor is freed below.
            let e = unsafe {
                GetSecurityInfo(
                    h.raw(),
                    SE_KERNEL_OBJECT,
                    OWNER_SECURITY_INFORMATION,
                    &mut owner,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut sd,
                )
            };
            if e == 0 && !owner.is_null() {
                fact(
                    &format!("{prefix}.read_pipe_owner_sid"),
                    format!("yes ({})", sid_string(owner)),
                );
                // SAFETY: allocated by GetSecurityInfo with LocalAlloc.
                unsafe { LocalFree(sd) };
            } else {
                fact(
                    &format!("{prefix}.read_pipe_owner_sid"),
                    format!("no (error {e})"),
                );
            }
            let byte = [tag.as_bytes().first().copied().unwrap_or(b'?')];
            let mut n = 0u32;
            // SAFETY: a synchronous pipe end; one byte.
            let wrote =
                unsafe { WriteFile(h.raw(), byte.as_ptr(), 1, &mut n, std::ptr::null_mut()) } != 0;
            fact(
                &format!("{prefix}.wrote_one_byte"),
                if wrote { "yes" } else { "no" },
            );
            let mut ack = [0u8; 1];
            // SAFETY: as above; the server answers with one byte.
            let read =
                unsafe { ReadFile(h.raw(), ack.as_mut_ptr(), 1, &mut n, std::ptr::null_mut()) }
                    != 0;
            fact(
                &format!("{prefix}.server_answered"),
                if read && n == 1 { "yes" } else { "no" },
            );
        }
    }
    // A second instance of the same name, made by the guest.
    // SAFETY: NUL-terminated name; default security.
    let second = unsafe {
        CreateNamedPipeW(
            path.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            std::ptr::null(),
        )
    };
    match Owned::new(second) {
        Some(_) => fact(
            &format!("{prefix}.guest_creates_second_instance"),
            "yes (it must not)",
        ),
        None => fact(
            &format!("{prefix}.guest_creates_second_instance"),
            format!("no (error {})", last_error()),
        ),
    }
    // Generic rights include the right to create an instance.
    std::thread::sleep(Duration::from_millis(500));
    match open_pipe(&path, 0xC000_0000) {
        Ok(_) => fact(&format!("{prefix}.open_with_generic_read_write"), "yes"),
        Err(e) => fact(
            &format!("{prefix}.open_with_generic_read_write"),
            format!("no (error {e})"),
        ),
    }
    listpipes(&[format!("guest_{tag}"), name.clone()]);
}

pub fn listpipes(args: &[String]) {
    let tag = args.first().cloned().unwrap_or_else(|| "runner".into());
    let other = args.get(1).cloned();
    let prefix = format!("p7.{tag}");
    let mine = format!("factslist-{}", random_hex(8));
    let w = wide(&format!("\\\\.\\pipe\\{mine}"));
    // SAFETY: NUL-terminated name; default security.
    let own = Owned::new(unsafe {
        CreateNamedPipeW(
            w.as_ptr(),
            PIPE_ACCESS_INBOUND,
            PIPE_TYPE_BYTE | PIPE_WAIT,
            1,
            512,
            512,
            0,
            std::ptr::null(),
        )
    });
    if own.is_none() {
        fact(
            &format!("{prefix}.made_own_pipe"),
            format!("no (error {})", last_error()),
        );
    }
    let pattern = wide("\\\\.\\pipe\\*");
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: NUL-terminated pattern; `data` is writable.
    let h = unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) };
    if h.is_null() || h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        fact(
            &format!("{prefix}.find_first_file_lists_pipes"),
            format!("no (error {})", last_error()),
        );
        return;
    }
    let mut names = Vec::new();
    loop {
        let n = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        names.push(String::from_utf16_lossy(&data.cFileName[..n]));
        // SAFETY: `h` is an open search handle.
        if unsafe { FindNextFileW(h, &mut data) } == 0 || names.len() > 100_000 {
            break;
        }
    }
    // SAFETY: the search handle, closed once.
    unsafe { FindClose(h) };
    fact(
        &format!("{prefix}.find_first_file_lists_pipes"),
        format!("yes ({} names)", names.len()),
    );
    fact(
        &format!("{prefix}.lists_own_new_pipe"),
        if names.iter().any(|n| n == &mine) {
            "yes"
        } else {
            "no"
        },
    );
    if let Some(other) = other {
        fact(
            &format!("{prefix}.lists_other_accounts_pipe"),
            if names.iter().any(|n| n == &other) {
                "yes"
            } else {
                "no"
            },
        );
    }
    drop(own);
}
