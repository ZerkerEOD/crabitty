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
    /// `events.read:<patterns>` (API 1.1): bus events whose type a pattern
    /// covers (`crate::bus`). High risk when a pattern can match
    /// `command.*` or `output.*` (command lines, output excerpts).
    EventsRead {
        /// Type patterns (`command.*`, `plugin:<id>/*`, `bell`).
        patterns: Vec<String>,
    },
    /// `events.emit` (API 1.1): raise `plugin:<own id>/<name>` events, at
    /// most 10 per second.
    EventsEmit,
    /// `terminal.processes` (API 1.1, high risk): process ids of panes'
    /// programs (`sessions.pane-info2`).
    TerminalProcesses,
    /// `net.connect:<host>:<port>` (API 1.1, service tier, high risk): the
    /// host connects TCP to exactly these targets and passes the socket.
    /// Never for signed or unsigned plugins (ADR 0114 Phase 5 amendment).
    NetConnect {
        /// `host:port` targets, host lower-case (a DNS name, an IPv4
        /// literal or a bracketed IPv6 literal).
        targets: Vec<String>,
    },
    /// `plugins.capability-log` (API 1.1, high risk): the summary of every
    /// plugin's use of high-risk capabilities (`terminal2` kind
    /// `capability-use`), for audit logs. Never for signed or unsigned
    /// plugins (our choice: it shows what other plugins do).
    PluginsCapabilityLog,
    /// `windows.read` (API 1.2): the windows of this process (name, size,
    /// tabs, panes, monitor, workspace), the saved layouts by name and
    /// counts, and window events. Never a title or a folder.
    WindowsRead,
    /// `windows.manage` (API 1.2): open windows, place them, bring back the
    /// windows of the last run, apply and save the user's layouts.
    WindowsManage,
    /// `sessions.create` (API 1.2): start a detached session on the local
    /// session daemon with a profile's program.
    SessionsCreate,
    /// `ui.view` (API 1.3): show the views the manifest declares as tabs of
    /// a terminal window, drawn by the host from the plugin's answers.
    UiView,
    /// `terminal.capture` (API 1.3, high risk): the output of every command
    /// in every pane the host runs. Bundled plugins only.
    TerminalCapture,
    /// `processes.list:<names>` (API 1.5, service tier, high risk): the
    /// running programs of the host's account whose program matches one of
    /// these names: process id, parent, start time, working folder and the
    /// parent chain. Never their arguments or environment.
    ProcessesList {
        /// Program names (`claude`, `codex`), as `process.spawn` writes
        /// them.
        names: Vec<String>,
    },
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
            "processes.list" => Ok(Self::ProcessesList {
                names: names(scope)?,
            }),
            "events.read" => {
                let patterns = list(scope)?;
                if let Some(p) = patterns.iter().find(|p| !crate::bus::valid_pattern(p)) {
                    return Err(err(&format!(
                        "event pattern {:?}: 1 to 128 of a-z, 0-9, '.', '-', '_', ':', '/', \
                         '*' only last",
                        crate::id::clip(p)
                    )));
                }
                Ok(Self::EventsRead { patterns })
            }
            "events.emit" => none(Self::EventsEmit),
            "terminal.processes" => none(Self::TerminalProcesses),
            "plugins.capability-log" => none(Self::PluginsCapabilityLog),
            "windows.read" => none(Self::WindowsRead),
            "windows.manage" => none(Self::WindowsManage),
            "sessions.create" => none(Self::SessionsCreate),
            "ui.view" => none(Self::UiView),
            "terminal.capture" => none(Self::TerminalCapture),
            "net.connect" => {
                let targets = list(scope)?;
                if let Some(t) = targets.iter().find(|t| parse_target(t).is_none()) {
                    return Err(err(&format!(
                        "target {:?}: write host:port (a lower-case DNS name, an IPv4 \
                         address or [IPv6], and a port 1 to 65535)",
                        crate::id::clip(t)
                    )));
                }
                Ok(Self::NetConnect { targets })
            }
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
            Self::EventsRead { .. } => "events.read",
            Self::EventsEmit => "events.emit",
            Self::TerminalProcesses => "terminal.processes",
            Self::NetConnect { .. } => "net.connect",
            Self::PluginsCapabilityLog => "plugins.capability-log",
            Self::WindowsRead => "windows.read",
            Self::WindowsManage => "windows.manage",
            Self::SessionsCreate => "sessions.create",
            Self::UiView => "ui.view",
            Self::TerminalCapture => "terminal.capture",
            Self::ProcessesList { .. } => "processes.list",
        }
    }

    /// Its risk class (spec 7.1 table; remote-sessions spec 16.2 for the
    /// API 1.1 capabilities; window-restore spec 5.3 for API 1.2; low for
    /// `ui.view` and high for `terminal.capture` in API 1.3; high for
    /// `processes.list` in API 1.5: it tells what a person runs and where).
    pub fn risk(&self) -> Risk {
        match self {
            Self::UiNotify
            | Self::UiStatus
            | Self::UiPrompt
            | Self::UiPanel
            | Self::UiFileDialog
            | Self::ClipboardWrite
            | Self::EventsEmit
            | Self::WindowsRead
            | Self::UiView => Risk::Low,
            Self::TerminalInfo
            | Self::WindowsManage
            | Self::SessionsCreate
            | Self::PaneOpen { .. }
            | Self::Profiles
            | Self::Secrets
            | Self::Net { .. } => Risk::Medium,
            Self::EventsRead { patterns } => {
                if patterns.iter().any(|p| crate::bus::sensitive(p)) {
                    Risk::High
                } else {
                    Risk::Medium
                }
            }
            Self::ClipboardRead
            | Self::TerminalCommands
            | Self::ScrollbackRead
            | Self::TerminalRecord
            | Self::PtyWrite { .. }
            | Self::FsRead { .. }
            | Self::FsWrite { .. }
            | Self::ProcessSpawn { .. }
            | Self::AgentSock
            | Self::TerminalProcesses
            | Self::NetConnect { .. }
            | Self::PluginsCapabilityLog
            | Self::TerminalCapture
            | Self::ProcessesList { .. } => Risk::High,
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
                | Self::NetConnect { .. }
                | Self::ProcessesList { .. }
        )
    }

    /// Shown with a visible indicator while in use (owner spec 5.6). A
    /// high-risk `events.read` (command lines, output excerpts) shows it
    /// like `terminal.commands` (our choice).
    pub fn has_indicator(&self) -> bool {
        match self {
            Self::ScrollbackRead
            | Self::PtyWrite { .. }
            | Self::TerminalCommands
            | Self::TerminalRecord => true,
            Self::EventsRead { .. } => self.risk() == Risk::High,
            _ => false,
        }
    }

    /// For `events.read`: whether this grant admits a subscription to
    /// `pattern` (`crate::bus::covers`). False for every other capability.
    pub fn admits_events(&self, pattern: &str) -> bool {
        match self {
            Self::EventsRead { patterns } => {
                crate::bus::valid_pattern(pattern)
                    && patterns.iter().any(|g| crate::bus::covers(g, pattern))
            }
            _ => false,
        }
    }

    /// For `net.connect`: whether this grant admits a connection to
    /// `host:port` (the host compared case-insensitively, exactly; no
    /// wildcards). False for every other capability.
    pub fn admits_connect(&self, host: &str, port: u16) -> bool {
        match self {
            Self::NetConnect { targets } => targets
                .iter()
                .filter_map(|t| parse_target(t))
                .any(|(h, p)| p == port && h.eq_ignore_ascii_case(host)),
            _ => false,
        }
    }

    /// For `processes.list`: whether this grant names the program `name`
    /// (exactly). False for every other capability.
    pub fn admits_process(&self, name: &str) -> bool {
        match self {
            Self::ProcessesList { names } => names.iter().any(|n| n == name),
            _ => false,
        }
    }

    /// Only bundled plugins may hold it, at every other trust level it is
    /// never granted: `terminal.capture` (it sees all output of all
    /// panes).
    pub fn bundled_only(&self) -> bool {
        matches!(self, Self::TerminalCapture)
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
        if self.bundled_only() && trust != T::Bundled {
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
            // So do brokered sockets (ADR 0114 Phase 5 amendment) and the
            // summary of other plugins' capability use (our choice).
            (T::Signed | T::Unsigned, _)
                if matches!(
                    self,
                    Self::ProcessSpawn { .. }
                        | Self::AgentSock
                        | Self::PtyWrite { any: true }
                        | Self::NetConnect { .. }
                        | Self::PluginsCapabilityLog
                ) =>
            {
                Never
            }
            (T::Signed | T::Unsigned, Risk::Low) => Install,
            (T::Signed | T::Unsigned, Risk::Medium | Risk::High) => Individual,
        }
    }
}

