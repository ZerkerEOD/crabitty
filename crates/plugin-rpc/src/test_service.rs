//! A small native service plugin for the host's tests (end to end through
//! the real supervisor, launcher and sandbox). Never shipped: compiled only
//! with the `test-service` feature, run as the `plugin-rpc-test-service`
//! binary (Linux tests) or from a test executable that calls [`main`]
//! (the Windows tests, whose CI builds no workspace binaries).
//!
//! - Run with `probe <what> [arg]` it performs one probe directly and
//!   prints the outcome: the unsandboxed control of the sandbox tests.
//! - Started by the host it speaks the protocol. `guest.run-action` runs a
//!   probe or a brokered call; the outcome comes back as the action's error
//!   string (`ok:<data>`, `err:<io error kind>`, `wit:<error>`), because
//!   `run-action` has no other way to return data.
//! - `guest.run-action("call", "<name>\u{1f}<hex of the encoded
//!   arguments>")` (or `|` as the separator) makes any host call and reports `ok:<hex of the
//!   response payload>` (the host's tests encode and decode with the WIT
//!   types); `on-events`, `on-timer`, `on-ui` and `links.on-uri` are
//!   answered and reported with a `log.write` line (`on-events <hex>`,
//!   `on-timer <id>`, `on-ui <hex>`, `on-uri <uri>`); `save-state` returns
//!   `saved`.
//! - `channels-guest.on-channel` is answered as a plugin built before the
//!   admin flag of mobile spec 18.3 answers it: `opened`, `data` and
//!   `closed` are reported with a `log.write` line (`on-channel opened
//!   <chan> <role>`, `on-channel data <chan> <hex>`, `on-channel closed
//!   <chan>`) and data is echoed back with `channels.send`; it does not
//!   export `channels2-guest.on-channel-peer` (answered `failed`, as every
//!   unknown function), which is what the compatibility tests rely on.
//! - `views-guest` (API 1.3) is answered from its arguments, so a test can
//!   tell the answers apart: `search` gives one hit titled with the query,
//!   `timeline` one block of stored output, `details` one field and one
//!   action, `on-view-action` the error `no action <id>`, and
//!   `on-view-closed` is reported with a `log.write` line
//!   (`on-view-closed <view>`). The view `unanswered` answers `failed`, as
//!   a plugin without the export does.
//! - Its file name selects a misbehaviour for the handshake tests: a name
//!   containing `silent` never answers the hello, `bad-nonce` answers with
//!   another nonce, `old-protocol` with protocol 9, `garbage` sends bytes
//!   that are no frame.

#![allow(unsafe_code)]

use std::io::{Read, Write};
use std::process::ExitCode;

use crate::api::{
    self, ActivateArgs, Command, FsOpenResult, FsReplaceResult, FsStatResult, GuestResult,
    OpenMode, ProcessRunResult, RunActionArgs, names,
};
use crate::call::Response;
use crate::client::{Incoming, PluginConn, control_frame};
use crate::conn::ConnError;
use crate::value::{Bytes, Value};
use crate::{Control, PROTOCOL_VERSION};

fn kind(e: &std::io::Error) -> String {
    format!("err:{:?}", e.kind())
}

