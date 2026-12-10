//! Rust shapes of the API 1.6 types the service RPC carries (the worlds
//! `plugin-ext6` and `service-ext6`: interfaces `shares`, `channels4`,
//! `terminal3`, `terminal3-guest`, `capture2-guest` and `profiles2` of
//! `crates/plugin-api/wit/hosts.wit`). Field and case order follow the WIT
//! exactly; the encoding is [`crate::value`]; `WIRE.md` 5.9 lists the
//! functions.
//!
//! These are shapes: decoding does not apply the limits the WIT states.
//! The side that produces a value keeps to them, the side that uses it
//! checks them: [`SshLaunch::bounds_error`] for the texts of a connection,
//! [`MAX_SHARE_BYTES`] for a share, [`MAX_VIA_BATCH`] for a batch of
//! `pane-via`. Nothing here changes the frames, the control channel or
//! [`crate::PROTOCOL_VERSION`]: a new function is a new name (WIRE.md 8).

use crate::api::{KeyValue, WitError};
use crate::call::Response;
use crate::client::PluginConn;
use crate::value::{Bytes, Reader, Value, ValueError, Writer};

/// Function names of API 1.6 (`<interface>.<function>`, as in the WIT).
pub mod names {
    /// `shares.read` (plugin → host).
    pub const SHARES_READ: &str = "shares.read";
    /// `channels4.open-host-quiet` (plugin → host). The channel it answers
    /// is used with `channels.send`, `channels.close` and
    /// `channels-guest.on-channel`, as one from `channels3.open-host`.
    pub const OPEN_HOST_QUIET: &str = "channels4.open-host-quiet";
    /// `channels4.close-kind` (plugin → host): why a channel to a host
    /// closed, as a kind, once.
    pub const CLOSE_KIND: &str = "channels4.close-kind";
    /// `terminal3.open-ssh` (plugin → host).
    pub const OPEN_SSH: &str = "terminal3.open-ssh";
    /// `profiles2.set-profiles` (plugin → host).
    pub const SET_PROFILES2: &str = "profiles2.set-profiles";
    /// `capture2-guest.on-pane-via` (host → plugin).
    pub const ON_PANE_VIA: &str = "capture2-guest.on-pane-via";
    /// `terminal3-guest.on-ssh-marks-failed` (host → plugin).
    pub const ON_SSH_MARKS_FAILED: &str = "terminal3-guest.on-ssh-marks-failed";
    /// `views2-guest.selected-at-first` (host → plugin): the hit a view's
    /// first page of a search selects when it is shown.
    pub const SELECTED_AT_FIRST: &str = "views2-guest.selected-at-first";

    /// The API 1.6 functions a service may call (WIRE.md 5.9), in WIT
    /// order.
    pub const HOST: &[&str] = &[
        SHARES_READ,
        OPEN_HOST_QUIET,
        CLOSE_KIND,
        OPEN_SSH,
        SET_PROFILES2,
    ];

    /// The optional API 1.6 exports the host may call. A service that does
    /// not implement one answers `failed` (status 1), which the host
    /// treats as "not provided".
    pub const GUEST: &[&str] = &[ON_PANE_VIA, ON_SSH_MARKS_FAILED, SELECTED_AT_FIRST];
}

/// Largest share `shares.read` answers, in bytes.
pub const MAX_SHARE_BYTES: usize = 256 * 1024;
/// Longest `target` of a connection, in bytes.
pub const MAX_TARGET: usize = 300;
/// Longest `jump` of a connection, in bytes.
pub const MAX_JUMP: usize = 300;
/// Longest `group` of a connection, in bytes.
pub const MAX_GROUP: usize = 64;
/// Longest ssh alias, in bytes (the alias rule's own bound).
pub const MAX_ALIAS: usize = 255;
/// Longest WSL distribution name, in bytes.
pub const MAX_DISTRO: usize = 64;
/// Most `pane-via` records in one `on-pane-via` call (as a capture batch
/// holds at most 256 events).
pub const MAX_VIA_BATCH: usize = 256;
/// Shortest wait of `open-host-quiet`, in milliseconds.
pub const MIN_QUIET_TIMEOUT_MS: u32 = 1_000;
/// Longest wait of `open-host-quiet`, in milliseconds.
pub const MAX_QUIET_TIMEOUT_MS: u32 = 30_000;

