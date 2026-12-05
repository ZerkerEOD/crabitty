//! Rust shapes of the API 1.5 types the service RPC carries (the world
//! `service-ext5`: interfaces `fs2` and `processes` of
//! `crates/plugin-api/wit/service.wit`), and the two calls on
//! [`PluginConn`] for a service plugin written in Rust. Field order follows
//! the WIT exactly; the encoding is [`crate::value`]; `WIRE.md` 5.8 lists
//! the functions.
//!
//! Nothing here changes the frames, the control channel or
//! [`crate::PROTOCOL_VERSION`]: a new function is a new name (WIRE.md 8).

use crate::api::WitError;
use crate::call::Response;
use crate::client::PluginConn;
use crate::value::{Reader, Value, ValueError};

/// Function names of API 1.5 (`<interface>.<function>`, as in the WIT).
pub mod names {
    /// `fs2.list-dir-timed` (plugin → host).
    pub const FS2_LIST_DIR_TIMED: &str = "fs2.list-dir-timed";
    /// `processes.list-running` (plugin → host).
    pub const PROCESSES_LIST_RUNNING: &str = "processes.list-running";

    /// The host functions a service may call in API 1.5 (WIRE.md 5.8), in
    /// WIT order.
    pub const HOST: &[&str] = &[FS2_LIST_DIR_TIMED, PROCESSES_LIST_RUNNING];
}

/// `fs2.dir-entry`: one entry of a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// `name`.
    pub name: String,
    /// `is-folder`.
    pub is_folder: bool,
    /// `size`, bytes.
    pub size: u64,
    /// `modified-ms`, milliseconds since the Unix epoch.
    pub modified_ms: u64,
}

impl Value for DirEntry {
    fn encode(&self, w: &mut Vec<u8>) {
        self.name.encode(w);
        self.is_folder.encode(w);
        self.size.encode(w);
        self.modified_ms.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            name: r.string()?,
            is_folder: r.bool()?,
            size: r.u64()?,
            modified_ms: r.u64()?,
        })
    }
}

/// `processes.process-info`: one running program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessInfo {
    /// `pid`.
    pub pid: u32,
    /// `parent`: 0 when it has none or it cannot be read.
    pub parent: u32,
    /// `started`, in the system's own unit (the WIT says which); 0 when
    /// unknown.
    pub started: u64,
    /// `cwd`.
    pub cwd: Option<String>,
    /// `name`: the declared name it matched.
    pub name: String,
    /// `ancestors`: its parents, nearest first.
    pub ancestors: Vec<u32>,
}

impl Value for ProcessInfo {
    fn encode(&self, w: &mut Vec<u8>) {
        self.pid.encode(w);
        self.parent.encode(w);
        self.started.encode(w);
        self.cwd.encode(w);
        self.name.encode(w);
        self.ancestors.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            pid: r.u32()?,
            parent: r.u32()?,
            started: r.u64()?,
            cwd: Option::<String>::decode(r)?,
            name: r.string()?,
            ancestors: Vec::<u32>::decode(r)?,
        })
    }
}

/// Arguments of `fs2.list-dir-timed`.
pub type ListDirTimedArgs = (String,);
/// Result of `fs2.list-dir-timed`.
pub type ListDirTimedResult = Result<Vec<DirEntry>, WitError>;
/// Arguments of `processes.list-running`.
pub type ListRunningArgs = (Vec<String>,);
/// Result of `processes.list-running`.
pub type ListRunningResult = Result<Vec<ProcessInfo>, WitError>;

/// A call's result from its response: the channel's or the host's failure
/// to run it, and an answer that does not decode, become
/// [`WitError::Other`] naming the function.
fn result<T: Value>(name: &str, reply: Result<Response, String>) -> Result<T, WitError> {
    match reply {
        Ok(Response::Returned(b)) => match Result::<T, WitError>::from_bytes(&b) {
            Ok(r) => r,
            Err(e) => Err(WitError::Other(format!("{name}: {e}"))),
        },
        Ok(Response::Failed(m)) => Err(WitError::Other(format!("{name}: {m}"))),
        Err(m) => Err(WitError::Other(format!("{name}: {m}"))),
    }
}

impl PluginConn {
    /// `fs2.list-dir-timed`: the entries of a granted folder, newest first,
    /// at most 4096 (the newest of all). Capability: `fs.read:<dir>/<pattern>`.
    ///
    /// # Errors
    /// The host's answer (`denied`, `invalid`, an I/O failure as `other`),
    /// or [`WitError::Other`] when the call could not be made.
    pub fn list_dir_timed(&mut self, path: &str) -> Result<Vec<DirEntry>, WitError> {
        let args: ListDirTimedArgs = (path.to_owned(),);
        let reply = self
            .call(names::FS2_LIST_DIR_TIMED, &args.to_bytes())
            .map(|(r, _)| r)
            .map_err(|e| e.to_string());
        result(names::FS2_LIST_DIR_TIMED, reply)
    }

