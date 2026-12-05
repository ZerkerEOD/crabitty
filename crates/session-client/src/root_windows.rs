//! An elevated administrator or SYSTEM reaching other accounts' sessions
//! on Windows (`attach --of ACCOUNT` and `ls --users` from an elevated
//! prompt), the counterpart of root on Linux and macOS.
//!
//! The system decides who that is: the private pipe of every account's
//! daemon admits elevated administrators and SYSTEM in its access list,
//! and the daemon lets them in as a guest with root's reach (read-write,
//! every session, never an admin of that daemon). What this side must do
//! is not be tricked:
//!
//! 1. Where: the names of the pipes of this machine (`\\.\pipe\*`), which
//!    every account can list and every account chooses ([`pipe_sid`] and
//!    [`pipe_daemon`] are bounded parsers of hostile text). Only names of
//!    the daemon's exact forms count: `<DIR_NAME>-sessiond-<SID>`, an
//!    account's ordinary daemon, and `<DIR_NAME>-sessiond-<SID>-admin`, an
//!    administrator's elevated one; each daemon once, at most
//!    [`ACCOUNTS_MAX`] ([`daemons_from`]); a name is only a candidate.
//! 2. Each one through `session_transport::share::connect_account_sid`:
//!    opened with the guest rights only, and the pipe's owner must be the
//!    SID in its name before a byte is written. Changing an object's owner
//!    to another account needs the restore privilege, so a pipe that
//!    someone else made under that name does not pass.
//! 3. The account is named from that SID only, never from a path.
//!
//! The parsing is plain text and compiled and tested on every system; the
//! system calls are Windows only.

use std::time::Duration;

use crabitty_config::sharing::{AccountId, SYSTEM_SID};
use crabitty_session_proto::msg::SessionInfo;
use crabitty_session_transport::{Transport, TransportError};

use crate::{ClientError, Connection, HelloOptions, Timing};

/// Most bytes of a pipe name looked at; a longer name is no candidate.
pub const NAME_MAX: usize = 256;
/// Most accounts `ls --users` asks.
pub const ACCOUNTS_MAX: usize = 1024;
/// How long one account's daemon has for its hello in `ls --users`.
pub const LIST_HELLO: Duration = Duration::from_secs(3);

/// The SID in `name` when it is the name of an account's ordinary private
/// pipe as a daemon makes it (`<DIR_NAME>-sessiond-<SID>`, the SID in
/// canonical form, nothing after it; an elevated window's `…-admin` pipe
/// is [`pipe_daemon`]'s), else `None`. `name` is hostile text: it is
/// bounded and must read back exactly.
#[must_use]
pub fn pipe_sid(name: &str) -> Option<String> {
    if name.len() > NAME_MAX {
        return None;
    }
    let prefix = format!(
        "{}-{}-",
        crabitty_brand::DIR_NAME,
        crabitty_brand::SESSION_SOCKET_NAME
    );
    let rest = name.strip_prefix(&prefix)?;
    match AccountId::parse(rest) {
        Some(AccountId::Sid(sid)) if sid == rest => Some(sid),
        _ => None,
    }
}

/// One daemon found by its pipe's name: the account's SID, and whether it
/// is that account's elevated daemon (an administrator's window run as
/// administrator has a daemon of its own, apart from the ordinary one).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PipeDaemon {
    /// The account's SID, as the pipe's name gives it (checked against the
    /// pipe's owner before anything is written).
    pub sid: String,
    /// The `…-admin` pipe of an elevated window's daemon.
    pub elevated: bool,
}

/// The daemon `name` names: an account's ordinary private pipe
/// ([`pipe_sid`]), or the same name with the elevated suffix
/// ([`crabitty_session_transport::ADMIN_SUFFIX`]) and nothing after it.
/// `None` for anything else.
#[must_use]
pub fn pipe_daemon(name: &str) -> Option<PipeDaemon> {
    if let Some(sid) = pipe_sid(name) {
        return Some(PipeDaemon {
            sid,
            elevated: false,
        });
    }
    let base = name.strip_suffix(crabitty_session_transport::ADMIN_SUFFIX)?;
    pipe_sid(base).map(|sid| PipeDaemon {
        sid,
        elevated: true,
    })
}

/// The accounts to ask, from the pipe names of this machine: every SID
/// [`pipe_sid`] finds, once each, in order, SYSTEM's left out (SYSTEM runs
/// no daemon), at most [`ACCOUNTS_MAX`].
#[must_use]
pub fn accounts_from(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = names
        .iter()
        .filter_map(|n| pipe_sid(n.as_str()))
        .filter(|s| s != SYSTEM_SID)
        .collect();
    out.sort_unstable();
    out.dedup();
    out.truncate(ACCOUNTS_MAX);
    out
}