/// The wait of `open-host-quiet`, held to
/// [`MIN_QUIET_TIMEOUT_MS`]..=[`MAX_QUIET_TIMEOUT_MS`].
pub fn clamp_quiet_timeout(ms: u32) -> u32 {
    ms.clamp(MIN_QUIET_TIMEOUT_MS, MAX_QUIET_TIMEOUT_MS)
}

/// `channels4.reach-kind`: why a channel to a host closed or could not be
/// opened. The names (`as_str`) are those of the WIT and of the session
/// transport's own kind, so one converts into the other by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReachKind {
    /// `offline`.
    Offline,
    /// `needs-sign-in`.
    NeedsSignIn,
    /// `host-key-unknown`.
    HostKeyUnknown,
    /// `host-key-changed`.
    HostKeyChanged,
    /// `no-program`.
    NoProgram,
    /// `too-old`.
    TooOld,
    /// `no-plugin`.
    NoPlugin,
    /// `refused`.
    Refused,
    /// `other`.
    Other,
}

impl ReachKind {
    /// Every kind, in WIT order (the case index is the position).
    pub const ALL: [Self; 9] = [
        Self::Offline,
        Self::NeedsSignIn,
        Self::HostKeyUnknown,
        Self::HostKeyChanged,
        Self::NoProgram,
        Self::TooOld,
        Self::NoPlugin,
        Self::Refused,
        Self::Other,
    ];

    /// The WIT name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::NeedsSignIn => "needs-sign-in",
            Self::HostKeyUnknown => "host-key-unknown",
            Self::HostKeyChanged => "host-key-changed",
            Self::NoProgram => "no-program",
            Self::TooOld => "too-old",
            Self::NoPlugin => "no-plugin",
            Self::Refused => "refused",
            Self::Other => "other",
        }
    }

    /// The kind with this WIT name.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }
}

impl Value for ReachKind {
    fn encode(&self, w: &mut Vec<u8>) {
        let i = Self::ALL.iter().position(|k| k == self).unwrap_or(8);
        w.uleb(i as u64);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let i = r.case(Self::ALL.len() as u32)? as usize;
        Ok(Self::ALL[i])
    }
}

/// `terminal3.ssh-marks`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SshMarks {
    /// `plain`: nothing is sent.
    #[default]
    Plain,
    /// `posix`: marks for a POSIX login shell.
    Posix,
    /// `powershell`: marks for a Windows server's PowerShell.
    PowerShell,
}

impl SshMarks {
    /// The WIT name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Posix => "posix",
            Self::PowerShell => "powershell",
        }
    }
}

impl Value for SshMarks {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::Plain => 0,
            Self::Posix => 1,
            Self::PowerShell => 2,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::Plain,
            1 => Self::Posix,
            _ => Self::PowerShell,
        })
    }
}

/// `terminal.placement` (used by `terminal3.ssh-open`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Placement {
    /// `new-tab`.
    #[default]
    NewTab,
    /// `split-right`.
    SplitRight,
    /// `split-down`.
    SplitDown,
    /// `new-window`.
    NewWindow,
}

impl Value for Placement {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::NewTab => 0,
            Self::SplitRight => 1,
            Self::SplitDown => 2,
            Self::NewWindow => 3,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(4)? {
            0 => Self::NewTab,
            1 => Self::SplitRight,
            2 => Self::SplitDown,
            _ => Self::NewWindow,
        })
    }
}

/// `terminal3.ssh-launch`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshLaunch {
    /// `alias`.
    pub alias: String,
    /// `wsl-distro`.
    pub wsl_distro: Option<String>,
    /// `marks`.
    pub marks: SshMarks,
    /// `target`: `user@hostname:port`, at most [`MAX_TARGET`] bytes.
    pub target: Option<String>,
    /// `jump`, at most [`MAX_JUMP`] bytes.
    pub jump: Option<String>,
    /// `group`, at most [`MAX_GROUP`] bytes.
    pub group: Option<String>,
}

