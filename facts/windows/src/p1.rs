//! Probe 1: does a pseudoconsole end with the process that created it?
//!
//! A host process H creates the pseudoconsole and starts `cmd.exe` in it (in
//! a job). A second process W holds duplicates of our pipe ends and reads
//! the output. This process holds duplicates of the program's process
//! handle and of its job. Four cases, on anonymous and on named pipes:
//! H is killed; H exits without closing the pseudoconsole; W dies while H
//! keeps its own copies of our ends; W dies after H dropped its copies.

use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::JobObjects::TerminateJobObject;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::util::{Owned, Peer, fact, field, handle_from_num, hex, note};

pub struct Pane {
    pub host: Peer,
    pub process: Owned,
    pub job: Owned,
}

impl Drop for Pane {
    fn drop(&mut self) {
        // SAFETY: a job handle duplicated into this process.
        unsafe { TerminateJobObject(self.job.raw(), 9) };
        self.host.kill();
    }
}

pub fn temp_file(name: &str) -> String {
    std::env::temp_dir()
        .join(format!("facts-{name}-{}.bin", std::process::id()))
        .to_string_lossy()
        .into_owned()
}

/// Starts a host with `command_line` in a pseudoconsole and takes the
/// program's process handle and job.
pub fn start_host(prefix: &str, mode: &str, command_line: &[&str]) -> Result<Pane, String> {
    let mut args = vec!["host", mode];
    args.extend_from_slice(command_line);
    let host = Peer::spawn("host", &args)?;
    let ready = host.recv(20_000).unwrap_or_else(|| "no answer".into());
    if !ready.starts_with("READY") {
        fact(&format!("{prefix}.host_started"), format!("no ({ready})"));
        return Err(ready);
    }
    let mut host = host;
    let answer = host
        .call(&format!("dupproc {}", std::process::id()), 5000)
        .unwrap_or_default();
    let (Some(p), Some(j)) = (field(&answer, "proc"), field(&answer, "job")) else {
        fact(
            &format!("{prefix}.host_duplicated_process_and_job_into_us"),
            format!("no ({answer})"),
        );
        return Err(answer);
    };
    let process = Owned(handle_from_num(p.parse().unwrap_or(0)));
    let job = Owned(handle_from_num(j.parse().unwrap_or(0)));
    Ok(Pane { host, process, job })
}

/// Starts a client and has the host give it our pipe ends.
pub fn attach_client(
    prefix: &str,
    pane: &mut Pane,
    mode: &str,
    name: &str,
) -> Result<Peer, String> {
    let client_mode = if mode == "named" { "ovl" } else { "sync" };
    let file = temp_file(name);
    let mut client = Peer::spawn(name, &["client", client_mode, &file])?;
    let answer = pane
        .host
        .call(&format!("dup {}", client.pid()), 5000)
        .unwrap_or_default();
    let (Some(o), Some(i)) = (field(&answer, "out"), field(&answer, "in")) else {
        fact(
            &format!("{prefix}.host_duplicated_pipe_ends_into_{name}"),
            format!("no ({answer})"),
        );
        return Err(answer);
    };
    client.call(&format!("handles {o} {i}"), 5000);
    client.call("start", 5000);
    Ok(client)
}

/// Types `echo <a>^<b>` and waits for `<a><b>`: the caret keeps the typed
/// line from matching.
pub fn echo_works(client: &mut Peer, a: &str, b: &str) -> String {
    let typed = format!("echo {a}^{b}\r");
    let w = client
        .call(&format!("write {}", hex(typed.as_bytes())), 5000)
        .unwrap_or_default();
    if !w.starts_with("OK") {
        return format!("no (write: {w})");
    }
    let r = client
        .call(
            &format!("wait {} 1 10000", hex(format!("{a}{b}").as_bytes())),
            12_000,
        )
        .unwrap_or_default();
    if r.starts_with("OK found") {
        format!("yes ({})", r.trim_start_matches("OK found "))
    } else {
        format!("no ({r})")
    }
}