/// The daemons to ask, from the pipe names of this machine: every daemon
/// [`pipe_daemon`] finds, once each, in order of SID with an account's
/// ordinary daemon before its elevated one, SYSTEM's left out, at most
/// [`ACCOUNTS_MAX`].
#[must_use]
pub fn daemons_from(names: &[String]) -> Vec<PipeDaemon> {
    let mut out: Vec<PipeDaemon> = names
        .iter()
        .filter_map(|n| pipe_daemon(n.as_str()))
        .filter(|d| d.sid != SYSTEM_SID)
        .collect();
    out.sort_unstable();
    out.dedup();
    out.truncate(ACCOUNTS_MAX);
    out
}

/// How one account's daemon is reached (`reach`, or a test's stand-in).
pub type ReachSid<'a> = dyn Fn(&str) -> Result<Box<dyn Transport>, TransportError> + 'a;

/// What one account's daemon said to `ls --users`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Listed {
    /// Its sessions (names cleaned).
    Sessions(Vec<SessionInfo>),
    /// It closed the connection before its hello's answer: a daemon that
    /// does not admit an administrator.
    Older,
    /// Something else went wrong after the connection was made.
    Failed,
    /// No daemon answered at its pipe.
    Absent,
}

/// The sessions of the account `sid`, reached through `reach`, with the
/// hello `hello` (offered as to another account's daemon) and at most
/// [`LIST_HELLO`] for its answer.
#[must_use]
pub fn list_with(sid: &str, reach: &ReachSid<'_>, mut hello: HelloOptions) -> Listed {
    let t = match reach(sid) {
        Ok(t) => t,
        Err(TransportError::NotRunning) => return Listed::Absent,
        Err(_) => return Listed::Failed,
    };
    hello.features &= crate::FOREIGN_OFFER;
    let timing = Timing {
        hello: LIST_HELLO,
        request: LIST_HELLO,
        ..Timing::default()
    };
    match Connection::open_with(t, hello, timing) {
        Ok(mut c) => match c.list(false) {
            Ok(list) => Listed::Sessions(list),
            Err(_) => Listed::Failed,
        },
        Err(ClientError::Transport(_)) => Listed::Older,
        Err(_) => Listed::Failed,
    }
}

/// Whether this process has root's reach on Windows: an elevated
/// administrator (Administrators enabled at high integrity) or SYSTEM.
#[cfg(windows)]
#[must_use]
pub fn as_root() -> bool {
    use crabitty_session_transport::Integrity;
    crabitty_session_transport::share::own_token()
        .is_ok_and(|t| t.sid == SYSTEM_SID || (t.admin && t.integrity >= Integrity::High))
}

/// Reaches the account `sid`'s private pipe as an elevated administrator
/// or SYSTEM: the pipe named by the SID alone, its owner checked to be
/// that SID before a byte is written.
///
/// # Errors
/// No daemon ([`TransportError::NotRunning`]), no access, or a pipe of
/// another owner.
#[cfg(windows)]
pub fn reach(sid: &str) -> Result<Box<dyn Transport>, TransportError> {
    crabitty_session_transport::share::connect_account_sid(
        &crabitty_session_transport::pipe_name(sid, false),
        sid,
    )
}

/// Reaches the elevated daemon of the account `sid` (its `…-admin` pipe)
/// as an elevated administrator or SYSTEM, with the same checks as
/// [`reach`]. Such a daemon admits elevated administrators and SYSTEM as
/// an account's ordinary daemon does.
///
/// # Errors
/// As [`reach`].
#[cfg(windows)]
pub fn reach_elevated(sid: &str) -> Result<Box<dyn Transport>, TransportError> {
    crabitty_session_transport::share::connect_account_sid(
        &crabitty_session_transport::pipe_name(sid, true),
        sid,
    )
}

