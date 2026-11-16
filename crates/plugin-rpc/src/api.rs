//! Rust shapes of the WIT types the service RPC carries in Phase 4: the
//! brokered `fs` and `process` interfaces (`wit/service.wit`), the shared
//! `error` variant (`wit/types.wit`) and the `guest` exports a service
//! answers (`wit/worlds.wit`). Field order and case order follow the WIT
//! exactly; the encoding is [`crate::value`]. Calls of the other `plugin`
//! world interfaces use the same envelope and are added with the host's
//! implementation of them.

use crate::value::{Bytes, Reader, Value, ValueError, Writer};

/// Function names (`<interface>.<function>`, as in the WIT).
pub mod names {
    /// `fs.open`.
    pub const FS_OPEN: &str = "fs.open";
    /// `fs.stat`.
    pub const FS_STAT: &str = "fs.stat";
    /// `fs.replace`.
    pub const FS_REPLACE: &str = "fs.replace";
    /// `process.run`.
    pub const PROCESS_RUN: &str = "process.run";
    /// `fs.list-dir` (added in the final Phase 4 integration).
    pub const FS_LIST_DIR: &str = "fs.list-dir";
    /// `fs.replace-if` (added in the final Phase 4 integration).
    pub const FS_REPLACE_IF: &str = "fs.replace-if";
    /// `process.has-askpass` (added in the final Phase 4 integration).
    pub const PROCESS_HAS_ASKPASS: &str = "process.has-askpass";
    /// `guest.activate`.
    pub const GUEST_ACTIVATE: &str = "guest.activate";
    /// `guest.deactivate`.
    pub const GUEST_DEACTIVATE: &str = "guest.deactivate";
    /// `guest.run-action`.
    pub const GUEST_RUN_ACTION: &str = "guest.run-action";
    /// `guest.on-events`.
    pub const GUEST_ON_EVENTS: &str = "guest.on-events";
    /// `guest.on-timer`.
    pub const GUEST_ON_TIMER: &str = "guest.on-timer";
    /// `guest.on-ui`.
    pub const GUEST_ON_UI: &str = "guest.on-ui";
    /// `guest.save-state`.
    pub const GUEST_SAVE_STATE: &str = "guest.save-state";
    /// `links.on-uri` (optional export).
    pub const LINKS_ON_URI: &str = "links.on-uri";

    /// The host functions of the `plugin` world a service may call besides
    /// `fs` and `process` (WIRE.md 5.4), in WIT order.
    pub const PLUGIN_WORLD: &[&str] = &[
        "log.write",
        "terminal.list-panes",
        "terminal.pane",
        "terminal.read-rows",
        "terminal.send-text",
        "terminal.open",
        "terminal.focus",
        "profiles.set-profiles",
        "events.subscribe",
        "ui.notify",
        "ui.set-status",
        "ui.open-prompt",
        "ui.close-prompt",
        "ui.show-text-panel",
        "ui.show-list-panel",
        "ui.show-form-panel",
        "ui.close-panel",
        "ui.choose-file",
        "palette.set-entries",
        "storage.get",
        "storage.set",
        "storage.delete",
        "storage.keys",
        "storage.read-file",
        "storage.write-file",
        "storage.append-file",
        "storage.remove",
        "storage.list-dir",
        "files.read",
        "files.write",
        "secrets.get",
        "secrets.set",
        "secrets.delete",
        "net.fetch",
        "clipboard.write-text",
        "clipboard.read-text",
        "timers.start",
        "timers.cancel",
        "settings.get-all",
    ];
}

/// `types.error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WitError {
    /// `denied(string)`: the capability's name.
    Denied(String),
    /// `invalid(string)`.
    Invalid(String),
    /// `gone`.
    Gone,
    /// `limited`.
    Limited,
    /// `quota`.
    Quota,
    /// `cancelled`.
    Cancelled,
    /// `unsupported(string)`.
    Unsupported(String),
    /// `other(string)`.
    Other(String),
}

impl std::fmt::Display for WitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(c) => write!(f, "denied: needs {c}"),
            Self::Invalid(m) => write!(f, "invalid: {m}"),
            Self::Gone => f.write_str("gone"),
            Self::Limited => f.write_str("limited"),
            Self::Quota => f.write_str("quota"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Unsupported(m) => write!(f, "unsupported: {m}"),
            Self::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for WitError {}

impl Value for WitError {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Denied(s) => {
                w.uleb(0);
                w.string(s);
            }
            Self::Invalid(s) => {
                w.uleb(1);
                w.string(s);
            }
            Self::Gone => w.uleb(2),
            Self::Limited => w.uleb(3),
            Self::Quota => w.uleb(4),
            Self::Cancelled => w.uleb(5),
            Self::Unsupported(s) => {
                w.uleb(6);
                w.string(s);
            }
            Self::Other(s) => {
                w.uleb(7);
                w.string(s);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(8)? {
            0 => Self::Denied(r.string()?),
            1 => Self::Invalid(r.string()?),
            2 => Self::Gone,
            3 => Self::Limited,
            4 => Self::Quota,
            5 => Self::Cancelled,
            6 => Self::Unsupported(r.string()?),
            _ => Self::Other(r.string()?),
        })
    }
}

/// `fs.open-mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// `read`.
    Read,
    /// `write`: create or truncate.
    Write,
    /// `append`.
    Append,
}

impl Value for OpenMode {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::Read => 0,
            Self::Write => 1,
            Self::Append => 2,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::Read,
            1 => Self::Write,
            _ => Self::Append,
        })
    }
}

/// `types.key-value`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyValue {
    /// `key`.
    pub key: String,
    /// `value`.
    pub value: String,
}

