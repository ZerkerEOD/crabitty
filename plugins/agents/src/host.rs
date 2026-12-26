//! What the plugin asks of the host, behind one trait ([`Host`]), so the
//! logic runs the same over the service RPC ([`RpcHost`]) and in tests
//! ([`crate::fake::FakeHost`]). Every call has the WIT name and argument
//! encoding of `crates/plugin-api/wit` (WIRE.md 5.4 and 5.5); a failed call
//! degrades (logged, nothing shown) and never ends the plugin.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};

use crabitty_plugin_rpc::api::{
    FsListResult, FsOpenResult, FsReplaceIfResult, FsStatResult, KeyValue, OpenMode, WitError,
    names,
};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::client::PluginConn;
pub use crabitty_plugin_rpc::procs::{DirEntry, ProcessInfo};
use crabitty_plugin_rpc::remote::{self as rr, names as rn};
use crabitty_plugin_rpc::value::{Bytes, Value, Writer};

/// `log.write` levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// `debug`.
    Debug = 1,
    /// `info`.
    Info = 2,
    /// `warn`.
    Warn = 3,
    /// `error`.
    Error = 4,
}

/// Why a file call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FsError {
    /// No such file.
    NotFound,
    /// Not granted (or protected).
    Denied,
    /// Anything else (the host's message).
    Other(String),
}

/// What the plugin uses of the host.
pub trait Host {
    /// Milliseconds since the Unix epoch.
    fn now_ms(&mut self) -> u64;
    /// `log.write`.
    fn log(&mut self, level: Level, msg: &str);
    /// `events2.emit` (best effort: the rate limit may refuse it).
    fn emit(&mut self, name: &str, data_json: &str);
    /// `channels.send`; `false` when the channel is gone or full.
    fn send(&mut self, chan: u64, bytes: Vec<u8>) -> bool;
    /// `channels.close`.
    fn close(&mut self, chan: u64);
    /// `hooks.reply`; `false` when the call is gone (the host already
    /// answered "no decision" at the hook's timeout).
    fn hook_reply(&mut self, call_id: u64, reply: Vec<u8>) -> bool;
    /// `hooks.release` (no decision).
    fn hook_release(&mut self, call_id: u64);
    /// A repeating `timers.start`.
    fn timer(&mut self, every_ms: u32) -> Option<u64>;
    /// `settings.get-all`: (key, TOML text).
    fn settings(&mut self) -> Vec<(String, String)>;
    /// `terminal.list-panes`.
    fn panes(&mut self) -> Vec<rr::PaneInfo>;
    /// `sessions.list-sessions`.
    fn sessions(&mut self) -> Vec<rr::SessionInfo>;
    /// `terminal.send-text` in typed mode.
    fn send_text(&mut self, pane: u64, text: &str) -> Result<(), String>;
    /// `sessions.open-in-session` with an argv.
    fn open_in_session(
        &mut self,
        session: u64,
        argv: Vec<String>,
        cwd: Option<String>,
    ) -> Result<u64, String>;
    /// Bytes of a file from `offset` (at most `max`), and the file's size.
    fn read_from(&mut self, path: &str, offset: u64, max: usize)
    -> Result<(Vec<u8>, u64), FsError>;
    /// A whole small file (`None`: it does not exist).
    fn read_all(&mut self, path: &str, max: usize) -> Result<Option<Vec<u8>>, FsError>;
    /// `fs.list-dir`.
    fn list_dir(&mut self, path: &str) -> Result<Vec<String>, FsError>;
    /// `fs.stat`: (size, modified ms, is directory).
    fn stat(&mut self, path: &str) -> Result<(u64, u64, bool), FsError>;
    /// `fs2.list-dir-timed` (API 1.5): the entries with their kind, size
    /// and time, newest first.
    fn list_dir_timed(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError>;
    /// `processes.list-running` (API 1.5) for every declared name (the
    /// known agents' programs). `Err` when the host cannot tell (an older host, a system
    /// without the list, the rate limit): the text says why.
    fn processes(&mut self) -> Result<Vec<ProcessInfo>, String>;
    /// The process id of a pane's program (`sessions.pane-info2`; needs
    /// `terminal.processes`).
    fn pane_pid(&mut self, pane: u64) -> Option<u32>;
    /// `fs.replace-if`.
    fn replace_if(&mut self, path: &str, contents: &[u8], expected: &str) -> Result<bool, String>;
    /// `events.subscribe` with [`crate::events`]'s kinds, for every pane.
    fn subscribe(&mut self, kinds: u8) -> Result<(), String>;
    /// `terminal2.subscribe` to `command-started`, for every pane.
    fn subscribe_command_starts(&mut self) -> Result<(), String>;
    /// Forgets cached file handles under `path` (the transcript is no
    /// longer tailed).
    fn forget(&mut self, path: &str) {
        let _ = path;
    }
}

fn fs_error(e: &WitError) -> FsError {
    match e {
        WitError::Denied(_) => FsError::Denied,
        WitError::Other(m)
            if m.contains("No such file")
                || m.contains("no such file")
                || m.contains("not found") =>
        {
            FsError::NotFound
        }
        WitError::Gone => FsError::NotFound,
        other => FsError::Other(other.to_string()),
    }
}

/// Files kept open for tailing at most.
const MAX_OPEN: usize = 64;

/// The host over the service RPC.
pub struct RpcHost {
    /// The channel.
    pub conn: PluginConn,
    files: HashMap<String, std::fs::File>,
}

impl std::fmt::Debug for RpcHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcHost").finish_non_exhaustive()
    }
}

