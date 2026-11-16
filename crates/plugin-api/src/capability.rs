//! Capabilities (spec 7.1): deny by default, declared in the manifest,
//! granted per the table in [`Capability::grant`].
//!
//! Manifest syntax: a name, optionally `:` and a comma-separated scope
//! (`process.spawn:ssh,ssh-keygen`, `fs.read:~/.ssh/config`,
//! `net:https://api.example.com/*`). The same name may appear more than
//! once; scopes are merged.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::manifest::PluginKind;
use crate::trust::TrustLevel;

/// Longest capability string in a manifest.
pub const MAX_CAPABILITY: usize = 512;
/// Most scope entries of one capability.
pub const MAX_SCOPE_ENTRIES: usize = 32;

/// One capability with its scope.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Capability {
    /// `ui.notify`: desktop notifications through the core's policy.
    UiNotify,
    /// `ui.status`: the status items the manifest declares.
    UiStatus,
    /// `ui.prompt`: confirm, text and pick prompts.
    UiPrompt,
    /// `ui.panel`: the panels the manifest declares.
    UiPanel,
    /// `ui.file-dialog`: ask the user for a file; access to that file only.
    UiFileDialog,
    /// `clipboard.write`.
    ClipboardWrite,
    /// `clipboard.read`: asks at first use in each session.
    ClipboardRead,
    /// `terminal.info`: panes, titles, directories, foreground process
    /// names, focus; pane lifecycle and bell events.
    TerminalInfo,
    /// `terminal.commands`: finished commands with their command lines
    /// (high risk).
    TerminalCommands,
    /// `scrollback.read`: pane text and output lines (high risk, indicator).
    ScrollbackRead,
    /// `terminal.record`: raw output of panes the user switched recording
    /// on for, with timing; never input (high risk, indicator).
    TerminalRecord,
    /// `pty.write`: typing into panes this plugin opened; `pty.write:any`
    /// into any pane (high risk, indicator).
    PtyWrite {
        /// `pty.write:any`.
        any: bool,
    },
    /// `pane.open` (profiles only) or `pane.open:<executables>` (also
    /// explicit argv with these executable basenames).
    PaneOpen {
        /// Executable basenames.
        executables: Vec<String>,
    },
    /// `profiles`: contribute dynamic profiles (needs `pane.open:<exe>`).
    Profiles,
    /// `secrets`: this plugin's entries in the OS keychain.
    Secrets,
    /// `net:<patterns>`: host-mediated HTTPS to matching URLs.
    Net {
        /// URL patterns (`https://host/path*`).
        patterns: Vec<String>,
    },
    /// `fs.read:<globs>` (service tier): brokered reads.
    FsRead {
        /// Path globs (`~` = home directory).
        globs: Vec<String>,
    },
    /// `fs.write:<globs>` (service tier): brokered writes.
    FsWrite {
        /// Path globs.
        globs: Vec<String>,
    },
    /// `process.spawn:<programs>` (service tier): the host runs these
    /// programs for the plugin with checked arguments.
    ProcessSpawn {
        /// Program basenames.
        programs: Vec<String>,
    },
    /// `agent.sock` (service tier): programs the host spawns for this
    /// plugin may use the user's SSH agent. The plugin never gets the
    /// socket.
    AgentSock,
}

/// How dangerous a capability is (shown at install; drives prompts).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Risk {
    /// UI contributions.
    Low,
    /// Reads metadata, uses the network or the keychain.
    Medium,
    /// Sees terminal content or types into it, or touches files and
    /// programs outside the plugin: shown with an indicator while in use.
    High,
}

/// How a capability is granted (spec 7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GrantMode {
    /// Granted by the declaration; listed at install.
    Declared,
    /// Listed at install; the install consent grants it.
    Install,
    /// Confirmed individually at install (its own checkbox).
    Individual,
    /// Asked when first used, each session.
    FirstUse,
    /// Never granted at this trust level or tier.
    Never,
}

/// A capability string that does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityError(pub String);

impl fmt::Display for CapabilityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CapabilityError {}