impl SshLaunch {
    /// Which text is over its bound, if one is (the alias's and the
    /// distribution's bounds included; their rules are checked by the
    /// host).
    pub fn bounds_error(&self) -> Option<&'static str> {
        let over = |t: &Option<String>, max: usize| t.as_ref().is_some_and(|s| s.len() > max);
        if self.alias.len() > MAX_ALIAS {
            Some("alias: at most 255 bytes")
        } else if over(&self.wsl_distro, MAX_DISTRO) {
            Some("wsl-distro: at most 64 bytes")
        } else if over(&self.target, MAX_TARGET) {
            Some("target: at most 300 bytes")
        } else if over(&self.jump, MAX_JUMP) {
            Some("jump: at most 300 bytes")
        } else if over(&self.group, MAX_GROUP) {
            Some("group: at most 64 bytes")
        } else {
            None
        }
    }
}

impl Value for SshLaunch {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.alias);
        self.wsl_distro.encode(w);
        self.marks.encode(w);
        self.target.encode(w);
        self.jump.encode(w);
        self.group.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            alias: r.string()?,
            wsl_distro: Option::decode(r)?,
            marks: SshMarks::decode(r)?,
            target: Option::decode(r)?,
            jump: Option::decode(r)?,
            group: Option::decode(r)?,
        })
    }
}

/// `terminal3.ssh-open`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshOpen {
    /// `launch`.
    pub launch: SshLaunch,
    /// `placement`.
    pub placement: Placement,
    /// `window`.
    pub window: Option<u64>,
}

impl Value for SshOpen {
    fn encode(&self, w: &mut Vec<u8>) {
        self.launch.encode(w);
        self.placement.encode(w);
        self.window.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            launch: SshLaunch::decode(r)?,
            placement: Placement::decode(r)?,
            window: Option::decode(r)?,
        })
    }
}

/// `capture2-guest.pane-via`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneVia {
    /// `run` (`capture.run-details.run`).
    pub run: String,
    /// `pane`.
    pub pane: u64,
    /// `alias`.
    pub alias: String,
    /// `env`: `wsl:<distribution>`.
    pub env: Option<String>,
    /// `target`.
    pub target: Option<String>,
    /// `jump`.
    pub jump: Option<String>,
    /// `group`.
    pub group: Option<String>,
    /// `marks`: `injected`, `plain` or `fallback-enter`.
    pub marks: String,
    /// `source`: the id of the plugin that opened the pane.
    pub source: String,
}

impl Value for PaneVia {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.run);
        self.pane.encode(w);
        w.string(&self.alias);
        self.env.encode(w);
        self.target.encode(w);
        self.jump.encode(w);
        self.group.encode(w);
        w.string(&self.marks);
        w.string(&self.source);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            run: r.string()?,
            pane: r.u64()?,
            alias: r.string()?,
            env: Option::decode(r)?,
            target: Option::decode(r)?,
            jump: Option::decode(r)?,
            group: Option::decode(r)?,
            marks: r.string()?,
            source: r.string()?,
        })
    }
}

/// `profiles2.profile2`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Profile2 {
    /// `name`.
    pub name: String,
    /// `argv` (ignored with `ssh`).
    pub argv: Vec<String>,
    /// `cwd`.
    pub cwd: Option<String>,
    /// `env`.
    pub env: Vec<KeyValue>,
    /// `keywords`.
    pub keywords: String,
    /// `theme`.
    pub theme: Option<String>,
    /// `ssh`.
    pub ssh: Option<SshLaunch>,
}

impl Value for Profile2 {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.name);
        self.argv.encode(w);
        self.cwd.encode(w);
        self.env.encode(w);
        w.string(&self.keywords);
        self.theme.encode(w);
        self.ssh.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            name: r.string()?,
            argv: Vec::decode(r)?,
            cwd: Option::decode(r)?,
            env: Vec::decode(r)?,
            keywords: r.string()?,
            theme: Option::decode(r)?,
            ssh: Option::decode(r)?,
        })
    }
}

