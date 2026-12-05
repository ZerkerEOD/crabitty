//! Shared helpers: where facts are written, handles, tokens and SIDs, and
//! the line protocol with the helper processes a probe starts.

use std::ffi::c_void;
use std::fmt::Display;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, LookupPrivilegeValueW, PSID,
    SE_IMPERSONATE_NAME, TOKEN_ELEVATION, TOKEN_GROUPS, TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES,
    TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenElevationType, TokenGroups,
    TokenImpersonationLevel, TokenIntegrityLevel, TokenPrivileges, TokenUser,
};
use windows_sys::Win32::System::SystemServices::{SE_GROUP_ENABLED, SE_GROUP_USE_FOR_DENY_ONLY};
use windows_sys::Win32::System::Threading::{ExitProcess, GetCurrentProcess, OpenProcessToken};

// ------------------------------------------------------------ output

static SINK: OnceLock<Mutex<Box<dyn Write + Send>>> = OnceLock::new();

/// Sends facts to `path` (appended) instead of standard output. Used by
/// programs started as another account, whose standard output is not ours.
pub fn set_sink(path: &str) {
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = SINK.set(Mutex::new(Box::new(file)));
    }
}

pub fn out(line: &str) {
    let sink = SINK.get_or_init(|| Mutex::new(Box::new(std::io::stdout())));
    let mut sink = sink.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(sink, "{line}");
    let _ = sink.flush();
}

/// One answer: `FACT <name>: <answer>`.
pub fn fact(name: &str, answer: impl Display) {
    out(&format!("FACT {name}: {answer}"));
}

/// A note that explains a fact; never parsed.
pub fn note(text: impl Display) {
    out(&format!("NOTE {text}"));
}

/// Ends this process after `secs`, whatever it is doing: no probe may hang
/// the run.
pub fn watchdog(secs: u64) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(secs));
        eprintln!("watchdog: {secs} s passed, exiting");
        // SAFETY: ends the process; no pointer is passed.
        unsafe { ExitProcess(3) };
    });
}

// ------------------------------------------------------------ handles

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn last_error() -> u32 {
    // SAFETY: reads the calling thread's last-error value.
    unsafe { GetLastError() }
}

/// A handle closed on drop.
pub struct Owned(pub HANDLE);

// SAFETY: a kernel handle is a process-wide value usable from any thread.
unsafe impl Send for Owned {}
// SAFETY: as above; the value is never changed after creation.
unsafe impl Sync for Owned {}

impl Owned {
    pub fn new(h: HANDLE) -> Option<Self> {
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(h))
        }
    }
    pub fn raw(&self) -> HANDLE {
        self.0
    }
    pub fn as_num(&self) -> usize {
        self.0 as usize
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is open and owned by this value alone.
        unsafe { CloseHandle(self.0) };
    }
}

pub fn handle_from_num(n: usize) -> HANDLE {
    n as HANDLE
}

/// A pseudo-random hex string (pipe names, passwords are not made here).
pub fn random_hex(bytes: usize) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut s = String::new();
    let mut i = 0u64;
    while s.len() < bytes * 2 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u32(std::process::id());
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        s.push_str(&format!("{:016x}", h.finish()));
        i += 1;
    }
    s.truncate(bytes * 2);
    s
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
        .collect()
}

/// Bytes shown readably: printable ASCII as is, the rest as `\xNN`.
pub fn printable(bytes: &[u8]) -> String {
    let mut s = String::new();
    for &b in bytes {
        if (0x20..0x7f).contains(&b) && b != b'\\' {
            s.push(b as char);
        } else {
            s.push_str(&format!("\\x{b:02x}"));
        }
    }
    s
}

pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

pub fn count(hay: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() || hay.len() < needle.len() {
        return 0;
    }
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

// ------------------------------------------------------------ SIDs and tokens

pub fn sid_string(sid: PSID) -> String {
    let mut p: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` points at a valid SID; `p` receives a LocalAlloc'd string.
    if unsafe { ConvertSidToStringSidW(sid, &mut p) } == 0 || p.is_null() {
        return format!("(sid error {})", last_error());
    }
    let mut n = 0;
    // SAFETY: `p` is a NUL-terminated UTF-16 string from the call above.
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` units were read above.
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) });
    // SAFETY: the string was allocated with LocalAlloc by the call above.
    unsafe { LocalFree(p as *mut c_void) };
    s
}

/// A SID from its string form, freed on drop.
pub struct Sid(pub PSID);

