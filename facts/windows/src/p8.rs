//! Probe 8: keys typed before a program reads them. A pseudoconsole of this
//! process runs (a) PowerShell that sleeps, turns echo off and reads with
//! `ReadConsoleW`, (b) `Read-Host -AsSecureString`, (c) cmd.exe that pings,
//! prints READ-NOW and reads with `set /p`. Text is written to the input
//! while the program is not reading; the output shows whether and where the
//! console echoed it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::JobObjects::TerminateJobObject;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::pc;
use crate::util::{count, fact, find, handle_from_num, hex, note, printable};

const SECRET: &str = "Zq7mWx3kPv9Lt";

fn encoded(script: &str) -> String {
    // -EncodedCommand takes base64 of UTF-16LE.
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    s
}

const READ_CONSOLE_SCRIPT: &str = r#"
$sig = @'
[DllImport("kernel32.dll")] public static extern IntPtr GetStdHandle(int n);
[DllImport("kernel32.dll")] public static extern bool SetConsoleMode(IntPtr h, uint m);
[DllImport("kernel32.dll")] public static extern bool GetConsoleMode(IntPtr h, out uint m);
[DllImport("kernel32.dll", CharSet = CharSet.Unicode)] public static extern bool ReadConsoleW(IntPtr h, System.Text.StringBuilder b, uint n, out uint r, IntPtr c);
'@
Add-Type -MemberDefinition $sig -Name K -Namespace FactsProbe
$h = [FactsProbe.K]::GetStdHandle(-10)
$m0 = 0
$null = [FactsProbe.K]::GetConsoleMode($h, [ref]$m0)
[Console]::Out.Write("SLEEP" + "ING`r`n")
Start-Sleep -Seconds 2
$ok = [FactsProbe.K]::SetConsoleMode($h, 3)
$m1 = 0
$null = [FactsProbe.K]::GetConsoleMode($h, [ref]$m1)
$sb = New-Object System.Text.StringBuilder 256
$r = 0
$ok2 = [FactsProbe.K]::ReadConsoleW($h, $sb, 256, [ref]$r, [IntPtr]::Zero)
[Console]::Out.Write("MODES=" + $m0 + "/" + $m1 + " SETMODE=" + $ok + " READ=" + $ok2 + " READLEN=" + $r + "`r`n")
[Console]::Out.Write("ALL-" + "DONE`r`n")
"#;

const READ_HOST_SCRIPT: &str = r#"
[Console]::Out.Write("SLEEP" + "ING`r`n")
Start-Sleep -Seconds 2
$s = Read-Host -AsSecureString -Prompt 'PW'
[Console]::Out.Write("SECLEN=" + $s.Length + "`r`n")
[Console]::Out.Write("ALL-" + "DONE`r`n")
"#;

struct Run {
    out: Arc<Mutex<Vec<u8>>>,
    input: pc::Pipes,
    hpc: isize,
    started: pc::Started,
    t0: Instant,
}

fn launch(command_line: &str) -> Result<Run, String> {
    let pipes = pc::anonymous_pipes()?;
    let hpc = pc::create_pc(&pipes, 120, 30)?;
    // The reader runs before the program starts: the pseudoconsole writes
    // its first output (the title holds the whole command line) while the
    // program is being created, and a full pipe would stall both.
    let out = Arc::new(Mutex::new(Vec::new()));
    let reader_out = Arc::clone(&out);
    let h = pipes.our_out.as_num();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let mut n = 0u32;
            // SAFETY: our synchronous read end stays open while the run
            // lives; the reader ends at end of output.
            if unsafe {
                ReadFile(
                    handle_from_num(h),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut n,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                break;
            }
            reader_out
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(&buf[..n as usize]);
        }
    });
    let started = pc::start(command_line, Some(hpc), 0)?;
    Ok(Run {
        out,
        input: pipes,
        hpc,
        started,
        t0: Instant::now(),
    })
}