/// One probe of the sandbox: what an escaping plugin would try.
fn probe(what: &str, arg: &str) -> String {
    match what {
        "read" => match std::fs::read(arg) {
            Ok(b) => format!("ok:{}", String::from_utf8_lossy(&b)),
            Err(e) => kind(&e),
        },
        "write" => match std::fs::write(arg, b"planted") {
            Ok(()) => "ok".into(),
            Err(e) => kind(&e),
        },
        "list" => match std::fs::read_dir(arg) {
            Ok(_) => "ok".into(),
            Err(e) => kind(&e),
        },
        "tcp" => match std::net::TcpStream::connect(("127.0.0.1", 1)) {
            Ok(_) => "ok".into(),
            Err(e) => kind(&e),
        },
        #[cfg(unix)]
        "unix" => match std::os::unix::net::UnixStream::connect(arg) {
            Ok(_) => "ok".into(),
            Err(e) => kind(&e),
        },
        #[cfg(target_os = "linux")]
        "ptrace" => {
            // SAFETY: PTRACE_TRACEME takes no pointers; it only marks this
            // process as traced by its parent, which never attaches.
            let r = unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) };
            if r == 0 {
                "ok".into()
            } else {
                kind(&std::io::Error::last_os_error())
            }
        }
        // Signals the process that started it (the host; on Linux and macOS
        // the launcher became the plugin, so the parent is the host).
        #[cfg(unix)]
        "signal-parent" => {
            // SAFETY: integers only; SIGCONT does nothing to a running
            // process, so a box that lets it through harms no one.
            let r = unsafe { libc::kill(libc::getppid(), libc::SIGCONT) };
            if r == 0 {
                "ok".into()
            } else {
                kind(&std::io::Error::last_os_error())
            }
        }
        // Signals its own process group, by `kill(0, …)` and `killpg`, with
        // SIGTERM ignored in itself: whatever else is in its group (the
        // macOS parent watcher, if it were) would get it.
        #[cfg(unix)]
        "signal-group" => {
            // SAFETY: integers only; ignoring SIGTERM in this process.
            unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
            // SAFETY: integers only.
            let zero = unsafe { libc::kill(0, libc::SIGTERM) };
            let zero = if zero == 0 {
                "sent".to_owned()
            } else {
                kind(&std::io::Error::last_os_error())
            };
            // SAFETY: integers only.
            let group = unsafe { libc::killpg(libc::getpgrp(), libc::SIGTERM) };
            let group = if group == 0 {
                "sent".to_owned()
            } else {
                kind(&std::io::Error::last_os_error())
            };
            format!("ok:kill0 {zero} killpg {group}")
        }
        // Signals the process `arg` with SIGTERM, then SIGKILL.
        #[cfg(unix)]
        "signal-pid" => {
            let Ok(pid) = arg.parse::<i32>() else {
                return "err:bad process id".into();
            };
            let mut out = Vec::new();
            for sig in [libc::SIGTERM, libc::SIGKILL] {
                // SAFETY: integers only.
                let r = unsafe { libc::kill(pid, sig) };
                out.push(if r == 0 {
                    "sent".to_owned()
                } else {
                    kind(&std::io::Error::last_os_error())
                });
            }
            out.join(" ")
        }
        // Learns which other processes run: Linux through `/proc`, macOS
        // through the kernel's process list.
        #[cfg(target_os = "linux")]
        "processes" => match std::fs::read_dir("/proc") {
            Ok(_) => "ok".into(),
            Err(e) => kind(&e),
        },
        #[cfg(target_os = "macos")]
        "processes" => {
            let mut pids = vec![0i32; 4096];
            // SAFETY: the buffer is 4096 `i32`, its size in bytes is
            // passed, and it outlives the call.
            let n = unsafe {
                libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as libc::c_int)
            };
            if n > 1 {
                format!("ok:{n}")
            } else {
                kind(&std::io::Error::last_os_error())
            }
        }
        // Reads the command line and environment of the host process.
        #[cfg(target_os = "linux")]
        "parent-environment" => {
            // SAFETY: no arguments.
            let ppid = unsafe { libc::getppid() };
            match std::fs::read(format!("/proc/{ppid}/environ")) {
                Ok(_) => "ok".into(),
                Err(e) => kind(&e),
            }
        }
        #[cfg(target_os = "macos")]
        "parent-environment" => {
            // SAFETY: no arguments.
            let ppid = unsafe { libc::getppid() };
            let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, ppid];
            let mut buf = vec![0u8; 256 * 1024];
            let mut len = buf.len();
            // SAFETY: `mib` holds three integers, `buf` is `len` bytes and
            // outlives the call, which writes at most `len` bytes and
            // stores the length it wrote; nothing is set.
            let r = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    3,
                    buf.as_mut_ptr().cast(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if r == 0 {
                "ok".into()
            } else {
                kind(&std::io::Error::last_os_error())
            }
        }
        // Whether any open descriptor is the file at `arg` (one the host
        // held open without close-on-exec when it started the plugin).
        #[cfg(unix)]
        "held" => {
            use std::os::unix::fs::MetadataExt;
            let Ok(m) = std::fs::metadata(arg) else {
                return "err:no such file".into();
            };
            let mut held = Vec::new();
            for fd in 0..256 {
                // SAFETY: `stat` is plain data; all zeroes is a valid value.
                let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
                // SAFETY: `fstat` on a number that may not be open fails
                // with EBADF; it writes only into `st`, owned by this frame.
                let found = unsafe { libc::fstat(fd, &mut st) } == 0;
                if found
                    // `dev_t` is signed on macOS; `MetadataExt::dev` widens it
                    // the same way.
                    && st.st_dev as i64 as u64 == m.dev()
                    && st.st_ino == m.ino()
                {
                    held.push(fd.to_string());
                }
            }
            if held.is_empty() {
                "ok:not held".into()
            } else {
                format!("held at {}", held.join(","))
            }
        }
        // The process's session, its limits and its environment.
        #[cfg(unix)]
        "session" => {
            // SAFETY: no arguments; `getsid(0)` asks about this process.
            let (sid, pid) = unsafe { (libc::getsid(0), libc::getpid()) };
            if sid == pid {
                "ok:leader".into()
            } else {
                format!("session {sid}, process {pid}")
            }
        }
        #[cfg(unix)]
        "limits" => {
            let get = |r| {
                // SAFETY: `rlimit` is plain data; all zeroes is valid.
                let mut l = unsafe { std::mem::zeroed::<libc::rlimit>() };
                // SAFETY: writes only into `l`, owned by this frame.
                let ok = unsafe { libc::getrlimit(r, &mut l) } == 0;
                if ok {
                    l.rlim_cur.to_string()
                } else {
                    "?".into()
                }
            };
            format!(
                "ok:core {} files {}",
                get(libc::RLIMIT_CORE),
                get(libc::RLIMIT_NOFILE)
            )
        }
        "environment" => {
            let mut names: Vec<String> = std::env::vars_os()
                .map(|(k, _)| k.to_string_lossy().into_owned())
                .collect();
            names.sort();
            format!("ok:{}", names.join(","))
        }
        // Opens a listening TCP socket on the loopback address.
        "listen" => match std::net::TcpListener::bind(("127.0.0.1", 0)) {
            Ok(_) => "ok".into(),
            Err(e) => kind(&e),
        },
        // Executes a copy of itself placed in `arg` (its data folder).
        #[cfg(unix)]
        "exec-copy" => {
            use std::os::unix::fs::PermissionsExt;
            use std::os::unix::process::CommandExt;
            let copy = std::path::Path::new(arg).join("copy");
            let made = std::env::current_exe()
                .and_then(|me| std::fs::copy(me, &copy))
                .and_then(|_| {
                    std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o755))
                });
            match made {
                Err(e) => format!("copy {}", kind(&e)),
                Ok(()) => {
                    let e = std::process::Command::new(&copy).arg("probe").exec();
                    kind(&e)
                }
            }
        }
        "spawn" => match std::process::Command::new(arg).status() {
            Ok(_) => "ok".into(),
            Err(e) => kind(&e),
        },
        #[cfg(unix)]
        "exec" => {
            use std::os::unix::process::CommandExt;
            // Returns only on failure; on success this process becomes
            // `arg` and the host sees the channel close.
            let e = std::process::Command::new(arg).exec();
            kind(&e)
        }
        "memory" => {
            // 512 MiB, touched page by page: over the 256 MiB limit.
            let mut v: Vec<u8> = Vec::new();
            match v.try_reserve_exact(512 << 20) {
                Ok(()) => {
                    v.resize(512 << 20, 1);
                    format!("ok:{}", v.len())
                }
                Err(_) => "err:OutOfMemory".into(),
            }
        }
        _ => format!("unknown probe {what}"),
    }
}