/// Arguments of `shares.read`: the publishing plugin's id, the share's
/// name.
pub type SharesReadArgs = (String, String);
/// Result of `shares.read`: the file's bytes (at most
/// [`MAX_SHARE_BYTES`]).
pub type SharesReadResult = Result<Bytes, WitError>;
/// Arguments of `channels4.open-host-quiet`: ssh alias, plugin id, channel
/// name, wait in milliseconds.
pub type OpenHostQuietArgs = (String, String, String, u32);
/// Result of `channels4.open-host-quiet`: the channel.
pub type OpenHostQuietResult = Result<u64, WitError>;
/// Arguments of `channels4.close-kind`: the channel.
pub type CloseKindArgs = (u64,);
/// Result of `channels4.close-kind`.
pub type CloseKindResult = Option<ReachKind>;
/// Arguments of `terminal3.open-ssh`.
pub type OpenSshArgs = (SshOpen,);
/// Result of `terminal3.open-ssh`: the pane.
pub type OpenSshResult = Result<u64, WitError>;
/// Arguments of `profiles2.set-profiles`.
pub type SetProfiles2Args = (Vec<Profile2>,);
/// Result of `profiles2.set-profiles`.
pub type SetProfiles2Result = Result<(), WitError>;
/// Arguments of `capture2-guest.on-pane-via` (no result).
pub type OnPaneViaArgs = (Vec<PaneVia>,);
/// Arguments of `terminal3-guest.on-ssh-marks-failed`: pane, alias (no
/// result).
pub type OnSshMarksFailedArgs = (u64, String);
/// Arguments of `views2-guest.selected-at-first`: view, query.
pub type SelectedAtFirstArgs = (String, String);
/// Result of `views2-guest.selected-at-first`: an index into the hits of
/// the first page `views-guest.search` just answered (`None`: the first).
pub type SelectedAtFirstResult = Option<u32>;

