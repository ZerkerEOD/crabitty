//! A scripted [`Host`] for tests: files under a private home directory
//! (paths outside it are refused like an ungranted path), panes and
//! sessions as data, and every outward call recorded.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crabitty_plugin_rpc::remote as rr;

use crate::host::{DirEntry, FsError, Host, Level, ProcessInfo};
use crate::runs_schema::RunsReply;
use crate::schema::ServerMsg;

/// The fake.
#[derive(Debug, Default)]
pub struct FakeHost {
    /// What `~` means (a private test directory).
    pub home: PathBuf,
    /// The clock.
    pub now: u64,
    /// `settings.get-all`.
    pub settings: Vec<(String, String)>,
    /// `terminal.list-panes`.
    pub panes: Vec<rr::PaneInfo>,
    /// `sessions.list-sessions`.
    pub sessions: Vec<rr::SessionInfo>,
    /// Log lines.
    pub logs: Vec<(Level, String)>,
    /// Emitted events (name, data).
    pub events: Vec<(String, String)>,
    /// Messages sent, per channel.
    pub sent: BTreeMap<u64, Vec<ServerMsg>>,
    /// Messages of the `runs` channel sent, per channel. (A message that
    /// both schemas have, `result`, is in both lists.)
    pub sent_runs: BTreeMap<u64, Vec<RunsReply>>,
    /// Closed channels.
    pub closed: Vec<u64>,
    /// `hooks.reply` (call id, bytes).
    pub replies: Vec<(u64, Vec<u8>)>,
    /// `hooks.release`.
    pub released: Vec<u64>,
    /// Hook calls the host already ended (a reply to them is refused).
    pub gone_calls: Vec<u64>,
    /// `terminal.send-text` (pane, text).
    pub typed: Vec<(u64, String)>,
    /// `sessions.open-in-session` (session, argv, cwd).
    pub opened: Vec<(u64, Vec<String>, Option<String>)>,
    /// `fs.replace-if` (path, contents).
    pub written: Vec<(String, Vec<u8>)>,
    /// Timers started.
    pub timers: u64,
    /// File reads (counts brokered opens).
    pub reads: u64,
    /// Paths read, in order (each `read_from`).
    pub read_paths: Vec<String>,
    /// Bytes `read_from` returned in all.
    pub read_bytes: u64,
    /// `processes.list-running`: `None` answers "unsupported" (an older
    /// host), so the plugin falls back to the panes' foreground names.
    pub procs: Option<Vec<ProcessInfo>>,
    /// `sessions.pane-info2`'s process id per pane.
    pub pane_pids: BTreeMap<u64, u32>,
    /// `processes.list-running` calls.
    pub proc_calls: u64,
    /// Folders listed, in order.
    pub listed_paths: Vec<String>,
    /// `events.subscribe` kinds, in order.
    pub subscribed: Vec<u8>,
    /// `terminal2.subscribe` to started commands.
    pub command_starts: bool,
}

impl FakeHost {
    /// A fake with `home` as `~`.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            now: 1_800_000_000_000,
            ..Self::default()
        }
    }

    /// Sets a file's modification time (ms since the epoch), so tests
    /// order transcripts by time without waiting.
    pub fn touch(&self, path: &str, ms: u64) {
        let p = self.resolve(path).expect("a path under the fake home");
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .expect("the file exists");
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms))
            .expect("set the time");
    }

    /// Writes a file under the fake home (folders made) with a
    /// modification time.
    pub fn write_file(&self, path: &str, contents: &[u8], ms: u64) {
        let p = self.resolve(path).expect("a path under the fake home");
        std::fs::create_dir_all(p.parent().expect("a parent")).expect("folders");
        std::fs::write(&p, contents).expect("write");
        self.touch(path, ms);
    }

    /// The messages sent on `chan`, taken.
    pub fn take(&mut self, chan: u64) -> Vec<ServerMsg> {
        self.sent.remove(&chan).unwrap_or_default()
    }

    /// The messages of the `runs` channel sent on `chan`, taken.
    pub fn take_runs(&mut self, chan: u64) -> Vec<RunsReply> {
        self.sent_runs.remove(&chan).unwrap_or_default()
    }

    fn resolve(&self, path: &str) -> Result<PathBuf, FsError> {
        let p = if let Some(rest) = path.strip_prefix("~/") {
            self.home.join(rest)
        } else if path == "~" {
            self.home.clone()
        } else {
            PathBuf::from(path)
        };
        if p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(FsError::Denied);
        }
        if !p.starts_with(&self.home) {
            return Err(FsError::Denied);
        }
        Ok(p)
    }
}

fn io(e: &std::io::Error) -> FsError {
    if e.kind() == std::io::ErrorKind::NotFound {
        FsError::NotFound
    } else {
        FsError::Other(e.to_string())
    }
}

fn mtime(p: &Path) -> u64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