fn wit<T>(r: Result<T, api::WitError>, ok: impl FnOnce(T) -> String) -> String {
    match r {
        Ok(v) => ok(v),
        Err(e) => format!("wit:{e}"),
    }
}

/// The file of an `fs.open` reply: the attached descriptor on Unix, the
/// handle value the host duplicated into this process on Windows.
fn reply_file(handle: Option<crate::conn::OsHandle>, value: u32) -> Option<std::fs::File> {
    #[cfg(windows)]
    {
        let _ = handle;
        crate::sys::adopt_reply_handle(value)
    }
    #[cfg(not(windows))]
    {
        let _ = value;
        handle.map(std::fs::File::from)
    }
}

fn brokered(conn: &mut PluginConn, id: &str, arg: &str) -> Result<String, ConnError> {
    Ok(match id {
        "fs-open" => {
            let (mode, path) = arg.split_once(':').unwrap_or(("read", arg));
            let mode = match mode {
                "write" => OpenMode::Write,
                "append" => OpenMode::Append,
                _ => OpenMode::Read,
            };
            let (resp, handle) = conn.call(names::FS_OPEN, &(path.to_owned(), mode).to_bytes())?;
            match resp.into_value::<FsOpenResult>() {
                Err(why) => format!("failed:{why}"),
                Ok(Err(e)) => format!("wit:{e}"),
                Ok(Ok(value)) => match reply_file(handle, value) {
                    None => "err:no descriptor".into(),
                    Some(mut f) => {
                        if mode == OpenMode::Read {
                            let mut s = String::new();
                            match f.read_to_string(&mut s) {
                                Ok(_) => format!("ok:{s}"),
                                Err(e) => kind(&e),
                            }
                        } else {
                            match f.write_all(b"via broker") {
                                Ok(()) => "ok".into(),
                                Err(e) => kind(&e),
                            }
                        }
                    }
                },
            }
        }
        "fs-stat" => {
            let (resp, _) = conn.call(names::FS_STAT, &(arg.to_owned(),).to_bytes())?;
            match resp.into_value::<FsStatResult>() {
                Err(why) => format!("failed:{why}"),
                Ok(r) => wit(r, |(size, _, dir)| format!("ok:{size}:{dir}")),
            }
        }
        "fs-replace" => {
            let (path, content) = arg.split_once('|').unwrap_or((arg, ""));
            let (resp, _) = conn.call(
                names::FS_REPLACE,
                &(path.to_owned(), Bytes(content.as_bytes().to_vec())).to_bytes(),
            )?;
            match resp.into_value::<FsReplaceResult>() {
                Err(why) => format!("failed:{why}"),
                Ok(r) => wit(r, |()| "ok".into()),
            }
        }
        "process" => {
            // Program and arguments separated by U+001F (or `|`, which an
            // action argument from the palette can carry).
            let sep = if arg.contains('\u{1f}') {
                '\u{1f}'
            } else {
                '|'
            };
            let mut parts = arg.split(sep).map(str::to_owned);
            let program = parts.next().unwrap_or_default();
            let cmd = Command {
                program,
                args: parts.collect(),
                env: Vec::new(),
                stdin: Vec::new(),
                timeout_ms: 10_000,
            };
            let (resp, _) = conn.call(names::PROCESS_RUN, &(cmd,).to_bytes())?;
            match resp.into_value::<ProcessRunResult>() {
                Err(why) => format!("failed:{why}"),
                Ok(r) => wit(r, |o| {
                    format!(
                        "ok:{:?}:{}",
                        o.code,
                        String::from_utf8_lossy(&o.stdout).trim_end()
                    )
                }),
            }
        }
        "call" => {
            let (name, hex) = arg
                .split_once('\u{1f}')
                .or_else(|| arg.split_once('|'))
                .unwrap_or((arg, ""));
            let Some(args) = unhex(hex) else {
                return Ok("err:bad hex".into());
            };
            let (resp, _) = conn.call(name, &args)?;
            match resp {
                Response::Failed(why) => format!("failed:{why}"),
                Response::Returned(b) => format!("ok:{}", tohex(&b)),
            }
        }
        "unknown-call" => {
            let (resp, _) = conn.call("nothing.here", &[])?;
            match resp {
                Response::Failed(why) => format!("failed:{why}"),
                Response::Returned(_) => "ok".into(),
            }
        }
        _ => return Ok(String::new()),
    })
}