impl Capability {
    /// Parses one manifest capability string.
    pub fn parse(s: &str) -> Result<Self, CapabilityError> {
        let err =
            |why: &str| CapabilityError(format!("capability {:?}: {why}", crate::id::clip(s)));
        if s.is_empty() || s.len() > MAX_CAPABILITY {
            return Err(err("must be 1 to 512 bytes"));
        }
        if s.chars().any(char::is_control) {
            return Err(err("control characters"));
        }
        let (name, scope) = match s.split_once(':') {
            Some((n, sc)) => (n, Some(sc)),
            None => (s, None),
        };
        let list = |sc: Option<&str>| -> Result<Vec<String>, CapabilityError> {
            let sc = sc.ok_or_else(|| err("needs a scope after ':'"))?;
            let items: Vec<String> = sc.split(',').map(|p| p.trim().to_owned()).collect();
            if items.is_empty()
                || items.len() > MAX_SCOPE_ENTRIES
                || items.iter().any(String::is_empty)
            {
                return Err(err("scope: 1 to 32 non-empty comma-separated entries"));
            }
            Ok(items)
        };
        let names = |sc: Option<&str>| -> Result<Vec<String>, CapabilityError> {
            let items = list(sc)?;
            if items.iter().any(|p| {
                p.len() > 64
                    || !p
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
                    || p.starts_with('.')
            }) {
                return Err(err("program names are basenames of [A-Za-z0-9._-]"));
            }
            Ok(items)
        };
        let none = |c: Capability| match scope {
            None => Ok(c),
            Some(_) => Err(err("takes no scope")),
        };
        match name {
            "ui.notify" => none(Self::UiNotify),
            "ui.status" => none(Self::UiStatus),
            "ui.prompt" => none(Self::UiPrompt),
            "ui.panel" => none(Self::UiPanel),
            "ui.file-dialog" => none(Self::UiFileDialog),
            "clipboard.write" => none(Self::ClipboardWrite),
            "clipboard.read" => none(Self::ClipboardRead),
            "terminal.info" => none(Self::TerminalInfo),
            "terminal.commands" => none(Self::TerminalCommands),
            "scrollback.read" => none(Self::ScrollbackRead),
            "terminal.record" => none(Self::TerminalRecord),
            "profiles" => none(Self::Profiles),
            "secrets" => none(Self::Secrets),
            "agent.sock" => none(Self::AgentSock),
            "pty.write" => match scope {
                None => Ok(Self::PtyWrite { any: false }),
                Some("any") => Ok(Self::PtyWrite { any: true }),
                Some(_) => Err(err("the only scope is `any`")),
            },
            "pane.open" => Ok(Self::PaneOpen {
                executables: match scope {
                    None => Vec::new(),
                    s => names(s)?,
                },
            }),
            "net" => Ok(Self::Net {
                patterns: list(scope)?,
            }),
            "fs.read" => Ok(Self::FsRead {
                globs: list(scope)?,
            }),
            "fs.write" => Ok(Self::FsWrite {
                globs: list(scope)?,
            }),
            "process.spawn" => Ok(Self::ProcessSpawn {
                programs: names(scope)?,
            }),
            _ => Err(err("unknown capability")),
        }
    }

