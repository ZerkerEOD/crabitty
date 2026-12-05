//! `facts client <sync|ovl> <file>`: a process that uses pipe ends another
//! process duplicated into it. Commands on standard input, one answer line
//! each:
//!
//! - `handles <out> <in>`: the handle values to use (nothing is read yet).
//! - `start`: starts reading the output end into memory and `<file>`.
//! - `write <hex>`: writes bytes to the input end.
//! - `wait <hex> <count> <ms>`: waits until the output read so far holds the
//!   bytes at least `count` times.
//! - `waiteof <ms>`: waits for the end of the output (`OK eof ms=<n>`).
//! - `stop`: stops reading; a pending overlapped read is cancelled with
//!   `CancelIoEx` and its result reported.
//! - `total`, `termjob <h>`, `waitproc <h> <ms>`, `quit`.

use std::fs::File;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, HANDLE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::JobObjects::TerminateJobObject;
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

use crate::util::{Owned, count, handle_from_num, hex, last_error, unhex, watchdog};

#[derive(Default)]
struct Shared {
    buf: Vec<u8>,
    eof: Option<Instant>,
    end: Option<String>,
    cancel: Option<String>,
}

fn reader(h: usize, overlapped: bool, stop: usize, shared: Arc<Mutex<Shared>>, mut file: File) {
    let h = handle_from_num(h);
    let stop = handle_from_num(stop);
    let mut buf = vec![0u8; 64 * 1024];
    // SAFETY: a manual-reset event with default security.
    let ev = Owned::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) });
    let push = |bytes: &[u8], file: &mut File| {
        let _ = file.write_all(bytes);
        let _ = file.flush();
        shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .buf
            .extend_from_slice(bytes);
    };
    let end = |why: String| {
        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
        s.eof = Some(Instant::now());
        s.end = Some(why);
    };
    loop {
        let mut n = 0u32;
        if !overlapped {
            // SAFETY: `h` is a synchronous pipe end of this process; the
            // buffer is writable for its length.
            let ok = unsafe {
                ReadFile(
                    h,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut n,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let e = last_error();
                end(if e == ERROR_BROKEN_PIPE {
                    "eof".into()
                } else {
                    format!("error {e}")
                });
                return;
            }
            push(&buf[..n as usize], &mut file);
            continue;
        }
        let Some(ev) = ev.as_ref() else {
            end("no event".into());
            return;
        };
        let mut ov = OVERLAPPED {
            hEvent: ev.raw(),
            ..Default::default()
        };
        // SAFETY: `h` is an overlapped pipe end; `ov` and `buf` stay alive
        // and unmoved until the operation has completed or been cancelled
        // and its result collected below.
        let ok = unsafe { ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, &mut n, &mut ov) };
        if ok == 0 {
            let e = last_error();
            if e != ERROR_IO_PENDING {
                end(if e == ERROR_BROKEN_PIPE {
                    "eof".into()
                } else {
                    format!("error {e}")
                });
                return;
            }
            let handles: [HANDLE; 2] = [ev.raw(), stop];
            // SAFETY: two open handles.
            let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if w == WAIT_OBJECT_0 + 1 {
                // SAFETY: cancels this read only; `ov` is still alive.
                let cancelled = unsafe { CancelIoEx(h, &ov) };
                let cancel_err = if cancelled == 0 { last_error() } else { 0 };
                let mut m = 0u32;
                // SAFETY: waits for the read to finish either way.
                let done = unsafe { GetOverlappedResult(h, &ov, &mut m, 1) };
                let desc = if done != 0 {
                    push(&buf[..m as usize], &mut file);
                    format!("read-completed-with-bytes={m}")
                } else {
                    let e = last_error();
                    if e == ERROR_OPERATION_ABORTED {
                        format!("read-aborted-bytes={m}")
                    } else {
                        format!("read-error={e}-bytes={m}")
                    }
                };
                let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                s.cancel = Some(format!("{desc} canceliox_error={cancel_err}"));
                return;
            }
            // SAFETY: the read completed; collect its count.
            if unsafe { GetOverlappedResult(h, &ov, &mut n, 0) } == 0 {
                let e = last_error();
                end(if e == ERROR_BROKEN_PIPE {
                    "eof".into()
                } else {
                    format!("error {e}")
                });
                return;
            }
        }
        push(&buf[..n as usize], &mut file);
        // A stop that came while no read was pending.
        // SAFETY: an open event.
        if unsafe { WaitForSingleObject(stop, 0) } == WAIT_OBJECT_0 {
            shared.lock().unwrap_or_else(|e| e.into_inner()).cancel =
                Some("no-read-pending".into());
            return;
        }
    }
}

fn write_all(h: HANDLE, overlapped: bool, bytes: &[u8]) -> Result<u32, u32> {
    let mut n = 0u32;
    if !overlapped {
        // SAFETY: a synchronous pipe end; the bytes are readable.
        return if unsafe {
            WriteFile(
                h,
                bytes.as_ptr(),
                bytes.len() as u32,
                &mut n,
                std::ptr::null_mut(),
            )
        } == 0
        {
            Err(last_error())
        } else {
            Ok(n)
        };
    }
    // SAFETY: a manual-reset event with default security.
    let ev = Owned::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) })
        .ok_or(0u32)?;
    let mut ov = OVERLAPPED {
        hEvent: ev.raw(),
        ..Default::default()
    };
    // SAFETY: `ov` and `bytes` outlive the operation (waited for below).
    if unsafe { WriteFile(h, bytes.as_ptr(), bytes.len() as u32, &mut n, &mut ov) } == 0 {
        let e = last_error();
        if e != ERROR_IO_PENDING {
            return Err(e);
        }
    }
    // SAFETY: waits for this write.
    if unsafe { GetOverlappedResult(h, &ov, &mut n, 1) } == 0 {
        return Err(last_error());
    }
    Ok(n)
}

