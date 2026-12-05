//! `facts host <anon|named> <command line>`: the process that creates the
//! pseudoconsole and keeps it. It answers commands on standard input, one
//! line each:
//!
//! - `dup <pid>`: duplicates our two pipe ends into process `pid`
//!   (`OK out=<h> in=<h>`).
//! - `dupproc <pid>`: duplicates the program's process handle and its job
//!   into `pid` (`OK proc=<h> job=<h>`).
//! - `drop`: closes this process's own copies of our pipe ends.
//! - `resize <cols> <rows>`, `close` (ClosePseudoConsole on a thread),
//!   `exit` (ends this process without closing the pseudoconsole).
//!
//! The end of standard input also ends the process without closing.

use std::io::BufRead;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::SystemServices::{JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE};
use windows_sys::Win32::System::Threading::{
    ExitProcess, GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

use crate::pc;
use crate::util::{Owned, last_error, watchdog};

/// Duplicates `source` (ours) into `target`; `access` 0 means the same access.
pub fn dup_into(target: HANDLE, source: HANDLE, access: u32) -> Result<usize, u32> {
    let mut out: HANDLE = std::ptr::null_mut();
    let options = if access == 0 {
        DUPLICATE_SAME_ACCESS
    } else {
        0
    };
    // SAFETY: `target` is a process handle with PROCESS_DUP_HANDLE; `source`
    // is open in this process; `out` is writable.
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            source,
            target,
            &mut out,
            access,
            0,
            options,
        )
    };
    if ok == 0 {
        Err(last_error())
    } else {
        Ok(out as usize)
    }
}

pub fn open_for_dup(pid: u32) -> Result<Owned, u32> {
    // SAFETY: plain call; the handle is checked.
    Owned::new(unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) }).ok_or_else(last_error)
}

pub fn run(args: &[String]) {
    watchdog(240);
    let named = args.first().map(String::as_str) == Some("named");
    let command_line = args.get(1..).map(|a| a.join(" ")).unwrap_or_default();
    let pipes = if named {
        pc::named_pipes()
    } else {
        pc::anonymous_pipes()
    };
    let pipes = match pipes {
        Ok(p) => p,
        Err(e) => {
            println!("FAIL pipes {}", e.replace(' ', "_"));
            return;
        }
    };
    let hpc = match pc::create_pc(&pipes, 120, 30) {
        Ok(h) => h,
        Err(e) => {
            println!("FAIL pseudoconsole {}", e.replace(' ', "_"));
            return;
        }
    };
    let started = match pc::start(&command_line, Some(hpc), 0) {
        Ok(s) => s,
        Err(e) => {
            println!("FAIL start {}", e.replace(' ', "_"));
            return;
        }
    };
    // The pseudoconsole keeps its own duplicates of its ends.
    let pc::Pipes {
        our_out,
        our_in,
        pc_in,
        pc_out,
        ..
    } = pipes;
    drop(pc_in);
    drop(pc_out);
    let ours: Mutex<Option<(Owned, Owned)>> = Mutex::new(Some((our_out, our_in)));
    let hpc_slot: Mutex<Option<isize>> = Mutex::new(Some(hpc));
    println!("READY pid={}", started.pid);

    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["dup", pid] => {
                let Ok(pid) = pid.parse::<u32>() else {
                    println!("ERR bad-pid");
                    continue;
                };
                let target = match open_for_dup(pid) {
                    Ok(t) => t,
                    Err(e) => {
                        println!("ERR open={e}");
                        continue;
                    }
                };
                let guard = ours.lock().unwrap_or_else(|e| e.into_inner());
                let Some((out, inp)) = guard.as_ref() else {
                    println!("ERR dropped");
                    continue;
                };
                match (
                    dup_into(target.raw(), out.raw(), 0),
                    dup_into(target.raw(), inp.raw(), 0),
                ) {
                    (Ok(o), Ok(i)) => println!("OK out={o} in={i}"),
                    (o, i) => println!("ERR dup out={o:?} in={i:?}"),
                }
            }
            ["dupproc", pid] => {
                let Ok(pid) = pid.parse::<u32>() else {
                    println!("ERR bad-pid");
                    continue;
                };
                let target = match open_for_dup(pid) {
                    Ok(t) => t,
                    Err(e) => {
                        println!("ERR open={e}");
                        continue;
                    }
                };
                let p = dup_into(
                    target.raw(),
                    started.process.raw(),
                    SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
                );
                let j = dup_into(
                    target.raw(),
                    started.job.raw(),
                    JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE,
                );
                match (p, j) {
                    (Ok(p), Ok(j)) => println!("OK proc={p} job={j}"),
                    (p, j) => println!("ERR proc={p:?} job={j:?}"),
                }
            }
            ["drop"] => {
                *ours.lock().unwrap_or_else(|e| e.into_inner()) = None;
                println!("OK");
            }
            ["resize", c, r] => {
                let (Ok(c), Ok(r)) = (c.parse::<i16>(), r.parse::<i16>()) else {
                    println!("ERR bad-size");
                    continue;
                };
                match *hpc_slot.lock().unwrap_or_else(|e| e.into_inner()) {
                    Some(h) => println!("OK hr=0x{:08x}", pc::resize_pc(h, c, r) as u32),
                    None => println!("ERR closed"),
                }
            }
            ["close"] => {
                if let Some(h) = hpc_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    std::thread::spawn(move || pc::close_pc(h));
                }
                println!("OK");
            }
            ["exit"] => {
                println!("OK");
                // SAFETY: ends this process without closing the
                // pseudoconsole: the case being measured.
                unsafe { ExitProcess(0) };
            }
            _ => println!("ERR unknown"),
        }
    }
    // Standard input ended: leave without closing anything ourselves.
    // SAFETY: as for `exit`.
    unsafe { ExitProcess(0) };
}