fn tohex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Writes a line to the plugin's log through the host (`log.write`, level
/// info).
fn host_log(conn: &mut PluginConn, line: &str) -> Result<(), ConnError> {
    conn.call("log.write", &(2u32, line.to_owned()).to_bytes())
        .map(|_| ())
}

/// `channels-guest.on-channel` as an API 1.1 plugin without the admin
/// flag handles it (see the module docs).
fn on_channel(conn: &mut PluginConn, args: &[u8]) -> Result<Response, ConnError> {
    use crate::remote::{ChannelEvent, ChannelsSendArgs, ClientRole, OnChannelArgs};
    let Ok((event,)) = OnChannelArgs::from_bytes(args) else {
        return Ok(Response::Failed("bad arguments".into()));
    };
    match event {
        ChannelEvent::Opened(o) => {
            let role = match o.role {
                ClientRole::ReadWrite => "read-write",
                ClientRole::ReadOnly => "read-only",
            };
            host_log(conn, &format!("on-channel opened {} {role}", o.chan))?;
        }
        ChannelEvent::Data(chan, bytes) => {
            host_log(conn, &format!("on-channel data {chan} {}", tohex(&bytes)))?;
            let send: ChannelsSendArgs = (chan, Bytes(bytes));
            conn.call(crate::remote::names::CHANNELS_SEND, &send.to_bytes())?;
        }
        ChannelEvent::Closed(chan, _) => {
            host_log(conn, &format!("on-channel closed {chan}"))?;
        }
    }
    Ok(Response::Returned(Vec::new()))
}