    /// The name without scope, as written before `:`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::UiNotify => "ui.notify",
            Self::UiStatus => "ui.status",
            Self::UiPrompt => "ui.prompt",
            Self::UiPanel => "ui.panel",
            Self::UiFileDialog => "ui.file-dialog",
            Self::ClipboardWrite => "clipboard.write",
            Self::ClipboardRead => "clipboard.read",
            Self::TerminalInfo => "terminal.info",
            Self::TerminalCommands => "terminal.commands",
            Self::ScrollbackRead => "scrollback.read",
            Self::TerminalRecord => "terminal.record",
            Self::PtyWrite { .. } => "pty.write",
            Self::PaneOpen { .. } => "pane.open",
            Self::Profiles => "profiles",
            Self::Secrets => "secrets",
            Self::Net { .. } => "net",
            Self::FsRead { .. } => "fs.read",
            Self::FsWrite { .. } => "fs.write",
            Self::ProcessSpawn { .. } => "process.spawn",
            Self::AgentSock => "agent.sock",
        }
    }

    /// Its risk class (spec 7.1 table).
    pub fn risk(&self) -> Risk {
        match self {
            Self::UiNotify
            | Self::UiStatus
            | Self::UiPrompt
            | Self::UiPanel
            | Self::UiFileDialog
            | Self::ClipboardWrite => Risk::Low,
            Self::TerminalInfo
            | Self::PaneOpen { .. }
            | Self::Profiles
            | Self::Secrets
            | Self::Net { .. } => Risk::Medium,
            Self::ClipboardRead
            | Self::TerminalCommands
            | Self::ScrollbackRead
            | Self::TerminalRecord
            | Self::PtyWrite { .. }
            | Self::FsRead { .. }
            | Self::FsWrite { .. }
            | Self::ProcessSpawn { .. }
            | Self::AgentSock => Risk::High,
        }
    }

    /// Only service-tier plugins may hold it (brokered by the host; ADR
    /// 0114).
    pub fn service_only(&self) -> bool {
        matches!(
            self,
            Self::FsRead { .. }
                | Self::FsWrite { .. }
                | Self::ProcessSpawn { .. }
                | Self::AgentSock
        )
    }

    /// Shown with a visible indicator while in use (owner spec 5.6).
    pub fn has_indicator(&self) -> bool {
        matches!(
            self,
            Self::ScrollbackRead
                | Self::PtyWrite { .. }
                | Self::TerminalCommands
                | Self::TerminalRecord
        )
    }

    /// How this capability is granted to a plugin of `kind` at `trust`
    /// (spec 7.2). The safe default for every case the owner has not
    /// decided: deny.
    pub fn grant(&self, trust: TrustLevel, kind: PluginKind) -> GrantMode {
        use GrantMode::*;
        use TrustLevel as T;
        if self.service_only() && kind != PluginKind::Service {
            return Never;
        }
        if matches!(self, Self::ClipboardRead) {
            return if trust == T::Bundled {
                Declared
            } else {
                FirstUse
            };
        }
        match (trust, self.risk()) {
            (T::Bundled, _) => Declared,
            (T::Trusted, Risk::Low | Risk::Medium) => Install,
            (T::Trusted, Risk::High) => Individual,
            // Spawning programs, the agent and writing into any pane stay
            // with bundled and endorsed plugins until the owner decides
            // otherwise (spec 7.2, owner spec 13 items 6 and 7).
            (T::Signed | T::Unsigned, _)
                if matches!(
                    self,
                    Self::ProcessSpawn { .. } | Self::AgentSock | Self::PtyWrite { any: true }
                ) =>
            {
                Never
            }
            (T::Signed | T::Unsigned, Risk::Low) => Install,
            (T::Signed | T::Unsigned, Risk::Medium | Risk::High) => Individual,
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scope = match self {
            Self::PtyWrite { any: true } => vec!["any".to_owned()],
            Self::PaneOpen { executables: v }
            | Self::Net { patterns: v }
            | Self::FsRead { globs: v }
            | Self::FsWrite { globs: v }
            | Self::ProcessSpawn { programs: v } => v.clone(),
            _ => Vec::new(),
        };
        if scope.is_empty() {
            f.write_str(self.name())
        } else {
            write!(f, "{}:{}", self.name(), scope.join(","))
        }
    }
}

impl Serialize for Capability {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Capability {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for s in [
            "ui.notify",
            "pty.write",
            "pty.write:any",
            "pane.open",
            "pane.open:ssh,mosh",
            "net:https://api.example.com/*",
            "fs.read:~/.ssh/config",
            "process.spawn:ssh,ssh-keygen,ssh-add",
            "agent.sock",
        ] {
            assert_eq!(Capability::parse(s).unwrap().to_string(), s);
        }
    }

    #[test]
    fn rejects() {
        for s in [
            "",
            "ui.notify:x",
            "pty.write:some",
            "net",
            "net:",
            "process.spawn:../bin/sh",
            "process.spawn:a b",
            "fs.read:a,,b",
            "unknown",
            "ui.notify\n",
        ] {
            assert!(Capability::parse(s).is_err(), "{s:?}");
        }
    }

    #[test]
    fn grants() {
        let spawn = Capability::parse("process.spawn:ssh").unwrap();
        assert_eq!(
            spawn.grant(TrustLevel::Bundled, PluginKind::Service),
            GrantMode::Declared
        );
        assert_eq!(
            spawn.grant(TrustLevel::Unsigned, PluginKind::Service),
            GrantMode::Never
        );
        assert_eq!(
            spawn.grant(TrustLevel::Bundled, PluginKind::Component),
            GrantMode::Never
        );
        let read = Capability::ScrollbackRead;
        assert_eq!(
            read.grant(TrustLevel::Trusted, PluginKind::Component),
            GrantMode::Individual
        );
        assert_eq!(
            Capability::ClipboardRead.grant(TrustLevel::Trusted, PluginKind::Component),
            GrantMode::FirstUse
        );
        assert_eq!(
            Capability::UiNotify.grant(TrustLevel::Unsigned, PluginKind::Component),
            GrantMode::Install
        );
    }
}