/// Splits a `net.connect` target `host:port`. The host is a lower-case DNS
/// name (labels of `a-z`, `0-9`, `-`, not starting or ending with `-`, at
/// most 253 bytes; no wildcard), an IPv4 literal, or an IPv6 literal in
/// brackets; the port is 1 to 65535 without leading zeros. Returns the host
/// without brackets.
pub fn parse_target(t: &str) -> Option<(&str, u16)> {
    let (host, port) = t.rsplit_once(':')?;
    if port.is_empty() || port.len() > 5 || port.starts_with('0') {
        return None;
    }
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = port.parse().ok().filter(|p| *p != 0)?;
    if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        let ip: std::net::Ipv6Addr = v6.parse().ok()?;
        // Canonical lower-case text only, so grants compare exactly.
        return (ip.to_string() == v6).then_some((v6, port));
    }
    if host.contains(':') || host.is_empty() || host.len() > 253 {
        return None;
    }
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        let ip: std::net::Ipv4Addr = host.parse().ok()?;
        return (ip.to_string() == host).then_some((host, port));
    }
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    host.split('.').all(label_ok).then_some((host, port))
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scope = match self {
            Self::PtyWrite { any: true } => vec!["any".to_owned()],
            Self::PaneOpen { executables: v }
            | Self::Net { patterns: v }
            | Self::FsRead { globs: v }
            | Self::FsWrite { globs: v }
            | Self::ProcessSpawn { programs: v }
            | Self::ProcessesList { names: v }
            | Self::EventsRead { patterns: v }
            | Self::NetConnect { targets: v } => v.clone(),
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

    #[test]
    fn api_1_1_round_trip_and_rejects() {
        for s in [
            "events.read:*",
            "events.read:command.*,plugin:dev.example.x/*,bell",
            "events.emit",
            "terminal.processes",
            "plugins.capability-log",
            "net.connect:smtp.example.com:587",
            "net.connect:192.0.2.7:25,[2001:db8::1]:465,mail.example.org:465",
        ] {
            assert_eq!(Capability::parse(s).unwrap().to_string(), s);
        }
        for s in [
            "events.read",
            "events.read:",
            "events.read:Command.*",
            "events.read:a*b",
            "events.read:a b",
            "events.emit:x",
            "terminal.processes:any",
            "plugins.capability-log:x",
            "net.connect",
            "net.connect:example.com",
            "net.connect:example.com:0",
            "net.connect:example.com:65536",
            "net.connect:example.com:025",
            "net.connect:example.com:+25",
            "net.connect:Example.com:25",
            "net.connect:*.example.com:25",
            "net.connect:-a.example.com:25",
            "net.connect:a..b:25",
            "net.connect:2001:db8::1:25",
            "net.connect:[2001:DB8::1]:25",
            "net.connect:[2001:0db8::1]:25",
            "net.connect:[x]:25",
            "net.connect:192.0.2.07:25",
            "net.connect:999.1.1.1:25",
            "net.connect::25",
            "net.connect:a.example.com:25:26",
        ] {
            assert!(Capability::parse(s).is_err(), "{s:?}");
        }
    }

    #[test]
    fn api_1_1_risk_and_grants() {
        use GrantMode::*;
        use TrustLevel as T;
        let cap = |s: &str| Capability::parse(s).unwrap();
        let read_all = cap("events.read:*");
        let read_cmd = cap("events.read:command.finished");
        let read_out = cap("events.read:output.*");
        let read_safe = cap("events.read:session.*,bell,plugin:dev.example.x/*");
        assert_eq!(read_all.risk(), Risk::High);
        assert_eq!(read_cmd.risk(), Risk::High);
        assert_eq!(read_out.risk(), Risk::High);
        assert_eq!(read_safe.risk(), Risk::Medium);
        assert!(read_cmd.has_indicator());
        assert!(!read_safe.has_indicator());
        assert_eq!(cap("events.emit").risk(), Risk::Low);
        assert_eq!(cap("terminal.processes").risk(), Risk::High);
        let connect = cap("net.connect:smtp.example.com:587");
        assert!(connect.service_only());
        assert!(!read_all.service_only());
        // The capability table rows (remote-sessions spec 16.2), with the
        // "never" cells.
        let rows: &[(&Capability, PluginKind, [GrantMode; 4])] = &[
            (
                &read_safe,
                PluginKind::Component,
                [Declared, Install, Individual, Individual],
            ),
            (
                &read_all,
                PluginKind::Component,
                [Declared, Individual, Individual, Individual],
            ),
            (
                &cap("events.emit"),
                PluginKind::Component,
                [Declared, Install, Install, Install],
            ),
            (
                &cap("terminal.processes"),
                PluginKind::Component,
                [Declared, Individual, Individual, Individual],
            ),
            (
                &connect,
                PluginKind::Service,
                [Declared, Individual, Never, Never],
            ),
            (
                &connect,
                PluginKind::Component,
                [Never, Never, Never, Never],
            ),
            (
                &cap("plugins.capability-log"),
                PluginKind::Service,
                [Declared, Individual, Never, Never],
            ),
        ];
        for (c, kind, modes) in rows {
            for (trust, want) in [T::Bundled, T::Trusted, T::Signed, T::Unsigned]
                .into_iter()
                .zip(modes)
            {
                assert_eq!(c.grant(trust, *kind), *want, "{c} {kind:?} {trust:?}");
            }
        }
    }

    #[test]
    fn api_1_2_round_trip_and_rejects() {
        for s in ["windows.read", "windows.manage", "sessions.create"] {
            assert_eq!(Capability::parse(s).unwrap().to_string(), s);
        }
        for s in [
            "windows.read:any",
            "windows.manage:x",
            "sessions.create:work",
            "windows",
            "windows.write",
            "sessions",
            "Windows.read",
        ] {
            assert!(Capability::parse(s).is_err(), "{s:?}");
        }
    }

    #[test]
    fn api_1_2_risk_and_grants() {
        use GrantMode::*;
        use TrustLevel as T;
        let cap = |s: &str| Capability::parse(s).unwrap();
        assert_eq!(cap("windows.read").risk(), Risk::Low);
        assert_eq!(cap("windows.manage").risk(), Risk::Medium);
        assert_eq!(cap("sessions.create").risk(), Risk::Medium);
        let rows: &[(&str, [GrantMode; 4])] = &[
            ("windows.read", [Declared, Install, Install, Install]),
            (
                "windows.manage",
                [Declared, Install, Individual, Individual],
            ),
            (
                "sessions.create",
                [Declared, Install, Individual, Individual],
            ),
        ];
        for (name, modes) in rows {
            let c = cap(name);
            assert!(!c.service_only(), "{name}");
            assert!(!c.has_indicator(), "{name}");
            for kind in [PluginKind::Component, PluginKind::Service] {
                for (trust, want) in [T::Bundled, T::Trusted, T::Signed, T::Unsigned]
                    .into_iter()
                    .zip(modes)
                {
                    assert_eq!(c.grant(trust, kind), *want, "{name} {kind:?} {trust:?}");
                }
            }
        }
    }

    #[test]
    fn api_1_3_round_trip_and_rejects() {
        for s in ["ui.view", "terminal.capture"] {
            assert_eq!(Capability::parse(s).unwrap().to_string(), s);
        }
        for s in [
            "ui.view:x",
            "terminal.capture:any",
            "ui.views",
            "terminal.captures",
            "UI.view",
        ] {
            assert!(Capability::parse(s).is_err(), "{s:?}");
        }
    }

    /// `ui.view` is low risk and granted exactly as `ui.panel` is: by the
    /// declaration for bundled plugins, in the install consent for every
    /// other trust level, for both tiers.
    #[test]
    fn ui_view_is_granted_with_its_declaration() {
        use TrustLevel as T;
        let view = Capability::parse("ui.view").unwrap();
        assert_eq!(view.risk(), Risk::Low);
        assert!(!view.service_only() && !view.bundled_only() && !view.has_indicator());
        for kind in [PluginKind::Component, PluginKind::Service] {
            for trust in [T::Bundled, T::Trusted, T::Signed, T::Unsigned] {
                assert_eq!(
                    view.grant(trust, kind),
                    Capability::UiPanel.grant(trust, kind),
                    "{kind:?} {trust:?}"
                );
            }
            assert_eq!(view.grant(T::Bundled, kind), GrantMode::Declared);
            assert_eq!(view.grant(T::Unsigned, kind), GrantMode::Install);
        }
    }

    /// `terminal.capture` reads the output of every command in every pane:
    /// high risk, granted by the declaration to bundled plugins and never
    /// at any other trust level, for either tier.
    #[test]
    fn terminal_capture_is_for_bundled_plugins_only() {
        use TrustLevel as T;
        let cap = Capability::parse("terminal.capture").unwrap();
        assert_eq!(cap.risk(), Risk::High);
        assert!(cap.bundled_only());
        assert!(!cap.service_only());
        for kind in [PluginKind::Component, PluginKind::Service] {
            assert_eq!(cap.grant(T::Bundled, kind), GrantMode::Declared);
            for trust in [T::Trusted, T::Signed, T::Unsigned] {
                assert_eq!(
                    cap.grant(trust, kind),
                    GrantMode::Never,
                    "{kind:?} {trust:?}"
                );
            }
        }
        // No other capability is limited this way.
        for s in [
            "plugins.capability-log",
            "agent.sock",
            "terminal.record",
            "scrollback.read",
            "ui.view",
        ] {
            assert!(!Capability::parse(s).unwrap().bundled_only(), "{s}");
        }
    }

    /// Broken, a manifest could ask for running programs without naming
    /// them, with a path or a wildcard, a component could hold the grant,
    /// a signed or unsigned plugin would get it without its own tick box,
    /// or one name would admit another.
    #[test]
    fn processes_list_names_programs_and_is_for_services() {
        use TrustLevel as T;
        let cap = Capability::parse("processes.list:claude,codex").unwrap();
        assert_eq!(cap.to_string(), "processes.list:claude,codex");
        assert_eq!(cap.name(), "processes.list");
        assert_eq!(cap.risk(), Risk::High);
        assert!(cap.service_only());
        assert!(!cap.bundled_only());
        assert!(!cap.has_indicator(), "a list, not a pane's content");
        for s in [
            "processes.list",
            "processes.list:",
            "processes.list:../bin/claude",
            "processes.list:/usr/bin/claude",
            "processes.list:cla ude",
            "processes.list:*",
            "processes.list:.hidden",
            "processes.list:a,,b",
            "process.list:claude",
        ] {
            assert!(Capability::parse(s).is_err(), "{s:?}");
        }
        assert!(cap.admits_process("claude"));
        assert!(cap.admits_process("codex"));
        assert!(!cap.admits_process("claude-helper"));
        assert!(!cap.admits_process("Claude"));
        assert!(!cap.admits_process(""));
        assert!(
            !Capability::parse("process.spawn:claude")
                .unwrap()
                .admits_process("claude")
        );
        assert_eq!(
            cap.grant(T::Bundled, PluginKind::Service),
            GrantMode::Declared
        );
        assert_eq!(
            cap.grant(T::Trusted, PluginKind::Service),
            GrantMode::Individual
        );
        assert_eq!(
            cap.grant(T::Signed, PluginKind::Service),
            GrantMode::Individual
        );
        assert_eq!(
            cap.grant(T::Unsigned, PluginKind::Service),
            GrantMode::Individual
        );
        for trust in [T::Bundled, T::Trusted, T::Signed, T::Unsigned] {
            assert_eq!(cap.grant(trust, PluginKind::Component), GrantMode::Never);
        }
    }

    #[test]
    fn admits() {
        let read = Capability::parse("events.read:command.*,bell").unwrap();
        assert!(read.admits_events("command.finished"));
        assert!(read.admits_events("command.*"));
        assert!(read.admits_events("bell"));
        assert!(!read.admits_events("*"));
        assert!(!read.admits_events("session.created"));
        assert!(!read.admits_events("command.*x"));
        assert!(!Capability::EventsEmit.admits_events("bell"));
        let c = Capability::parse("net.connect:smtp.example.com:587,[::1]:25").unwrap();
        assert!(c.admits_connect("smtp.example.com", 587));
        assert!(c.admits_connect("SMTP.Example.COM", 587));
        assert!(!c.admits_connect("smtp.example.com", 25));
        assert!(!c.admits_connect("example.com", 587));
        assert!(c.admits_connect("::1", 25));
        assert!(!Capability::EventsEmit.admits_connect("::1", 25));
    }
}