/// Waits up to `ms` for the program to end; the answer and the time.
fn wait_end(process: &Owned, ms: u32, since: Instant) -> String {
    // SAFETY: a process handle with SYNCHRONIZE.
    let w = unsafe { WaitForSingleObject(process.raw(), ms) };
    let took = since.elapsed().as_millis();
    match w {
        WAIT_OBJECT_0 => format!("yes, {took} ms after the event"),
        WAIT_TIMEOUT => format!("no, still running {took} ms after the event"),
        other => format!("wait failed ({other}, error {})", crate::util::last_error()),
    }
}

fn alive(process: &Owned) -> bool {
    // SAFETY: a process handle with SYNCHRONIZE.
    unsafe { WaitForSingleObject(process.raw(), 0) == WAIT_TIMEOUT }
}

fn host_goes(mode: &str, how: &str) {
    let prefix = format!("p1.{mode}.host_{how}");
    let Ok(mut pane) = start_host(&prefix, mode, &["cmd.exe", "/d", "/q"]) else {
        return;
    };
    let Ok(mut w) = attach_client(&prefix, &mut pane, mode, "w") else {
        return;
    };
    fact(
        &format!("{prefix}.echo_before"),
        echo_works(&mut w, "ab", "cd"),
    );
    w.send("waiteof 10000");
    let t0 = Instant::now();
    if how == "killed" {
        pane.host.kill();
    } else {
        pane.host.call("exit", 5000);
        let _ = pane.host.exited_within(5000);
    }
    fact(
        &format!("{prefix}.program_ended"),
        wait_end(&pane.process, 10_000, t0),
    );
    let eof = w.recv(12_000).unwrap_or_else(|| "no answer".into());
    fact(
        &format!("{prefix}.w_reads_end_of_output"),
        if eof.starts_with("OK eof") {
            format!(
                "yes, {} ms after the event",
                field(&eof, "ms").unwrap_or("?")
            )
        } else {
            format!("no within 10000 ms ({eof})")
        },
    );
    w.kill();
}

fn client_dies(mode: &str, host_keeps: bool) {
    let prefix = format!(
        "p1.{mode}.w_dies_{}",
        if host_keeps {
            "host_keeps_copies"
        } else {
            "host_dropped_copies"
        }
    );
    let Ok(mut pane) = start_host(&prefix, mode, &["cmd.exe", "/d", "/q"]) else {
        return;
    };
    let Ok(mut w) = attach_client(&prefix, &mut pane, mode, "w") else {
        return;
    };
    fact(
        &format!("{prefix}.echo_before"),
        echo_works(&mut w, "ab", "cd"),
    );
    if !host_keeps {
        let d = pane.host.call("drop", 5000).unwrap_or_default();
        note(format!("{prefix}: host drop answered {d}"));
    }
    let t0 = Instant::now();
    w.kill();
    if host_keeps {
        std::thread::sleep(Duration::from_secs(3));
        fact(
            &format!("{prefix}.program_alive_3s_later"),
            if alive(&pane.process) { "yes" } else { "no" },
        );
        match attach_client(&prefix, &mut pane, mode, "w2") {
            Ok(mut w2) => {
                fact(
                    &format!("{prefix}.new_client_echo_after"),
                    echo_works(&mut w2, "ef", "gh"),
                );
                w2.kill();
            }
            Err(e) => fact(
                &format!("{prefix}.new_client_echo_after"),
                format!("no ({e})"),
            ),
        }
    } else {
        fact(
            &format!("{prefix}.program_ended"),
            wait_end(&pane.process, 10_000, t0),
        );
    }
}

pub fn run() {
    crate::util::watchdog(220);
    for mode in ["anon", "named"] {
        host_goes(mode, "killed");
        host_goes(mode, "exits_without_close");
        client_dies(mode, true);
        client_dies(mode, false);
    }
}