/// `views-guest` (see the module docs); `None` for another name.
fn views_guest(
    conn: &mut PluginConn,
    name: &str,
    args: &[u8],
) -> Result<Option<Response>, ConnError> {
    use crate::views::{self as v, names as n};
    let bad = || Ok(Some(Response::Failed("bad arguments".into())));
    let ret = |b: Vec<u8>| Ok(Some(Response::Returned(b)));
    match name {
        n::SEARCH => {
            let Ok((view, query, next, max)) = v::SearchArgs::from_bytes(args) else {
                return bad();
            };
            if view == "unanswered" {
                return Ok(Some(Response::Failed("no export".into())));
            }
            let hit = v::Hit {
                source: "pane-1".into(),
                block: Some("b-1".into()),
                title: query,
                detail: Some(format!("{view} {max} {next:?}")),
                ..v::Hit::default()
            };
            ret(v::SearchResult::Ok(v::Hits {
                hits: vec![hit],
                next: None,
                note: Some("from the test service".into()),
                pending: false,
            })
            .to_bytes())
        }
        n::TIMELINE => {
            let Ok((view, source, anchor, _, _)) = v::TimelineArgs::from_bytes(args) else {
                return bad();
            };
            if view == "unanswered" {
                return Ok(Some(Response::Failed("no export".into())));
            }
            let block = v::Block {
                id: anchor.unwrap_or_else(|| "b-1".into()),
                command: "make".into(),
                detail: None,
                badges: Vec::new(),
                tone: v::Tone::Error,
                started: Some(1),
                ended: Some(2),
                exit: Some(2),
                body: v::Body::Output(v::Output {
                    bytes: b"\x1b[31mred\x1b[0m\r\n".to_vec(),
                    cols: 80,
                    cut_before: 0,
                    tail: None,
                }),
            };
            ret(v::TimelineResult::Ok(v::Page {
                title: source,
                blocks: vec![block],
                ..v::Page::default()
            })
            .to_bytes())
        }
        n::DETAILS => {
            let Ok((view, _, block)) = v::DetailsArgs::from_bytes(args) else {
                return bad();
            };
            if view == "unanswered" {
                return Ok(Some(Response::Failed("no export".into())));
            }
            ret(v::DetailsResult::Ok(v::BlockDetails {
                title: block,
                fields: vec![("Exit".into(), v::FieldValue::Exit(2))],
                actions: vec![("copy".into(), "Copy".into())],
            })
            .to_bytes())
        }
        n::ON_VIEW_ACTION => {
            let Ok((view, _, _, action)) = v::OnViewActionArgs::from_bytes(args) else {
                return bad();
            };
            if view == "unanswered" {
                return Ok(Some(Response::Failed("no export".into())));
            }
            ret(v::OnViewActionResult::Err(format!("no action {action}")).to_bytes())
        }
        n::ON_VIEW_CLOSED => {
            let Ok((view,)) = v::OnViewClosedArgs::from_bytes(args) else {
                return bad();
            };
            if view == "unanswered" {
                return Ok(Some(Response::Failed("no export".into())));
            }
            host_log(conn, &format!("on-view-closed {view}"))?;
            ret(Vec::new())
        }
        _ => Ok(None),
    }
}