impl RpcHost {
    /// Wraps a connected channel.
    pub fn new(conn: PluginConn) -> Self {
        Self {
            conn,
            files: HashMap::new(),
        }
    }

    fn raw(
        &mut self,
        name: &str,
        args: &[u8],
    ) -> Option<(Vec<u8>, Option<crabitty_plugin_rpc::conn::OsHandle>)> {
        match self.conn.call(name, args) {
            Ok((Response::Returned(b), h)) => Some((b, h)),
            _ => None,
        }
    }

    fn unit(&mut self, name: &str, args: &[u8]) -> Result<(), WitError> {
        match self.raw(name, args) {
            Some((b, _)) => rr::UnitResult::from_bytes(&b)
                .unwrap_or_else(|e| Err(WitError::Other(e.to_string()))),
            None => Err(WitError::Other(format!("{name} failed"))),
        }
    }

    fn open(&mut self, path: &str) -> Result<std::fs::File, FsError> {
        let (b, h) = self
            .raw(
                names::FS_OPEN,
                &(path.to_owned(), OpenMode::Read).to_bytes(),
            )
            .ok_or_else(|| FsError::Other("fs.open failed".into()))?;
        match FsOpenResult::from_bytes(&b) {
            Ok(Ok(v)) => file_from(h, v),
            Ok(Err(e)) => Err(fs_error(&e)),
            Err(e) => Err(FsError::Other(e.to_string())),
        }
    }
}

