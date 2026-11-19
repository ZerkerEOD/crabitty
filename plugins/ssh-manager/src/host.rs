//! What the plugin asks of the host, behind one trait ([`HostApi`]), so
//! the logic runs the same over the service RPC ([`RpcHost`]) and in
//! tests ([`crate::fake::FakeHost`]).
//!
//! The brokered calls (`fs.open`, `fs.stat`, `fs.replace`, `process.run`)
//! are the ones the host serves today (WIRE.md 5.4). Every other call
//! (`ui.*`, `profiles.set-profiles`, `palette.set-entries`,
//! `terminal.open`, `settings.get-all`) goes through [`HostApi::call`]
//! with the WIT name and the value encoding of its arguments, so it works
//! as soon as the host routes it (`HostCalls`); until then the host
//! answers "unknown function" and the plugin degrades (section 12.1
//! amendment in the plugins spec lists what is missing).

use std::io::Read;

use crabitty_plugin_rpc::api::{
    Command, FsOpenResult, FsReplaceResult, FsStatResult, OpenMode, Output, ProcessRunResult,
    WitError, names,
};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::client::PluginConn;
use crabitty_plugin_rpc::value::{Bytes, Value};

/// Why a host call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostError {
    /// The function ran and returned an error (`types.error`).
    Wit(WitError),
    /// The host could not run the call (unknown function, malformed).
    Failed(String),
    /// The channel or a passed file failed.
    Io(String),
    /// More data than the plugin accepts.
    TooLarge,
}

impl HostError {
    /// Whether the host does not offer this function (yet).
    pub fn is_unsupported(&self) -> bool {
        match self {
            Self::Failed(m) => m.contains("unknown function"),
            Self::Wit(WitError::Unsupported(_)) => true,
            _ => false,
        }
    }

    /// Whether the file does not exist.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Wit(WitError::Other(m)) if m.contains("no such file"))
    }

    /// Whether the broker refused it for lack of a grant.
    pub fn is_denied(&self) -> bool {
        matches!(self, Self::Wit(WitError::Denied(_)))
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Wit(e) => write!(f, "{e}"),
            Self::Failed(m) => write!(f, "the host could not run it: {m}"),
            Self::Io(m) => write!(f, "{m}"),
            Self::TooLarge => f.write_str("too large"),
        }
    }
}

impl std::error::Error for HostError {}

/// `fs.stat`'s answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    /// Size in bytes.
    pub size: u64,
    /// Modification time, ms since the epoch.
    pub modified_ms: u64,
    /// A directory.
    pub dir: bool,
}

/// The host as the plugin sees it.
pub trait HostApi {
    /// Reads a whole file through `fs.open` (at most `limit` bytes; more
    /// is [`HostError::TooLarge`]).
    fn read(&mut self, path: &str, limit: usize) -> Result<Vec<u8>, HostError>;
    /// `fs.stat`.
    fn stat(&mut self, path: &str) -> Result<Stat, HostError>;
    /// `fs.replace`: atomic replace (or create) of a granted file.
    fn replace(&mut self, path: &str, contents: &[u8]) -> Result<(), HostError>;
    /// `fs.replace-if`: replaces only when the file's SHA-256 is
    /// `expected` (lower-case hex; empty: it must not exist); `Ok(false)`
    /// when it differs. The default (fakes, hosts without the function)
    /// replaces unconditionally.
    fn replace_if(
        &mut self,
        path: &str,
        contents: &[u8],
        expected: &str,
    ) -> Result<bool, HostError> {
        let _ = expected;
        self.replace(path, contents).map(|()| true)
    }
    /// Names in a granted directory (`fs.list-dir`: names matching an
    /// `fs.read` glob of that directory).
    fn list_dir(&mut self, path: &str) -> Result<Vec<String>, HostError>;
    /// `process.run`.
    fn run(&mut self, cmd: &Command) -> Result<Output, HostError>;
    /// Any other host function: the WIT name and its encoded arguments;
    /// returns the encoded result.
    fn call(&mut self, name: &str, args: Vec<u8>) -> Result<Vec<u8>, HostError>;
}