pub fn run(args: &[String]) {
    watchdog(240);
    let overlapped = args.first().map(String::as_str) == Some("ovl");
    let path = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "client-output.bin".into());
    let shared = Arc::new(Mutex::new(Shared::default()));
    // SAFETY: a manual-reset event with default security.
    let stop = Owned::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) });
    let mut handles: Option<(usize, usize)> = None;
    let mut reader_thread: Option<std::thread::JoinHandle<()>> = None;

    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["handles", o, i] => {
                handles = o.parse().ok().zip(i.parse().ok());
                println!("{}", if handles.is_some() { "OK" } else { "ERR bad" });
            }
            ["start"] => {
                let (Some((out, _)), Some(stop)) = (handles, stop.as_ref()) else {
                    println!("ERR no-handles");
                    continue;
                };
                let file = match File::create(&path) {
                    Ok(f) => f,
                    Err(e) => {
                        println!("ERR file {e}");
                        continue;
                    }
                };
                let sh = Arc::clone(&shared);
                let stop = stop.as_num();
                reader_thread = Some(std::thread::spawn(move || {
                    reader(out, overlapped, stop, sh, file)
                }));
                println!("OK");
            }
            ["write", data] => {
                let Some((_, inp)) = handles else {
                    println!("ERR no-handles");
                    continue;
                };
                match write_all(handle_from_num(inp), overlapped, &unhex(data)) {
                    Ok(n) => println!("OK n={n}"),
                    Err(e) => println!("ERR write={e}"),
                }
            }
            ["wait", needle, times, ms] => {
                let needle = unhex(needle);
                let times: usize = times.parse().unwrap_or(1);
                let ms: u64 = ms.parse().unwrap_or(5000);
                let start = Instant::now();
                let mut found = false;
                while start.elapsed() < Duration::from_millis(ms) {
                    if count(
                        &shared.lock().unwrap_or_else(|e| e.into_inner()).buf,
                        &needle,
                    ) >= times
                    {
                        found = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                println!(
                    "{} ms={}",
                    if found { "OK found" } else { "ERR timeout" },
                    start.elapsed().as_millis()
                );
            }
            ["waiteof", ms] => {
                let ms: u64 = ms.parse().unwrap_or(5000);
                let start = Instant::now();
                let mut answer = None;
                while start.elapsed() < Duration::from_millis(ms) {
                    let s = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(at) = s.eof {
                        let since = at.saturating_duration_since(start).as_millis();
                        answer = Some(format!(
                            "OK eof ms={since} how={}",
                            s.end.clone().unwrap_or_default().replace(' ', "_")
                        ));
                        break;
                    }
                    drop(s);
                    std::thread::sleep(Duration::from_millis(5));
                }
                println!("{}", answer.unwrap_or_else(|| format!("ERR noeof ms={ms}")));
            }
            ["stop"] => {
                if let Some(stop) = stop.as_ref() {
                    // SAFETY: an open event of this process.
                    unsafe { SetEvent(stop.raw()) };
                }
                if let Some(t) = reader_thread.take() {
                    let _ = t.join();
                }
                let s = shared.lock().unwrap_or_else(|e| e.into_inner());
                println!(
                    "OK stopped total={} cancel={} end={}",
                    s.buf.len(),
                    s.cancel.clone().unwrap_or_else(|| "none".into()),
                    s.end
                        .clone()
                        .unwrap_or_else(|| "none".into())
                        .replace(' ', "_")
                );
            }
            ["total"] => println!(
                "OK total={}",
                shared.lock().unwrap_or_else(|e| e.into_inner()).buf.len()
            ),
            ["tail", n] => {
                let n: usize = n.parse().unwrap_or(200);
                let s = shared.lock().unwrap_or_else(|e| e.into_inner());
                let from = s.buf.len().saturating_sub(n);
                println!("OK tail={}", hex(&s.buf[from..]));
            }
            ["termjob", h] => {
                let h: usize = h.parse().unwrap_or(0);
                // SAFETY: a job handle duplicated into this process.
                let ok = unsafe { TerminateJobObject(handle_from_num(h), 7) };
                println!(
                    "{}",
                    if ok != 0 {
                        "OK".to_string()
                    } else {
                        format!("ERR {}", last_error())
                    }
                );
            }
            ["waitproc", h, ms] => {
                let h: usize = h.parse().unwrap_or(0);
                let ms: u32 = ms.parse().unwrap_or(5000);
                let start = Instant::now();
                // SAFETY: a process handle duplicated into this process.
                let w = unsafe { WaitForSingleObject(handle_from_num(h), ms) };
                let took = start.elapsed().as_millis();
                if w == WAIT_OBJECT_0 {
                    println!("OK signalled ms={took}");
                } else if w == WAIT_TIMEOUT {
                    println!("ERR timeout ms={took}");
                } else {
                    println!("ERR wait={} ms={took}", last_error());
                }
            }
            ["quit"] => break,
            _ => println!("ERR unknown"),
        }
    }
}