#[cfg(unix)]
fn file_from(
    handle: Option<crabitty_plugin_rpc::conn::OsHandle>,
    _value: u32,
) -> Result<std::fs::File, FsError> {
    handle
        .map(std::fs::File::from)
        .ok_or_else(|| FsError::Other("no descriptor with the reply".into()))
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn file_from(
    _handle: Option<crabitty_plugin_rpc::conn::OsHandle>,
    value: u32,
) -> Result<std::fs::File, FsError> {
    use std::os::windows::io::{FromRawHandle, RawHandle};
    if value == 0 {
        return Err(FsError::Other("no handle with the reply".into()));
    }
    // SAFETY: WIRE.md 4.4: on Windows the host duplicates the opened file's
    // handle into this process and sends its value in `ok(u32)`; each reply
    // carries a fresh duplicate that nothing else in this process owns, and
    // it is taken exactly once here, so `File` becomes its only owner and
    // closes it once.
    let f = unsafe { std::fs::File::from_raw_handle(value as usize as RawHandle) };
    Ok(f)
}

#[cfg(not(any(unix, windows)))]
fn file_from(
    _handle: Option<crabitty_plugin_rpc::conn::OsHandle>,
    _value: u32,
) -> Result<std::fs::File, FsError> {
    Err(FsError::Other("no service plugins on this platform".into()))
}

impl Host for RpcHost {
    fn now_ms(&mut self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }

    fn log(&mut self, level: Level, msg: &str) {
        let mut w = Vec::new();
        w.uleb(level as u64);
        crate::sanitize::line(msg, 1024).encode(&mut w);
        let _ = self.raw("log.write", &w);
    }

    fn emit(&mut self, name: &str, data_json: &str) {
        let _ = self.raw(
            rn::EVENTS2_EMIT,
            &(name.to_owned(), data_json.to_owned()).to_bytes(),
        );
    }

    fn send(&mut self, chan: u64, bytes: Vec<u8>) -> bool {
        self.unit(rn::CHANNELS_SEND, &(chan, Bytes(bytes)).to_bytes())
            .is_ok()
    }

    fn close(&mut self, chan: u64) {
        let _ = self.raw(rn::CHANNELS_CLOSE, &(chan,).to_bytes());
    }

    fn hook_reply(&mut self, call_id: u64, reply: Vec<u8>) -> bool {
        self.unit(rn::HOOKS_REPLY, &(call_id, Bytes(reply)).to_bytes())
            .is_ok()
    }

    fn hook_release(&mut self, call_id: u64) {
        let _ = self.raw(rn::HOOKS_RELEASE, &(call_id,).to_bytes());
    }

    fn timer(&mut self, every_ms: u32) -> Option<u64> {
        let (b, _) = self.raw("timers.start", &(every_ms, true).to_bytes())?;
        Result::<u64, WitError>::from_bytes(&b).ok()?.ok()
    }

    fn settings(&mut self) -> Vec<(String, String)> {
        self.raw("settings.get-all", &[])
            .and_then(|(b, _)| Result::<Vec<KeyValue>, WitError>::from_bytes(&b).ok())
            .and_then(Result::ok)
            .map(|l| l.into_iter().map(|kv| (kv.key, kv.value)).collect())
            .unwrap_or_default()
    }

    fn panes(&mut self) -> Vec<rr::PaneInfo> {
        self.raw("terminal.list-panes", &[])
            .and_then(|(b, _)| Result::<Vec<rr::PaneInfo>, WitError>::from_bytes(&b).ok())
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    fn sessions(&mut self) -> Vec<rr::SessionInfo> {
        self.raw(rn::SESSIONS_LIST, &[])
            .and_then(|(b, _)| rr::SessionsListResult::from_bytes(&b).ok())
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    fn send_text(&mut self, pane: u64, text: &str) -> Result<(), String> {
        let mut w = Vec::new();
        pane.encode(&mut w);
        text.to_owned().encode(&mut w);
        w.uleb(1); // send-mode.typed
        self.unit("terminal.send-text", &w)
            .map_err(|e| e.to_string())
    }

    fn open_in_session(
        &mut self,
        session: u64,
        argv: Vec<String>,
        cwd: Option<String>,
    ) -> Result<u64, String> {
        let (b, _) = self
            .raw(
                rn::SESSIONS_OPEN_IN_SESSION,
                &(session, rr::Launch::Argv(argv), cwd).to_bytes(),
            )
            .ok_or("open-in-session failed")?;
        rr::OpenInSessionResult::from_bytes(&b)
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    fn read_from(
        &mut self,
        path: &str,
        offset: u64,
        max: usize,
    ) -> Result<(Vec<u8>, u64), FsError> {
        if !self.files.contains_key(path) {
            if self.files.len() >= MAX_OPEN {
                self.files.clear();
            }
            let f = self.open(path)?;
            self.files.insert(path.to_owned(), f);
        }
        let f = self.files.get_mut(path).expect("inserted");
        let size = f
            .metadata()
            .map_err(|e| FsError::Other(e.to_string()))?
            .len();
        if size < offset {
            // Replaced or truncated: the caller starts over.
            self.files.remove(path);
            return Ok((Vec::new(), size));
        }
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| FsError::Other(e.to_string()))?;
        let mut buf = Vec::new();
        f.take(max as u64)
            .read_to_end(&mut buf)
            .map_err(|e| FsError::Other(e.to_string()))?;
        Ok((buf, size))
    }

    fn read_all(&mut self, path: &str, max: usize) -> Result<Option<Vec<u8>>, FsError> {
        let f = match self.open(path) {
            Ok(f) => f,
            Err(FsError::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut buf = Vec::new();
        f.take(max as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| FsError::Other(e.to_string()))?;
        if buf.len() > max {
            return Err(FsError::Other("the file is too large".into()));
        }
        Ok(Some(buf))
    }

    fn list_dir(&mut self, path: &str) -> Result<Vec<String>, FsError> {
        let (b, _) = self
            .raw(names::FS_LIST_DIR, &(path.to_owned(),).to_bytes())
            .ok_or_else(|| FsError::Other("fs.list-dir failed".into()))?;
        match FsListResult::from_bytes(&b) {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(fs_error(&e)),
            Err(e) => Err(FsError::Other(e.to_string())),
        }
    }

    fn stat(&mut self, path: &str) -> Result<(u64, u64, bool), FsError> {
        let (b, _) = self
            .raw(names::FS_STAT, &(path.to_owned(),).to_bytes())
            .ok_or_else(|| FsError::Other("fs.stat failed".into()))?;
        match FsStatResult::from_bytes(&b) {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(fs_error(&e)),
            Err(e) => Err(FsError::Other(e.to_string())),
        }
    }

    fn list_dir_timed(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        self.conn.list_dir_timed(path).map_err(|e| fs_error(&e))
    }

    fn processes(&mut self) -> Result<Vec<ProcessInfo>, String> {
        self.conn.list_processes(&[]).map_err(|e| e.to_string())
    }

    fn pane_pid(&mut self, pane: u64) -> Option<u32> {
        let (b, _) = self.raw(rn::SESSIONS_PANE_INFO2, &(pane,).to_bytes())?;
        rr::PaneInfo2Result::from_bytes(&b).ok()?.ok()?.pid
    }

    fn replace_if(&mut self, path: &str, contents: &[u8], expected: &str) -> Result<bool, String> {
        let (b, _) = self
            .raw(
                names::FS_REPLACE_IF,
                &(
                    path.to_owned(),
                    Bytes(contents.to_vec()),
                    expected.to_owned(),
                )
                    .to_bytes(),
            )
            .ok_or("fs.replace-if failed")?;
        FsReplaceIfResult::from_bytes(&b)
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    fn subscribe(&mut self, kinds: u8) -> Result<(), String> {
        self.unit(
            "events.subscribe",
            &(rr::Kinds(kinds), None::<Vec<u64>>).to_bytes(),
        )
        .map_err(|e| e.to_string())
    }

    fn subscribe_command_starts(&mut self) -> Result<(), String> {
        let args: rr::Terminal2SubscribeArgs = (rr::Kinds2(rr::Kinds2::COMMAND_STARTED), None);
        self.unit(rn::TERMINAL2_SUBSCRIBE, &args.to_bytes())
            .map_err(|e| e.to_string())
    }

    fn forget(&mut self, path: &str) {
        self.files.remove(path);
    }
}