    /// `processes.list-running`: the running programs of the host's
    /// account that match `wanted` (empty: every name the plugin
    /// declared), at most 256. Capability: `processes.list:<name>,...`
    /// naming each of `wanted`.
    ///
    /// # Errors
    /// The host's answer (`denied`, `limited` beyond 4 calls a second,
    /// `unsupported`), or [`WitError::Other`] when the call could not be
    /// made.
    pub fn list_processes(&mut self, wanted: &[String]) -> Result<Vec<ProcessInfo>, WitError> {
        let args: ListRunningArgs = (wanted.to_vec(),);
        let reply = self
            .call(names::PROCESSES_LIST_RUNNING, &args.to_bytes())
            .map(|(r, _)| r)
            .map_err(|e| e.to_string());
        result(names::PROCESSES_LIST_RUNNING, reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt<T: Value + PartialEq + std::fmt::Debug>(v: T) {
        let b = v.to_bytes();
        assert_eq!(T::from_bytes(&b).unwrap(), v);
    }

    /// Broken, a field would be written out of the WIT's order, a value
    /// would not come back as it went, or a malformed answer would be
    /// accepted.
    #[test]
    fn round_trips_layouts_and_refusals() {
        let e = DirEntry {
            name: "a.jsonl".into(),
            is_folder: false,
            size: 300,
            modified_ms: 1,
        };
        rt(e.clone());
        assert_eq!(
            e.to_bytes(),
            [
                7, b'a', b'.', b'j', b's', b'o', b'n', b'l', 0, 0xac, 0x02, 1
            ]
        );
        rt::<ListDirTimedResult>(Ok(vec![e]));
        rt::<ListDirTimedResult>(Err(WitError::Denied("fs.read".into())));
        let p = ProcessInfo {
            pid: 4321,
            parent: 7,
            started: u64::MAX,
            cwd: Some("/home/u/work".into()),
            name: "claude".into(),
            ancestors: vec![7, 1],
        };
        rt(p.clone());
        rt(ProcessInfo {
            cwd: None,
            ancestors: Vec::new(),
            ..p.clone()
        });
        rt::<ListRunningResult>(Ok(vec![p]));
        rt::<ListRunningResult>(Err(WitError::Limited));
        rt::<ListRunningArgs>((vec!["claude".into(), "codex".into()],));
        assert_eq!(
            ProcessInfo {
                pid: 1,
                parent: 2,
                started: 3,
                cwd: None,
                name: "x".into(),
                ancestors: vec![2],
            }
            .to_bytes(),
            [1, 2, 3, 0, 1, b'x', 1, 2]
        );
        // A `bool` other than 0 or 1, an option tag other than 0 or 1,
        // truncation and trailing bytes are refused.
        assert!(DirEntry::from_bytes(&[1, b'a', 2, 0, 0]).is_err());
        assert!(ProcessInfo::from_bytes(&[1, 2, 3, 2, 1, b'x', 0]).is_err());
        assert!(ProcessInfo::from_bytes(&[1, 2, 3, 0, 1, b'x']).is_err());
        assert!(ProcessInfo::from_bytes(&[1, 2, 3, 0, 1, b'x', 0, 0]).is_err());
        assert!(
            names::HOST
                .iter()
                .all(|n| n.starts_with("fs2.") || n.starts_with("processes."))
        );
    }

    /// Broken, a failed or malformed reply would read as an empty answer
    /// instead of an error naming the function.
    #[test]
    fn failures_become_errors_that_name_the_function() {
        let ok: ListRunningResult = Ok(Vec::new());
        assert_eq!(
            result::<Vec<ProcessInfo>>(
                names::PROCESSES_LIST_RUNNING,
                Ok(Response::Returned(ok.to_bytes()))
            ),
            Ok(Vec::new())
        );
        let r = result::<Vec<ProcessInfo>>(
            names::PROCESSES_LIST_RUNNING,
            Ok(Response::Failed(
                "unknown function processes.list-running".into(),
            )),
        );
        assert!(
            matches!(r, Err(WitError::Other(m)) if m.starts_with("processes.list-running: unknown"))
        );
        let r = result::<Vec<DirEntry>>(
            names::FS2_LIST_DIR_TIMED,
            Ok(Response::Returned(vec![0, 1])),
        );
        assert!(
            matches!(r, Err(WitError::Other(m)) if m.starts_with("fs2.list-dir-timed: bad payload"))
        );
        let r = result::<Vec<DirEntry>>(names::FS2_LIST_DIR_TIMED, Err("channel closed".into()));
        assert_eq!(
            r,
            Err(WitError::Other("fs2.list-dir-timed: channel closed".into()))
        );
    }
}