/// Calls `name` and decodes a `result<T, error>`.
pub fn call_result<H: HostApi + ?Sized, T: Value>(
    host: &mut H,
    name: &str,
    args: Vec<u8>,
) -> Result<T, HostError> {
    let bytes = host.call(name, args)?;
    match Result::<T, WitError>::from_bytes(&bytes) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(HostError::Wit(e)),
        Err(e) => Err(HostError::Failed(format!(
            "malformed result of {name}: {e}"
        ))),
    }
}

/// The host over the service RPC.
#[derive(Debug)]
pub struct RpcHost<'a> {
    /// The connection.
    pub conn: &'a mut PluginConn,
}

fn returned(r: Response) -> Result<Vec<u8>, HostError> {
    match r {
        Response::Returned(b) => Ok(b),
        Response::Failed(m) => Err(HostError::Failed(m)),
    }
}

fn io(e: impl std::fmt::Display) -> HostError {
    HostError::Io(e.to_string())
}

impl HostApi for RpcHost<'_> {
    fn read(&mut self, path: &str, limit: usize) -> Result<Vec<u8>, HostError> {
        let (resp, handle) = self
            .conn
            .call(
                names::FS_OPEN,
                &(path.to_owned(), OpenMode::Read).to_bytes(),
            )
            .map_err(io)?;
        let bytes = returned(resp)?;
        let r = FsOpenResult::from_bytes(&bytes).map_err(io)?;
        let value = r.map_err(HostError::Wit)?;
        let file = file_from(handle, value)?;
        let mut out = Vec::new();
        file.take(limit as u64 + 1)
            .read_to_end(&mut out)
            .map_err(io)?;
        if out.len() > limit {
            return Err(HostError::TooLarge);
        }
        Ok(out)
    }

    fn stat(&mut self, path: &str) -> Result<Stat, HostError> {
        let (resp, _) = self
            .conn
            .call(names::FS_STAT, &(path.to_owned(),).to_bytes())
            .map_err(io)?;
        let (size, modified_ms, dir) = FsStatResult::from_bytes(&returned(resp)?)
            .map_err(io)?
            .map_err(HostError::Wit)?;
        Ok(Stat {
            size,
            modified_ms,
            dir,
        })
    }

    fn replace(&mut self, path: &str, contents: &[u8]) -> Result<(), HostError> {
        let (resp, _) = self
            .conn
            .call(
                names::FS_REPLACE,
                &(path.to_owned(), Bytes(contents.to_vec())).to_bytes(),
            )
            .map_err(io)?;
        FsReplaceResult::from_bytes(&returned(resp)?)
            .map_err(io)?
            .map_err(HostError::Wit)
    }

    fn replace_if(
        &mut self,
        path: &str,
        contents: &[u8],
        expected: &str,
    ) -> Result<bool, HostError> {
        let args = (
            path.to_owned(),
            Bytes(contents.to_vec()),
            expected.to_owned(),
        )
            .to_bytes();
        match call_result::<_, bool>(self, "fs.replace-if", args) {
            // A host without the function: the plugin's own re-read was
            // the check.
            Err(HostError::Failed(m)) if m.contains("unknown function") => {
                self.replace(path, contents).map(|()| true)
            }
            other => other,
        }
    }

    fn list_dir(&mut self, path: &str) -> Result<Vec<String>, HostError> {
        call_result::<_, Vec<String>>(self, "fs.list-dir", (path.to_owned(),).to_bytes()).map_err(
            |e| {
                if e.is_unsupported() {
                    HostError::Wit(WitError::Unsupported("directory listing".into()))
                } else {
                    e
                }
            },
        )
    }

    fn run(&mut self, cmd: &Command) -> Result<Output, HostError> {
        let (resp, _) = self
            .conn
            .call(names::PROCESS_RUN, &(cmd.clone(),).to_bytes())
            .map_err(io)?;
        ProcessRunResult::from_bytes(&returned(resp)?)
            .map_err(io)?
            .map_err(HostError::Wit)
    }

    fn call(&mut self, name: &str, args: Vec<u8>) -> Result<Vec<u8>, HostError> {
        let (resp, _) = self.conn.call(name, &args).map_err(io)?;
        returned(resp)
    }
}