impl Value for KeyValue {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.key);
        w.string(&self.value);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            key: r.string()?,
            value: r.string()?,
        })
    }
}

/// `process.command`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    /// `program`: a basename on the allow-list.
    pub program: String,
    /// `args`.
    pub args: Vec<String>,
    /// `env`.
    pub env: Vec<KeyValue>,
    /// `stdin`.
    pub stdin: Vec<u8>,
    /// `timeout-ms`.
    pub timeout_ms: u32,
}

impl Value for Command {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.program);
        self.args.encode(w);
        self.env.encode(w);
        w.bytes(&self.stdin);
        self.timeout_ms.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            program: r.string()?,
            args: Vec::decode(r)?,
            env: Vec::decode(r)?,
            stdin: r.bytes()?,
            timeout_ms: r.u32()?,
        })
    }
}

/// `process.output`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// `code`.
    pub code: Option<i32>,
    /// `stdout`.
    pub stdout: Vec<u8>,
    /// `stderr`.
    pub stderr: Vec<u8>,
    /// `timed-out`.
    pub timed_out: bool,
}

impl Value for Output {
    fn encode(&self, w: &mut Vec<u8>) {
        self.code.encode(w);
        w.bytes(&self.stdout);
        w.bytes(&self.stderr);
        w.bool(self.timed_out);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            code: Option::decode(r)?,
            stdout: r.bytes()?,
            stderr: r.bytes()?,
            timed_out: r.bool()?,
        })
    }
}

/// `guest.activation`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Activation {
    /// `reason`.
    pub reason: String,
    /// `api-version`.
    pub api_version: String,
    /// `host-version`.
    pub host_version: String,
    /// `granted`.
    pub granted: Vec<String>,
    /// `restored-state`.
    pub restored_state: Option<Bytes>,
}

impl Value for Activation {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.reason);
        w.string(&self.api_version);
        w.string(&self.host_version);
        self.granted.encode(w);
        self.restored_state.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            reason: r.string()?,
            api_version: r.string()?,
            host_version: r.string()?,
            granted: Vec::decode(r)?,
            restored_state: Option::decode(r)?,
        })
    }
}

/// `guest.action-context`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActionContext {
    /// `window`.
    pub window: Option<u64>,
    /// `pane`.
    pub pane: Option<u64>,
}

impl Value for ActionContext {
    fn encode(&self, w: &mut Vec<u8>) {
        self.window.encode(w);
        self.pane.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            window: Option::decode(r)?,
            pane: Option::decode(r)?,
        })
    }
}

/// Arguments of `fs.open`.
pub type FsOpenArgs = (String, OpenMode);
/// Result of `fs.open`.
pub type FsOpenResult = Result<u32, WitError>;
/// Arguments of `fs.stat`.
pub type FsStatArgs = (String,);
/// Result of `fs.stat`: size, modified (ms), is-directory.
pub type FsStatResult = Result<(u64, u64, bool), WitError>;
/// Arguments of `fs.replace`.
pub type FsReplaceArgs = (String, Bytes);
/// Result of `fs.replace`.
pub type FsReplaceResult = Result<(), WitError>;
/// Arguments of `fs.list-dir`.
pub type FsListArgs = (String,);
/// Result of `fs.list-dir`: the names, sorted.
pub type FsListResult = Result<Vec<String>, WitError>;
/// Arguments of `fs.replace-if`: path, contents, expected SHA-256 of the
/// current file (64 lower-case hex digits; empty: the file must not exist).
pub type FsReplaceIfArgs = (String, Bytes, String);
/// Result of `fs.replace-if`: `false` when the file was not as expected
/// (nothing written).
pub type FsReplaceIfResult = Result<bool, WitError>;
/// Arguments of `process.run`.
pub type ProcessRunArgs = (Command,);
/// Result of `process.run`.
pub type ProcessRunResult = Result<Output, WitError>;
/// Arguments of `guest.activate`.
pub type ActivateArgs = (Activation,);
/// Result of `guest.activate` and `guest.run-action`.
pub type GuestResult = Result<(), String>;
/// Arguments of `guest.run-action`.
pub type RunActionArgs = (String, Option<String>, ActionContext);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let c = Command {
            program: "ssh".into(),
            args: vec!["-G".into(), "--".into(), "host".into()],
            env: vec![KeyValue {
                key: "LANG".into(),
                value: "C".into(),
            }],
            stdin: vec![1, 2],
            timeout_ms: 5000,
        };
        assert_eq!(Command::from_bytes(&c.to_bytes()), Ok(c));
        let o: ProcessRunResult = Ok(Output {
            code: Some(-1),
            stdout: b"x".to_vec(),
            stderr: vec![],
            timed_out: false,
        });
        assert_eq!(ProcessRunResult::from_bytes(&o.to_bytes()), Ok(o));
        for e in [
            WitError::Denied("fs.read".into()),
            WitError::Invalid("x".into()),
            WitError::Gone,
            WitError::Limited,
            WitError::Quota,
            WitError::Cancelled,
            WitError::Unsupported("y".into()),
            WitError::Other("z".into()),
        ] {
            assert_eq!(WitError::from_bytes(&e.to_bytes()), Ok(e));
        }
        assert!(WitError::from_bytes(&[8]).is_err());
        assert!(OpenMode::from_bytes(&[3]).is_err());
        let a = Activation {
            reason: "onStartupFinished".into(),
            api_version: "1.0.0-draft.1".into(),
            host_version: "0.0.0".into(),
            granted: vec!["fs.read:~/.ssh/*".into()],
            restored_state: Some(Bytes(vec![9])),
        };
        assert_eq!(Activation::from_bytes(&a.to_bytes()), Ok(a));
    }
}