impl Run {
    fn bytes(&self) -> Vec<u8> {
        self.out.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn wait_for(&self, needle: &[u8], ms: u64) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(ms) {
            if find(&self.bytes(), needle).is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
    fn type_text(&self, text: &str) {
        let mut n = 0u32;
        // SAFETY: our synchronous write end; the bytes are readable.
        unsafe {
            WriteFile(
                self.input.our_in.raw(),
                text.as_ptr(),
                text.len() as u32,
                &mut n,
                std::ptr::null_mut(),
            )
        };
    }
    fn finish(self, ms: u32) -> Vec<u8> {
        // SAFETY: our handle to the program.
        let ended = unsafe { WaitForSingleObject(self.started.process.raw(), ms) } == WAIT_OBJECT_0;
        if !ended {
            note("program still running at the end; its job is ended");
        }
        std::thread::sleep(Duration::from_millis(300));
        let bytes = self.bytes();
        // SAFETY: the program's job, ours.
        unsafe { TerminateJobObject(self.started.job.raw(), 9) };
        let hpc = self.hpc;
        std::thread::spawn(move || pc::close_pc(hpc));
        std::thread::sleep(Duration::from_millis(200));
        bytes
    }
}

fn window(bytes: &[u8], at: usize, before: usize, after: usize) -> (String, String) {
    let from = at.saturating_sub(before);
    let to = (at + after).min(bytes.len());
    (hex(&bytes[from..to]), printable(&bytes[from..to]))
}

fn powershell_case(tag: &str, script: &str) {
    let prefix = format!("p8.{tag}");
    let cmd = format!(
        "powershell.exe -NoLogo -NoProfile -EncodedCommand {}",
        encoded(script)
    );
    let run = match launch(&cmd) {
        Ok(r) => r,
        Err(e) => {
            fact(
                &format!("{prefix}.typed_ahead_text_shown"),
                format!("no answer ({e})"),
            );
            return;
        }
    };
    if !run.wait_for(b"SLEEPING", 60_000) {
        fact(
            &format!("{prefix}.typed_ahead_text_shown"),
            "no answer (the script never reached its sleep)",
        );
        note(format!("{prefix} output: {}", printable(&run.bytes())));
        let _ = run.finish(1000);
        return;
    }
    std::thread::sleep(Duration::from_millis(300));
    let typed_at = run.t0.elapsed().as_millis();
    run.type_text(&format!("{SECRET}\r"));
    let done = run.wait_for(b"ALL-DONE", 30_000);
    let bytes = run.finish(5000);
    note(format!("{prefix}: typed at {typed_at} ms; finished={done}"));
    let shown = count(&bytes, SECRET.as_bytes());
    fact(
        &format!("{prefix}.typed_ahead_text_shown"),
        if shown == 0 {
            "no".to_string()
        } else {
            format!("yes ({shown} times)")
        },
    );
    if let Some(at) = find(&bytes, b"MODES=") {
        let end = bytes[at..]
            .iter()
            .position(|&b| b == b'\r')
            .map_or(bytes.len(), |p| at + p);
        fact(
            &format!("{prefix}.script_report"),
            printable(&bytes[at..end]),
        );
    }
    if let Some(at) = find(&bytes, b"SECLEN=") {
        let end = bytes[at..]
            .iter()
            .position(|&b| b == b'\r')
            .map_or(bytes.len(), |p| at + p);
        fact(
            &format!("{prefix}.script_report"),
            printable(&bytes[at..end]),
        );
        fact(
            &format!("{prefix}.asterisks_in_output"),
            count(&bytes, b"*"),
        );
    }
    let start = find(&bytes, b"SLEEPING").unwrap_or(0);
    let (h, p) = window(&bytes, start, 0, 600);
    fact(&format!("{prefix}.output_after_sleeping_hex"), h);
    fact(&format!("{prefix}.output_after_sleeping_text"), p);
}

fn cmd_case() {
    let prefix = "p8.c";
    let typed = "typedahead42";
    let run = match launch("cmd.exe /d /c \"ping -n 3 127.0.0.1 >nul & echo READ-NOW & set /p x=\"")
    {
        Ok(r) => r,
        Err(e) => {
            fact(&format!("{prefix}.order"), format!("no answer ({e})"));
            return;
        }
    };
    std::thread::sleep(Duration::from_millis(800));
    let readnow_before_typing = find(&run.bytes(), b"READ-NOW").is_some();
    run.type_text(&format!("{typed}\r"));
    let typed_at = run.t0.elapsed().as_millis();
    let bytes = run.finish(15_000);
    fact(
        &format!("{prefix}.read_now_already_printed_when_typed"),
        if readnow_before_typing {
            "yes (typing was too late; no answer)"
        } else {
            "no"
        },
    );
    note(format!("{prefix}: typed at {typed_at} ms"));
    let t = find(&bytes, typed.as_bytes());
    let r = find(&bytes, b"READ-NOW");
    fact(
        &format!("{prefix}.typed_text_first_at_byte"),
        format!("{t:?}"),
    );
    fact(&format!("{prefix}.read_now_at_byte"), format!("{r:?}"));
    fact(
        &format!("{prefix}.order"),
        match (t, r) {
            (Some(t), Some(r)) if t > r => "typed text first appears after READ-NOW".to_string(),
            (Some(_), Some(_)) => "typed text first appears before READ-NOW".to_string(),
            (None, Some(_)) => "typed text never appears".to_string(),
            _ => "no answer (READ-NOW not in the output)".to_string(),
        },
    );
    let at = t.or(r).unwrap_or(0);
    let (h, p) = window(&bytes, at, 120, 120);
    fact(&format!("{prefix}.bytes_around_hex"), h);
    fact(&format!("{prefix}.bytes_around_text"), p);
}

pub fn run() {
    crate::util::watchdog(200);
    powershell_case("a", READ_CONSOLE_SCRIPT);
    powershell_case("b", READ_HOST_SCRIPT);
    cmd_case();
}
