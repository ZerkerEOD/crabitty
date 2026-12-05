//! Probe 3: handle duplication between two processes of one account.
//!
//! This process opens a helper of the same account with
//! `PROCESS_DUP_HANDLE`, starts a program in a job, duplicates the job and
//! the program's process handle into the helper, and the helper ends the
//! job and waits on the process. `facts asmedium p3` runs the same at
//! medium integrity when the runner's own level is higher.

use windows_sys::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetLengthSid, SID_AND_ATTRIBUTES, SecurityImpersonation, SetTokenInformation,
    TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel, TokenPrimary,
};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE, SE_GROUP_INTEGRITY,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess,
    OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESTDHANDLES,
    STARTUPINFOW, WaitForSingleObject,
};

use crate::host::{dup_into, open_for_dup};
use crate::util::{Owned, Peer, Sid, fact, last_error, own_token, token_facts, wide};

pub fn run(args: &[String]) {
    crate::util::watchdog(90);
    let tag = args
        .iter()
        .position(|a| a == "--tag")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| "as_runner".into());
    let parent: Option<u32> = args
        .iter()
        .position(|a| a == "--parent")
        .and_then(|i| args.get(i + 1))
        .and_then(|p| p.parse().ok());
    let prefix = format!("p3.{tag}");
    if let Some(t) = own_token() {
        let f = token_facts(t.raw(), false);
        fact(&format!("{prefix}.own_integrity"), &f.integrity);
        fact(
            &format!("{prefix}.own_administrators_enabled"),
            &f.admins_enabled,
        );
    }
    let file = crate::p1::temp_file(&format!("p3-{tag}"));
    let Ok(mut peer) = Peer::spawn("peer", &["client", "sync", &file]) else {
        fact(
            &format!("{prefix}.open_same_account_process_for_dup"),
            "no answer (helper did not start)",
        );
        return;
    };
    let target = match open_for_dup(peer.pid()) {
        Ok(t) => {
            fact(
                &format!("{prefix}.open_same_account_process_for_dup"),
                "yes",
            );
            t
        }
        Err(e) => {
            fact(
                &format!("{prefix}.open_same_account_process_for_dup"),
                format!("no (error {e})"),
            );
            return;
        }
    };
    if let Some(parent) = parent {
        fact(
            &format!("{prefix}.open_higher_integrity_parent_for_dup"),
            match open_for_dup(parent) {
                Ok(_) => "yes".to_string(),
                Err(e) => format!("no (error {e})"),
            },
        );
    }
    let started = match crate::pc::start(
        "cmd.exe /d /c ping -n 60 127.0.0.1 >nul",
        None,
        CREATE_NO_WINDOW,
    ) {
        Ok(s) => s,
        Err(e) => {
            fact(
                &format!("{prefix}.job_terminated_from_other_process"),
                format!("no answer ({e})"),
            );
            return;
        }
    };
    let p = dup_into(
        target.raw(),
        started.process.raw(),
        SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
    );
    let j = dup_into(
        target.raw(),
        started.job.raw(),
        JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE,
    );
    fact(
        &format!("{prefix}.duplicate_process_handle_into_other"),
        match &p {
            Ok(_) => "yes".into(),
            Err(e) => format!("no (error {e})"),
        },
    );
    fact(
        &format!("{prefix}.duplicate_job_handle_into_other"),
        match &j {
            Ok(_) => "yes".into(),
            Err(e) => format!("no (error {e})"),
        },
    );
    if let (Ok(p), Ok(j)) = (p, j) {
        let t = peer
            .call(&format!("termjob {j}"), 5000)
            .unwrap_or_else(|| "no answer".into());
        fact(
            &format!("{prefix}.terminate_job_object_there"),
            if t.starts_with("OK") {
                "yes".to_string()
            } else {
                format!("no ({t})")
            },
        );
        let w = peer
            .call(&format!("waitproc {p} 5000"), 7000)
            .unwrap_or_else(|| "no answer".into());
        fact(
            &format!("{prefix}.wait_for_single_object_there"),
            if w.starts_with("OK signalled") {
                format!("yes ({w})")
            } else {
                format!("no ({w})")
            },
        );
    }
    // SAFETY: our own handle to the program.
    let ended = unsafe { WaitForSingleObject(started.process.raw(), 2000) } == WAIT_OBJECT_0;
    fact(
        &format!("{prefix}.program_ended_for_us_too"),
        if ended { "yes" } else { "no" },
    );
    peer.kill();
}

/// Runs this program with `args` under a copy of our token whose integrity
/// level is medium, with our standard output and error.
pub fn as_medium(args: &[String]) {
    crate::util::watchdog(120);
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: the current-process pseudo handle; `tok` is writable.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
            &mut tok,
        )
    } == 0
    {
        fact(
            "p3.medium.launch",
            format!("no (OpenProcessToken error {})", last_error()),
        );
        return;
    }
    let tok = Owned(tok);
    let mut dup: HANDLE = std::ptr::null_mut();
    // SAFETY: `tok` is open with TOKEN_DUPLICATE; `dup` is writable.
    if unsafe {
        DuplicateTokenEx(
            tok.raw(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
            std::ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut dup,
        )
    } == 0
    {
        fact(
            "p3.medium.launch",
            format!("no (DuplicateTokenEx error {})", last_error()),
        );
        return;
    }
    let dup = Owned(dup);
    let Some(sid) = Sid::parse("S-1-16-8192") else {
        fact("p3.medium.launch", "no (medium label SID)");
        return;
    };
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: sid.0,
            Attributes: SE_GROUP_INTEGRITY as u32,
        },
    };
    // SAFETY: `label` is a TOKEN_MANDATORY_LABEL whose SID stays alive for
    // the call; the length counts the SID.
    let len = size_of::<TOKEN_MANDATORY_LABEL>() as u32 + unsafe { GetLengthSid(sid.0) };
    // SAFETY: as above.
    if unsafe {
        SetTokenInformation(
            dup.raw(),
            TokenIntegrityLevel,
            (&raw const label).cast(),
            len,
        )
    } == 0
    {
        fact(
            "p3.medium.launch",
            format!("no (SetTokenInformation error {})", last_error()),
        );
        return;
    }
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut cmd = wide(&format!(
        "\"{exe}\" {} --parent {}",
        args.join(" "),
        std::process::id()
    ));
    // SAFETY: standard handles of this process.
    let (out, err) = unsafe {
        (
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
        )
    };
    // SAFETY: open handles of this process; only the inherit flag changes.
    unsafe {
        SetHandleInformation(out, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        SetHandleInformation(err, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
    }
    let mut si = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdOutput = out;
    si.hStdError = err;
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: `dup` is a primary token; the command line is mutable and
    // NUL-terminated; `si` and `pi` are valid.
    let ok = unsafe {
        CreateProcessAsUserW(
            dup.raw(),
            std::ptr::null(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        fact(
            "p3.medium.launch",
            format!("no (CreateProcessAsUserW error {})", last_error()),
        );
        return;
    }
    let process = Owned(pi.hProcess);
    drop(Owned(pi.hThread));
    fact("p3.medium.launch", "yes");
    // SAFETY: our handle to the started process.
    unsafe { WaitForSingleObject(process.raw(), 100_000) };
    let mut code = 0u32;
    // SAFETY: as above.
    unsafe { GetExitCodeProcess(process.raw(), &mut code) };
    crate::util::note(format!("medium run exit code {code}"));
}