#[cfg(unix)]
fn file_from(
    handle: Option<crabitty_plugin_rpc::conn::OsHandle>,
    _value: u32,
) -> Result<std::fs::File, HostError> {
    handle
        .map(std::fs::File::from)
        .ok_or_else(|| HostError::Io("no descriptor with the reply".into()))
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn file_from(
    _handle: Option<crabitty_plugin_rpc::conn::OsHandle>,
    value: u32,
) -> Result<std::fs::File, HostError> {
    use std::os::windows::io::{FromRawHandle, RawHandle};
    if value == 0 {
        return Err(HostError::Io("no handle with the reply".into()));
    }
    // SAFETY: WIRE.md 4.4: on Windows the host duplicates the opened
    // file's handle into this process and sends its value in `ok(u32)`;
    // the handle is ours alone and is taken exactly once here (each reply
    // carries a fresh duplicate), so `File` becomes its only owner and
    // closes it once.
    let f = unsafe { std::fs::File::from_raw_handle(value as usize as RawHandle) };
    Ok(f)
}

#[cfg(not(any(unix, windows)))]
fn file_from(
    _handle: Option<crabitty_plugin_rpc::conn::OsHandle>,
    _value: u32,
) -> Result<std::fs::File, HostError> {
    Err(HostError::Io("no service plugins on this platform".into()))
}

/// The plugin's own data directory (its working directory under the
/// sandbox: the launcher grants it read-write and starts the plugin in
/// it). Metadata, backups and nothing secret live here.
pub trait Store {
    /// Reads a file of the store.
    fn load(&self, name: &str) -> Option<Vec<u8>>;
    /// Replaces a file of the store atomically.
    fn save(&mut self, name: &str, contents: &[u8]) -> std::io::Result<()>;
}

/// A [`Store`] in a directory.
#[derive(Clone, Debug)]
pub struct DirStore(pub std::path::PathBuf);

/// Whether a store name is a plain relative path of safe components.
pub fn store_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name.split('/').all(|c| {
            !c.is_empty()
                && !c.starts_with('.')
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

impl Store for DirStore {
    fn load(&self, name: &str) -> Option<Vec<u8>> {
        if !store_name_ok(name) {
            return None;
        }
        let p = self.0.join(name);
        let f = std::fs::File::open(p).ok()?;
        let mut v = Vec::new();
        f.take(16 << 20).read_to_end(&mut v).ok()?;
        Some(v)
    }

    fn save(&mut self, name: &str, contents: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        if !store_name_ok(name) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "bad store name",
            ));
        }
        let p = self.0.join(name);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = p.with_extension(format!("tmp{}", std::process::id()));
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(contents)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &p)
    }
}

/// A store in memory (tests; and the fallback when the data directory is
/// unusable).
#[derive(Clone, Debug, Default)]
pub struct MemStore(pub std::collections::BTreeMap<String, Vec<u8>>);

impl Store for MemStore {
    fn load(&self, name: &str) -> Option<Vec<u8>> {
        self.0.get(name).cloned()
    }

    fn save(&mut self, name: &str, contents: &[u8]) -> std::io::Result<()> {
        self.0.insert(name.to_owned(), contents.to_vec());
        Ok(())
    }
}

/// The capabilities the host granted, as the plugin uses them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grants {
    /// `fs.read` globs.
    pub read: Vec<String>,
    /// `fs.write` globs.
    pub write: Vec<String>,
    /// `process.spawn` programs.
    pub spawn: Vec<String>,
    /// `pane.open:` executables.
    pub pane_open: Vec<String>,
    /// Every capability string as granted.
    pub all: Vec<String>,
}

impl Grants {
    /// From the granted manifest strings (`fs.read:~/.ssh/config,...`).
    pub fn parse(granted: &[String]) -> Self {
        let mut g = Self {
            all: granted.to_vec(),
            ..Self::default()
        };
        for c in granted {
            let list = |rest: &str| -> Vec<String> {
                rest.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            };
            if let Some(r) = c.strip_prefix("fs.read:") {
                g.read.extend(list(r));
            } else if let Some(r) = c.strip_prefix("fs.write:") {
                g.write.extend(list(r));
            } else if let Some(r) = c.strip_prefix("process.spawn:") {
                g.spawn.extend(list(r));
            } else if let Some(r) = c.strip_prefix("pane.open:") {
                g.pane_open.extend(list(r));
            }
        }
        g
    }