/// A call's reply on the channel, or why it could not be made.
fn reply(conn: &mut PluginConn, name: &str, args: &[u8]) -> Result<Response, String> {
    conn.call(name, args)
        .map(|(r, _)| r)
        .map_err(|e| e.to_string())
}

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
    /// `shares.read`: the file `shared/<name>` plugin `plugin` published,
    /// at most [`MAX_SHARE_BYTES`]. Untrusted: parse it as hostile input.
    ///
    /// # Errors
    /// The host's answer (`denied`, `unsupported("unavailable")`, `gone`,
    /// `invalid`), or [`WitError::Other`] when the call could not be made.
    pub fn read_share(&mut self, plugin: &str, name: &str) -> Result<Vec<u8>, WitError> {
        let args: SharesReadArgs = (plugin.to_owned(), name.to_owned());
        let r = reply(self, names::SHARES_READ, &args.to_bytes());
        result::<Bytes>(names::SHARES_READ, r).map(|b| b.0)
    }

    /// `channels4.open-host-quiet`: a channel to the host `host` that asks
    /// the person nothing, given up after `timeout_ms`.
    ///
    /// # Errors
    /// The host's answer (`denied`, `invalid`, `limited`, `unsupported`),
    /// or [`WitError::Other`] when the call could not be made.
    pub fn open_host_quiet(
        &mut self,
        host: &str,
        plugin: &str,
        name: &str,
        timeout_ms: u32,
    ) -> Result<u64, WitError> {
        let args: OpenHostQuietArgs = (
            host.to_owned(),
            plugin.to_owned(),
            name.to_owned(),
            timeout_ms,
        );
        let r = reply(self, names::OPEN_HOST_QUIET, &args.to_bytes());
        result(names::OPEN_HOST_QUIET, r)
    }

    /// `channels4.close-kind`: why channel `chan` closed, once; `None`
    /// also when the call could not be made.
    pub fn close_kind(&mut self, chan: u64) -> Option<ReachKind> {
        let args: CloseKindArgs = (chan,);
        match reply(self, names::CLOSE_KIND, &args.to_bytes()) {
            Ok(Response::Returned(b)) => CloseKindResult::from_bytes(&b).ok().flatten(),
            _ => None,
        }
    }

    /// `terminal3.open-ssh`: a pane that connects to the alias with ssh.
    ///
    /// # Errors
    /// The host's answer (`denied`, `invalid`, the window's refusal), or
    /// [`WitError::Other`] when the call could not be made.
    pub fn open_ssh(&mut self, request: SshOpen) -> Result<u64, WitError> {
        let args: OpenSshArgs = (request,);
        let r = reply(self, names::OPEN_SSH, &args.to_bytes());
        result(names::OPEN_SSH, r)
    }

    /// `profiles2.set-profiles`: every profile this plugin contributes.
    ///
    /// # Errors
    /// The host's answer (`denied`, `invalid`, `limited`), or
    /// [`WitError::Other`] when the call could not be made.
    pub fn set_profiles2(&mut self, profiles: Vec<Profile2>) -> Result<(), WitError> {
        let args: SetProfiles2Args = (profiles,);
        let r = reply(self, names::SET_PROFILES2, &args.to_bytes());
        result(names::SET_PROFILES2, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt<T: Value + PartialEq + std::fmt::Debug>(v: T) {
        assert_eq!(T::from_bytes(&v.to_bytes()), Ok(v));
    }

    fn launch() -> SshLaunch {
        SshLaunch {
            alias: "web".into(),
            wsl_distro: Some("Ubuntu-24.04".into()),
            marks: SshMarks::Posix,
            target: Some("me@web.example:22".into()),
            jump: Some("bastion".into()),
            group: Some("Clients".into()),
        }
    }

    /// Broken, this shows a value of API 1.6 that does not come back as it
    /// was sent (a field read in another order, a case index off by one),
    /// or a truncated or overlong payload accepted.
    #[test]
    fn round_trips_and_refusals() {
        rt::<SharesReadArgs>(("dev.example.ssh".into(), "search-hosts".into()));
        rt::<SharesReadResult>(Ok(Bytes(b"x\ty\n".to_vec())));
        rt::<SharesReadResult>(Err(WitError::Gone));
        rt::<SharesReadResult>(Err(WitError::Unsupported("unavailable".into())));
        rt::<OpenHostQuietArgs>((
            "web".into(),
            "dev.example.audit".into(),
            "audit".into(),
            4000,
        ));
        rt::<OpenHostQuietResult>(Ok(7));
        rt::<CloseKindArgs>((7,));
        rt::<CloseKindResult>(None);
        for k in ReachKind::ALL {
            rt::<CloseKindResult>(Some(k));
        }
        rt::<OpenSshArgs>((SshOpen {
            launch: launch(),
            placement: Placement::SplitDown,
            window: Some(3),
        },));
        rt::<OpenSshResult>(Err(WitError::Invalid("alias".into())));
        rt::<SetProfiles2Args>((vec![
            Profile2 {
                name: "web".into(),
                ssh: Some(launch()),
                ..Profile2::default()
            },
            Profile2 {
                name: "top".into(),
                argv: vec!["top".into()],
                cwd: Some("/tmp".into()),
                env: vec![KeyValue {
                    key: "A".into(),
                    value: "b".into(),
                }],
                keywords: "k".into(),
                theme: Some("t".into()),
                ssh: None,
            },
        ],));
        rt::<SetProfiles2Result>(Ok(()));
        rt::<OnPaneViaArgs>((vec![PaneVia {
            run: "0123456789abcdef".into(),
            pane: 4,
            alias: "web".into(),
            env: Some("wsl:Debian".into()),
            target: Some("me@web.example:22".into()),
            jump: None,
            group: Some("Clients".into()),
            marks: "injected".into(),
            source: "dev.example.ssh".into(),
        }],));
        rt::<OnSshMarksFailedArgs>((4, "web".into()));
        rt::<SelectedAtFirstArgs>(("history".into(), "make".into()));
        rt::<SelectedAtFirstResult>(Some(1));
        rt::<SelectedAtFirstResult>(None);
        // A truncated value and a trailing byte are refused.
        let b = (SshOpen {
            launch: launch(),
            ..SshOpen::default()
        },)
            .to_bytes();
        for cut in 0..b.len() {
            assert!(OpenSshArgs::from_bytes(&b[..cut]).is_err(), "cut {cut}");
        }
        let mut long = b.clone();
        long.push(0);
        assert!(OpenSshArgs::from_bytes(&long).is_err());
        // Unknown cases are refused.
        assert!(ReachKind::from_bytes(&[9]).is_err());
        assert!(SshMarks::from_bytes(&[3]).is_err());
        assert!(Placement::from_bytes(&[4]).is_err());
        assert!(names::HOST.iter().chain(names::GUEST).all(|n| {
            [
                "shares.",
                "channels4.",
                "terminal3.",
                "profiles2.",
                "capture2-guest.",
                "terminal3-guest.",
                "views2-guest.",
            ]
            .iter()
            .any(|p| n.starts_with(p))
        }));
    }

    /// Broken, this shows the nine kinds out of the WIT's order (a plugin
    /// would read `needs-sign-in` as `offline`), a name that does not parse
    /// back, or a name outside the nine accepted.
    #[test]
    fn reach_kinds_are_the_nine_names_in_wit_order() {
        let names: Vec<&str> = ReachKind::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "offline",
                "needs-sign-in",
                "host-key-unknown",
                "host-key-changed",
                "no-program",
                "too-old",
                "no-plugin",
                "refused",
                "other",
            ]
        );
        for (i, k) in ReachKind::ALL.into_iter().enumerate() {
            assert_eq!(ReachKind::parse(k.as_str()), Some(k));
            assert_eq!(k.to_bytes(), vec![i as u8]);
        }
        for bad in ["", "Offline", "offline ", "no-program ", "audit-off"] {
            assert_eq!(ReachKind::parse(bad), None, "{bad:?}");
        }
    }

    /// Broken, this shows a text over its bound let through (the host would
    /// pass a 64 KiB "target" into the pane's facts and the audit log), or
    /// one at its bound refused; or the wait of a quiet open not held to
    /// one to thirty seconds.
    #[test]
    fn bounds_of_a_connection_and_of_the_quiet_wait() {
        let at = SshLaunch {
            alias: "a".repeat(MAX_ALIAS),
            wsl_distro: Some("d".repeat(MAX_DISTRO)),
            marks: SshMarks::Plain,
            target: Some("t".repeat(MAX_TARGET)),
            jump: Some("j".repeat(MAX_JUMP)),
            group: Some("g".repeat(MAX_GROUP)),
        };
        assert_eq!(at.bounds_error(), None);
        let over = |f: fn(&mut SshLaunch)| {
            let mut l = at.clone();
            f(&mut l);
            l.bounds_error()
        };
        assert!(over(|l| l.alias.push('a')).is_some());
        assert!(over(|l| l.wsl_distro.as_mut().unwrap().push('d')).is_some());
        assert_eq!(
            over(|l| l.target.as_mut().unwrap().push('t')),
            Some("target: at most 300 bytes")
        );
        assert_eq!(
            over(|l| l.jump.as_mut().unwrap().push('j')),
            Some("jump: at most 300 bytes")
        );
        assert_eq!(
            over(|l| l.group.as_mut().unwrap().push('g')),
            Some("group: at most 64 bytes")
        );
        // Bytes, not characters: 33 two-byte characters are 66 bytes.
        assert!(over(|l| l.group = Some("é".repeat(33))).is_some());
        assert_eq!(clamp_quiet_timeout(0), 1_000);
        assert_eq!(clamp_quiet_timeout(4_000), 4_000);
        assert_eq!(clamp_quiet_timeout(u32::MAX), 30_000);
        assert_eq!(MAX_SHARE_BYTES, 262_144);
        assert_eq!(MAX_VIA_BATCH, 256);
    }
}