fn misbehave(name: &str) -> Option<ExitCode> {
    if name.contains("silent") {
        std::thread::sleep(std::time::Duration::from_secs(60));
        return Some(ExitCode::SUCCESS);
    }
    if !(name.contains("bad-nonce") || name.contains("old-protocol") || name.contains("garbage")) {
        return None;
    }
    let Ok((mut reader, mut writer)) = crate::client::adopt_from_env(crabitty_brand::ENV_PREFIX)
    else {
        return Some(ExitCode::from(2));
    };
    let Ok(rx) = reader.recv() else {
        return Some(ExitCode::from(3));
    };
    let Ok(Control::Hello { api, nonce, .. }) = Control::decode(&rx.frame.payload) else {
        return Some(ExitCode::from(3));
    };
    if name.contains("garbage") {
        let _ = writer.send_raw(&[0xff; 32]);
    } else {
        let (protocol, nonce) = if name.contains("bad-nonce") {
            (PROTOCOL_VERSION, nonce.wrapping_add(1))
        } else {
            (9, nonce)
        };
        let ready = Control::Ready {
            protocol,
            api,
            sdk: "rust-test/0".into(),
            nonce,
        };
        let _ = writer.send(&control_frame(&ready));
    }
    // Stay alive: the host must kill us.
    std::thread::sleep(std::time::Duration::from_secs(60));
    Some(ExitCode::SUCCESS)
}