impl Host for FakeHost {
    fn now_ms(&mut self) -> u64 {
        self.now
    }
    fn log(&mut self, level: Level, msg: &str) {
        self.logs.push((level, msg.to_owned()));
    }
    fn emit(&mut self, name: &str, data_json: &str) {
        self.events.push((name.to_owned(), data_json.to_owned()));
    }
    fn send(&mut self, chan: u64, bytes: Vec<u8>) -> bool {
        let agents = ServerMsg::decode(&bytes);
        let runs = RunsReply::decode(&bytes);
        assert!(
            agents.is_some() || runs.is_some(),
            "the plugin sends schema messages"
        );
        if let Some(m) = agents {
            self.sent.entry(chan).or_default().push(m);
        }
        if let Some(m) = runs {
            self.sent_runs.entry(chan).or_default().push(m);
        }
        true
    }
    fn close(&mut self, chan: u64) {
        self.closed.push(chan);
    }
    fn hook_reply(&mut self, call_id: u64, reply: Vec<u8>) -> bool {
        if self.gone_calls.contains(&call_id) {
            return false;
        }
        self.replies.push((call_id, reply));
        true
    }
    fn hook_release(&mut self, call_id: u64) {
        self.released.push(call_id);
    }
    fn timer(&mut self, _every_ms: u32) -> Option<u64> {
        self.timers += 1;
        Some(self.timers)
    }
    fn settings(&mut self) -> Vec<(String, String)> {
        self.settings.clone()
    }
    fn panes(&mut self) -> Vec<rr::PaneInfo> {
        self.panes.clone()
    }
    fn sessions(&mut self) -> Vec<rr::SessionInfo> {
        self.sessions.clone()
    }
    fn send_text(&mut self, pane: u64, text: &str) -> Result<(), String> {
        self.typed.push((pane, text.to_owned()));
        Ok(())
    }
    fn open_in_session(
        &mut self,
        session: u64,
        argv: Vec<String>,
        cwd: Option<String>,
    ) -> Result<u64, String> {
        self.opened.push((session, argv, cwd));
        Ok(99)
    }
    fn read_from(
        &mut self,
        path: &str,
        offset: u64,
        max: usize,
    ) -> Result<(Vec<u8>, u64), FsError> {
        self.reads += 1;
        self.read_paths.push(path.to_owned());
        let p = self.resolve(path)?;
        let mut f = std::fs::File::open(&p).map_err(|e| io(&e))?;
        let size = f.metadata().map_err(|e| io(&e))?.len();
        if size < offset {
            return Ok((Vec::new(), size));
        }
        f.seek(SeekFrom::Start(offset)).map_err(|e| io(&e))?;
        let mut buf = Vec::new();
        f.take(max as u64)
            .read_to_end(&mut buf)
            .map_err(|e| io(&e))?;
        self.read_bytes += buf.len() as u64;
        Ok((buf, size))
    }
    fn read_all(&mut self, path: &str, max: usize) -> Result<Option<Vec<u8>>, FsError> {
        let p = self.resolve(path)?;
        match std::fs::read(&p) {
            Ok(b) if b.len() > max => Err(FsError::Other("too large".into())),
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io(&e)),
        }
    }
    fn list_dir(&mut self, path: &str) -> Result<Vec<String>, FsError> {
        let p = self.resolve(path)?;
        let mut v: Vec<String> = std::fs::read_dir(&p)
            .map_err(|e| io(&e))?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        v.sort();
        Ok(v)
    }
    fn stat(&mut self, path: &str) -> Result<(u64, u64, bool), FsError> {
        let p = self.resolve(path)?;
        let m = std::fs::metadata(&p).map_err(|e| io(&e))?;
        Ok((m.len(), mtime(&p), m.is_dir()))
    }
    fn list_dir_timed(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        self.listed_paths.push(path.to_owned());
        let p = self.resolve(path)?;
        let mut v: Vec<DirEntry> = std::fs::read_dir(&p)
            .map_err(|e| io(&e))?
            .filter_map(|e| {
                let e = e.ok()?;
                let name = e.file_name().into_string().ok()?;
                let m = e.metadata().ok()?;
                Some(DirEntry {
                    name,
                    is_folder: m.is_dir(),
                    size: m.len(),
                    modified_ms: mtime(&e.path()),
                })
            })
            .collect();
        v.sort_by(|a, b| {
            b.modified_ms
                .cmp(&a.modified_ms)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(v)
    }
    fn processes(&mut self) -> Result<Vec<ProcessInfo>, String> {
        self.proc_calls += 1;
        self.procs
            .clone()
            .ok_or_else(|| "the list of processes is not available".to_owned())
    }
    fn subscribe(&mut self, kinds: u8) -> Result<(), String> {
        self.subscribed.push(kinds);
        Ok(())
    }
    fn subscribe_command_starts(&mut self) -> Result<(), String> {
        self.command_starts = true;
        Ok(())
    }
    fn pane_pid(&mut self, pane: u64) -> Option<u32> {
        self.pane_pids.get(&pane).copied()
    }
    fn replace_if(&mut self, path: &str, contents: &[u8], expected: &str) -> Result<bool, String> {
        let p = self.resolve(path).map_err(|e| format!("{e:?}"))?;
        let current = std::fs::read(&p).ok();
        let token = crate::install::token_of(current.as_deref());
        let ok = if expected.is_empty() {
            current.is_none()
        } else {
            token == expected
        };
        if !ok {
            return Ok(false);
        }
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        std::fs::write(&p, contents).map_err(|e| e.to_string())?;
        self.written.push((path.to_owned(), contents.to_vec()));
        Ok(true)
    }
}