    /// Whether a capability without arguments is granted.
    pub fn has(&self, cap: &str) -> bool {
        self.all.iter().any(|c| c == cap)
    }

    /// Whether the plugin may spawn `program`.
    pub fn may_spawn(&self, program: &str) -> bool {
        self.spawn.iter().any(|p| p == program)
    }

    fn check(globs: &[String], path: &str) -> Option<bool> {
        let p = crate::glob::normalise(path)?;
        let home_rel = p.starts_with('~');
        let mut comparable = false;
        for g in globs {
            if g.starts_with('~') == home_rel {
                comparable = true;
                // Both sides in the same lexical form: a grant written
                // `//./pipe/<name>` (a Windows agent pipe) normalises as the
                // path does.
                let g = crate::glob::normalise(g).unwrap_or_else(|| g.clone());
                if crate::glob::grant_matches(&g, &p) {
                    return Some(true);
                }
            }
        }
        // A `~` path against absolute globs (or the reverse) cannot be
        // decided without knowing the home directory: ask the broker.
        if comparable || globs.is_empty() {
            Some(false)
        } else {
            None
        }
    }

    /// `Some(true)`: granted for reading; `Some(false)`: certainly not (the
    /// plugin does not even ask); `None`: only the broker can tell.
    pub fn may_read(&self, path: &str) -> Option<bool> {
        if crate::glob::normalise(path).is_none() {
            return Some(false);
        }
        Self::check(&self.read, path)
    }

    /// Whether some `fs.read` glob names entries of directory `dir` (a
    /// listing could find anything readable there).
    pub fn may_list(&self, dir: &str) -> Option<bool> {
        let parents: Vec<String> = self
            .read
            .iter()
            .filter_map(|g| g.rsplit_once(['/', '\\']).map(|(p, _)| p.to_owned()))
            .collect();
        if crate::glob::normalise(dir).is_none() {
            return Some(false);
        }
        Self::check(&parents, dir)
    }

    /// As [`Self::may_read`] for writing.
    pub fn may_write(&self, path: &str) -> Option<bool> {
        if crate::glob::normalise(path).is_none() {
            return Some(false);
        }
        Self::check(&self.write, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_parse_and_check() {
        let g = Grants::parse(&[
            "fs.read:~/.ssh/config,~/.ssh/config.d/*".into(),
            "fs.write:~/.ssh/config.d/x.conf".into(),
            "process.spawn:ssh,ssh-keygen".into(),
            "agent.sock".into(),
        ]);
        assert_eq!(g.may_read("~/.ssh/config"), Some(true));
        assert_eq!(g.may_read("~/.ssh/config.d/a"), Some(true));
        assert_eq!(g.may_read("~/.ssh/id_ed25519"), Some(false));
        assert_eq!(g.may_read("~/.ssh/../.ssh/config"), Some(true));
        assert_eq!(g.may_read("~/../etc/passwd"), Some(false));
        assert_eq!(g.may_read("/etc/ssh/ssh_config"), None);
        assert_eq!(g.may_write("~/.ssh/config"), Some(false));
        assert!(g.may_spawn("ssh-keygen") && !g.may_spawn("sh"));
        assert!(g.has("agent.sock"));
        assert!(store_name_ok("backups/1-config.bak"));
        assert!(!store_name_ok("../x") && !store_name_ok("a/.b") && !store_name_ok(""));
    }

    /// A grant of the Windows agent pipe matches the pipe's path (both
    /// sides are compared normalised).
    #[test]
    fn agent_pipe_grant_matches() {
        let g = Grants::parse(&["fs.read:~/.ssh/config,//./pipe/openssh-ssh-agent".into()]);
        assert_eq!(g.may_read("//./pipe/openssh-ssh-agent"), Some(true));
        assert_eq!(g.may_read("//./pipe/other"), Some(false));
    }
}