impl Sid {
    pub fn parse(s: &str) -> Option<Self> {
        let w = wide(s);
        let mut sid: PSID = std::ptr::null_mut();
        // SAFETY: `w` is NUL-terminated; `sid` receives a LocalAlloc'd SID.
        if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut sid) } == 0 || sid.is_null() {
            return None;
        }
        Some(Self(sid))
    }
}

impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSidToSidW with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

/// Reads one token information class into a buffer.
pub fn token_info(token: HANDLE, class: i32) -> Result<Vec<u64>, u32> {
    let mut len = 0u32;
    // SAFETY: a null buffer with a length pointer asks for the size.
    unsafe { GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(last_error());
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8) + 1];
    // SAFETY: the buffer holds at least `len` bytes and is 8-byte aligned.
    if unsafe { GetTokenInformation(token, class, buf.as_mut_ptr().cast(), len, &mut len) } == 0 {
        return Err(last_error());
    }
    Ok(buf)
}

pub fn integrity_name(rid: u32) -> String {
    let name = match rid {
        0 => "untrusted",
        0x1000 => "low",
        0x2000 => "medium",
        0x2100 => "medium-plus",
        0x3000 => "high",
        0x4000 => "system",
        0x5000 => "protected",
        _ => "other",
    };
    format!("{name} (0x{rid:x})")
}

/// What a token says about its holder.
#[derive(Default, Debug)]
pub struct TokenFacts {
    pub user: String,
    pub integrity: String,
    pub admins_enabled: String,
    pub elevated: String,
    pub elevation_type: String,
    pub impersonation_level: String,
    pub se_impersonate: String,
}

pub fn token_facts(token: HANDLE, impersonation: bool) -> TokenFacts {
    let mut f = TokenFacts::default();
    f.user = match token_info(token, TokenUser) {
        // SAFETY: the buffer holds a TOKEN_USER whose SID points into it.
        Ok(buf) => sid_string(unsafe { (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid }),
        Err(e) => format!("error {e}"),
    };
    f.integrity = match token_info(token, TokenIntegrityLevel) {
        Ok(buf) => {
            // SAFETY: the buffer holds a TOKEN_MANDATORY_LABEL whose SID
            // points into it; the last sub-authority is the level.
            unsafe {
                let sid = (*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
                let n = *GetSidSubAuthorityCount(sid);
                if n == 0 {
                    "no sub-authority".into()
                } else {
                    integrity_name(*GetSidSubAuthority(sid, u32::from(n) - 1))
                }
            }
        }
        Err(e) => format!("error {e}"),
    };
    f.admins_enabled = match token_info(token, TokenGroups) {
        Ok(buf) => {
            // SAFETY: the buffer holds a TOKEN_GROUPS with `GroupCount`
            // entries, whose SIDs point into it.
            unsafe {
                let groups = buf.as_ptr() as *const TOKEN_GROUPS;
                let n = (*groups).GroupCount as usize;
                let first = std::ptr::addr_of!((*groups).Groups)
                    as *const windows_sys::Win32::Security::SID_AND_ATTRIBUTES;
                let mut answer = "not a member".to_string();
                for i in 0..n {
                    let g = *first.add(i);
                    if sid_string(g.Sid) == "S-1-5-32-544" {
                        let a = g.Attributes;
                        answer = if a & SE_GROUP_USE_FOR_DENY_ONLY as u32 != 0 {
                            "member, deny-only".into()
                        } else if a & SE_GROUP_ENABLED as u32 != 0 {
                            "yes".into()
                        } else {
                            format!("member, not enabled (attributes 0x{a:x})")
                        };
                    }
                }
                answer
            }
        }
        Err(e) => format!("error {e}"),
    };
    if !impersonation {
        f.elevated = match token_info(token, TokenElevation) {
            // SAFETY: the buffer holds a TOKEN_ELEVATION.
            Ok(buf) => {
                (if unsafe { (*(buf.as_ptr() as *const TOKEN_ELEVATION)).TokenIsElevated } != 0 {
                    "yes"
                } else {
                    "no"
                })
                .into()
            }
            Err(e) => format!("error {e}"),
        };
        f.elevation_type = match token_info(token, TokenElevationType) {
            // SAFETY: the buffer holds a TOKEN_ELEVATION_TYPE (an i32).
            Ok(buf) => match unsafe { *(buf.as_ptr() as *const i32) } {
                1 => "default (no split token)".into(),
                2 => "full (elevated half of a split token)".into(),
                3 => "limited (filtered half of a split token)".into(),
                v => format!("other {v}"),
            },
            Err(e) => format!("error {e}"),
        };
    }
    f.impersonation_level = match token_info(token, TokenImpersonationLevel) {
        // SAFETY: the buffer holds a SECURITY_IMPERSONATION_LEVEL (an i32).
        Ok(buf) => match unsafe { *(buf.as_ptr() as *const i32) } {
            0 => "anonymous".into(),
            1 => "identification".into(),
            2 => "impersonation".into(),
            3 => "delegation".into(),
            v => format!("other {v}"),
        },
        Err(e) => format!("not an impersonation token (error {e})"),
    };
    f.se_impersonate = privilege_state(token, SE_IMPERSONATE_NAME);
    f
}

/// Whether the token holds a privilege, and whether it is enabled.
pub fn privilege_state(token: HANDLE, name: *const u16) -> String {
    let mut luid = windows_sys::Win32::Foundation::LUID::default();
    // SAFETY: `name` is a NUL-terminated constant; `luid` is writable.
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), name, &mut luid) } == 0 {
        return format!("lookup error {}", last_error());
    }
    match token_info(token, TokenPrivileges) {
        Ok(buf) => {
            // SAFETY: the buffer holds a TOKEN_PRIVILEGES with
            // `PrivilegeCount` entries.
            unsafe {
                let p = buf.as_ptr() as *const TOKEN_PRIVILEGES;
                let n = (*p).PrivilegeCount as usize;
                let first = std::ptr::addr_of!((*p).Privileges)
                    as *const windows_sys::Win32::Security::LUID_AND_ATTRIBUTES;
                for i in 0..n {
                    let e = *first.add(i);
                    if e.Luid.LowPart == luid.LowPart && e.Luid.HighPart == luid.HighPart {
                        return if e.Attributes & 2 != 0 {
                            "held, enabled".into()
                        } else {
                            "held, not enabled".into()
                        };
                    }
                }
                "not held".into()
            }
        }
        Err(e) => format!("error {e}"),
    }
}