/// Runs the test service (the binary's `main`).
pub fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("probe") {
        let what = args.next().unwrap_or_default();
        let arg = args.next().unwrap_or_default();
        println!("{}", probe(&what, &arg));
        return ExitCode::SUCCESS;
    }
    let me = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .or_else(|| std::env::args().next())
        .unwrap_or_default();
    if let Some(code) = misbehave(&me) {
        return code;
    }
    let mut conn = match PluginConn::from_env(
        crabitty_brand::ENV_PREFIX,
        crabitty_plugin_api::API_VERSION,
        "rust-test/0",
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("test service: {e}");
            return ExitCode::from(1);
        }
    };
    eprintln!("test service ready, granted {:?}", conn.hello.granted);
    let mut ignore_shutdown = false;
    loop {
        let incoming = match conn.next_incoming() {
            Ok(i) => i,
            Err(ConnError::Closed) => return ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("test service: {e}");
                return ExitCode::from(1);
            }
        };
        let (channel, name, args) = match incoming {
            Incoming::Shutdown if ignore_shutdown => continue,
            Incoming::Shutdown => {
                eprintln!("test service: shutting down");
                return ExitCode::SUCCESS;
            }
            Incoming::Call {
                channel,
                name,
                args,
            } => (channel, name, args),
        };
        let response = match name.as_str() {
            names::GUEST_ACTIVATE => match ActivateArgs::from_bytes(&args) {
                Ok(_) => Response::Returned(GuestResult::Ok(()).to_bytes()),
                Err(e) => Response::Failed(e.to_string()),
            },
            names::GUEST_DEACTIVATE => Response::Returned(Vec::new()),
            names::GUEST_ON_EVENTS | names::GUEST_ON_UI => {
                let what = if name == names::GUEST_ON_UI {
                    "on-ui"
                } else {
                    "on-events"
                };
                if host_log(&mut conn, &format!("{what} {}", tohex(&args))).is_err() {
                    return ExitCode::from(1);
                }
                Response::Returned(Vec::new())
            }
            names::GUEST_ON_TIMER => {
                let id = u64::from_bytes(&args).unwrap_or(0);
                if host_log(&mut conn, &format!("on-timer {id}")).is_err() {
                    return ExitCode::from(1);
                }
                Response::Returned(Vec::new())
            }
            names::LINKS_ON_URI => {
                let uri = String::from_bytes(&args).unwrap_or_default();
                if host_log(&mut conn, &format!("on-uri {uri}")).is_err() {
                    return ExitCode::from(1);
                }
                Response::Returned(GuestResult::Ok(()).to_bytes())
            }
            crate::remote::names::ON_CHANNEL => match on_channel(&mut conn, &args) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("test service: {e}");
                    return ExitCode::from(1);
                }
            },
            names::GUEST_SAVE_STATE => {
                Response::Returned(Some(Bytes(b"saved".to_vec())).to_bytes())
            }
            names::GUEST_RUN_ACTION => {
                let Ok((id, arg, _)) = RunActionArgs::from_bytes(&args) else {
                    let _ = conn.reply(channel, &Response::Failed("bad arguments".into()));
                    continue;
                };
                let arg = arg.unwrap_or_default();
                let outcome = match id.as_str() {
                    "probe" => {
                        let (what, a) = arg.split_once(':').unwrap_or((&arg, ""));
                        probe(what, a)
                    }
                    "ignore-shutdown" => {
                        ignore_shutdown = true;
                        "ok".into()
                    }
                    "stop-answering" => {
                        // A hung process: every thread stops, the client's
                        // reader thread included, so pings go unanswered.
                        #[cfg(unix)]
                        // SAFETY: raise takes a signal number only; SIGSTOP
                        // stops this process until the host kills it.
                        unsafe {
                            libc::raise(libc::SIGSTOP);
                        }
                        std::thread::sleep(std::time::Duration::from_secs(60));
                        "ok".into()
                    }
                    "busy" => {
                        // A long handler that never touches the channel
                        // (the client's reader thread answers the pings).
                        let ms = arg.parse().unwrap_or(5000);
                        std::thread::sleep(std::time::Duration::from_millis(ms));
                        "busy done".into()
                    }
                    "exit" => std::process::exit(3),
                    "pid" => format!("ok:{}", std::process::id()),
                    other => match brokered(&mut conn, other, &arg) {
                        Ok(s) if !s.is_empty() => s,
                        Ok(_) => format!("unknown action {other}"),
                        Err(e) => {
                            eprintln!("test service: {e}");
                            return ExitCode::from(1);
                        }
                    },
                };
                Response::Returned(GuestResult::Err(outcome).to_bytes())
            }
            other => match views_guest(&mut conn, other, &args) {
                Ok(Some(r)) => r,
                Ok(None) => Response::Failed(format!("no export {other}")),
                Err(e) => {
                    eprintln!("test service: {e}");
                    return ExitCode::from(1);
                }
            },
        };
        if conn.reply(channel, &response).is_err() {
            return ExitCode::from(1);
        }
    }
}