/// The daemons whose pipe is on this machine, ordinary and elevated
/// ([`daemons_from`] on the system's list of pipes); empty when it cannot
/// be read.
#[cfg(windows)]
#[must_use]
pub fn survey() -> Vec<PipeDaemon> {
    crabitty_session_transport::share::list_pipes()
        .map(|names| daemons_from(&names))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(rest: &str) -> String {
        format!(
            "{}-{}-{rest}",
            crabitty_brand::DIR_NAME,
            crabitty_brand::SESSION_SOCKET_NAME
        )
    }

    /// Broken, this shows a pipe name that is not the daemon's exact form
    /// taken for an account (another program's name, a lower-case or
    /// padded SID, text after the SID, an elevated window's own pipe, an
    /// overlong name), or a daemon's name missed.
    #[test]
    fn only_a_daemons_exact_pipe_name_gives_an_account() {
        assert_eq!(
            pipe_sid(&name("S-1-5-21-1-2-3-1001")).as_deref(),
            Some("S-1-5-21-1-2-3-1001")
        );
        for bad in [
            name("s-1-5-21-1-2-3-1001"),
            name("S-1-5-21-1-2-3-01001"),
            name("S-1-5-21-1-2-3-1001-admin"),
            name("S-1-5-21-1-2-3-1001 "),
            name("S-1-5-21-1-2-3-1001\n"),
            name(""),
            name("dana"),
            name(&format!("S-1-5{}", "-1".repeat(200))),
            format!("x{}", name("S-1-5-21-1-2-3-1001")),
            format!("{}-share-S-1-5-21-1-2-3-1001", crabitty_brand::DIR_NAME),
            "S-1-5-21-1-2-3-1001".to_owned(),
            "mojo.1234.5678".to_owned(),
            String::new(),
        ] {
            assert_eq!(pipe_sid(&bad), None, "{bad:?}");
        }
    }

    /// Broken, this shows an account asked twice, SYSTEM asked, the list
    /// unbounded, or a name that is not a daemon's giving a candidate.
    #[test]
    fn the_accounts_to_ask_come_once_each_without_system_and_bounded() {
        let names = vec![
            name("S-1-5-21-1-2-3-1002"),
            "InitShutdown".to_owned(),
            name("S-1-5-21-1-2-3-1001"),
            name("S-1-5-21-1-2-3-1002"),
            name("S-1-5-18"),
            name("S-1-5-21-1-2-3-1001-admin"),
        ];
        assert_eq!(
            accounts_from(&names),
            vec![
                "S-1-5-21-1-2-3-1001".to_owned(),
                "S-1-5-21-1-2-3-1002".to_owned()
            ]
        );
        let many: Vec<String> = (0..(ACCOUNTS_MAX as u32 + 50))
            .map(|i| name(&format!("S-1-5-21-1-2-3-{i}")))
            .collect();
        assert_eq!(accounts_from(&many).len(), ACCOUNTS_MAX);
    }

    /// Broken, this shows an administrator's elevated daemon missed or
    /// taken for that account's ordinary one, a name with anything after
    /// the elevated suffix (or a doubled suffix) taken for a daemon, or an
    /// ordinary daemon taken for an elevated one.
    #[test]
    fn an_elevated_daemons_pipe_is_found_and_told_from_the_ordinary_one() {
        let sid = "S-1-5-21-1-2-3-1001";
        let admin = crabitty_session_transport::ADMIN_SUFFIX;
        assert_eq!(
            pipe_daemon(&name(sid)),
            Some(PipeDaemon {
                sid: sid.into(),
                elevated: false
            })
        );
        assert_eq!(
            pipe_daemon(&name(&format!("{sid}{admin}"))),
            Some(PipeDaemon {
                sid: sid.into(),
                elevated: true
            })
        );
        for bad in [
            name(&format!("{sid}{admin}{admin}")),
            name(&format!("{sid}{admin} ")),
            name(&format!("{sid}{admin}x")),
            name(&format!("{sid}-ADMIN")),
            name(&format!("s-1-5-21-1-2-3-1001{admin}")),
            name(admin),
            name(&format!("S-1-5{}{admin}", "-1".repeat(200))),
            format!("{}-share-{sid}{admin}", crabitty_brand::DIR_NAME),
        ] {
            assert_eq!(pipe_daemon(&bad), None, "{bad:?}");
        }
        // Each daemon once, ordinary before elevated, SYSTEM's left out,
        // bounded.
        let names = vec![
            name(&format!("{sid}{admin}")),
            name("S-1-5-21-1-2-3-1002"),
            name(sid),
            name(&format!("{sid}{admin}")),
            name(&format!("S-1-5-18{admin}")),
            "InitShutdown".to_owned(),
        ];
        assert_eq!(
            daemons_from(&names),
            vec![
                PipeDaemon {
                    sid: sid.into(),
                    elevated: false
                },
                PipeDaemon {
                    sid: sid.into(),
                    elevated: true
                },
                PipeDaemon {
                    sid: "S-1-5-21-1-2-3-1002".into(),
                    elevated: false
                },
            ]
        );
        let many: Vec<String> = (0..(ACCOUNTS_MAX as u32 + 50))
            .map(|i| name(&format!("S-1-5-21-1-2-3-{i}{admin}")))
            .collect();
        assert_eq!(daemons_from(&many).len(), ACCOUNTS_MAX);
    }

    /// Broken, this shows a daemon that is not there reported as one that
    /// failed, or a refused connection reported as no daemon.
    #[test]
    fn a_missing_daemon_is_absent_and_a_refused_one_failed() {
        let hello = HelloOptions::new(crabitty_session_proto::msg::ClientKind::Ctl, "0.0.0");
        assert_eq!(
            list_with(
                "S-1-5-21-1-2-3-1001",
                &|_| Err(TransportError::NotRunning),
                hello.clone()
            ),
            Listed::Absent
        );
        assert_eq!(
            list_with(
                "S-1-5-21-1-2-3-1001",
                &|_| Err(TransportError::Peer(
                    "the pipe belongs to another account".into()
                )),
                hello
            ),
            Listed::Failed
        );
    }
}