pub fn own_token() -> Option<Owned> {
    let mut t: HANDLE = std::ptr::null_mut();
    // SAFETY: the current-process pseudo handle; `t` is writable.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t) } == 0 {
        return None;
    }
    Owned::new(t)
}

pub fn own_sid() -> String {
    own_token()
        .map(|t| token_facts(t.raw(), false).user)
        .unwrap_or_else(|| "unknown".into())
}

pub fn print_token(prefix: &str, f: &TokenFacts) {
    fact(&format!("{prefix}.user_sid"), &f.user);
    fact(&format!("{prefix}.integrity"), &f.integrity);
    fact(
        &format!("{prefix}.administrators_enabled"),
        &f.admins_enabled,
    );
    if !f.elevated.is_empty() {
        fact(&format!("{prefix}.elevated"), &f.elevated);
        fact(&format!("{prefix}.elevation_type"), &f.elevation_type);
    }
    fact(
        &format!("{prefix}.impersonation_level"),
        &f.impersonation_level,
    );
    fact(
        &format!("{prefix}.se_impersonate_privilege"),
        &f.se_impersonate,
    );
}

// ------------------------------------------------------------ helper processes

/// A helper process of this program, driven by lines on its standard input;
/// it answers with one line on its standard output per command.
pub struct Peer {
    pub name: String,
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
}

impl Peer {
    pub fn spawn(name: &str, args: &[&str]) -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = Command::new(exe)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("spawn {name}: {e}"))?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stdin = child.stdin.take();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            name: name.into(),
            child,
            stdin,
            rx,
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn send(&mut self, line: &str) -> bool {
        match self.stdin.as_mut() {
            Some(s) => writeln!(s, "{line}").and_then(|()| s.flush()).is_ok(),
            None => false,
        }
    }

    pub fn recv(&self, ms: u64) -> Option<String> {
        self.rx.recv_timeout(Duration::from_millis(ms)).ok()
    }

    /// Sends a command and waits for its answer.
    pub fn call(&mut self, line: &str, ms: u64) -> Option<String> {
        if !self.send(line) {
            return None;
        }
        let answer = self.recv(ms);
        if answer.is_none() {
            eprintln!("{}: no answer to `{line}` within {ms} ms", self.name);
        }
        answer
    }

    /// Closes the helper's standard input (it exits when it sees the end).
    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    pub fn exited_within(&mut self, ms: u64) -> Option<std::process::ExitStatus> {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(ms) {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.kill();
    }
}

/// `key=value` from an answer line.
pub fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}
