//! Server-side validation: a decoded [`Request`] becomes an
//! [`InstanceRequest`] of plain platform types, or a message for
//! [`Response::Failed`](crate::Response::Failed). Everything here is
//! untrusted input, even from the same user.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::{MAX_PROFILE_BYTES, MAX_TOKEN_BYTES, OsBytes, Request};

// Version 2 adds `OpenSession` (remote-sessions spec 8.3): validated into
// an [`OpenSessionWindow`], queued apart from the version-1 kinds.

/// A validated request, for the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstanceRequest {
    /// Open a window or a tab.
    Open(OpenWindow),
    /// Bring the most recently focused window to the front.
    Activate {
        /// Activation token for the compositor (opaque text).
        activation_token: Option<String>,
    },
}

/// A validated [`OpenRequest`](crate::OpenRequest). The fields map one to
/// one onto `hermitty_core::instance::WindowRequest` (with `as_tab`
/// resolved against `instance.open` when `None`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenWindow {
    /// Profile name: 1 to 256 bytes, no control characters. Whether it
    /// exists is the UI thread's question.
    pub profile: Option<String>,
    /// `-e` argument vector (never joined, never given to a shell); no
    /// argument contains NUL.
    pub command: Vec<OsString>,
    /// An absolute path that was an existing directory when validated.
    pub working_directory: Option<PathBuf>,
    /// `--tab` (`Some(true)`); `None` follows `instance.open`.
    pub as_tab: Option<bool>,
    /// Activation token for the compositor (opaque text, no control
    /// characters, at most 4 KiB).
    pub activation_token: Option<String>,
}

/// A validated [`OpenSessionRequest`](crate::OpenSessionRequest)
/// (version 2; remote-sessions spec 8.3), for the UI thread, which opens a
/// session window through the core's `SessionConnector`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenSessionWindow {
    /// SSH alias (spec 7.2's rule: 1 to 255 bytes, no leading `-`, no
    /// white space, control characters, quotes, `#`, `=`, `\` or `* ? ! ,`);
    /// `None`: the local daemon.
    pub host: Option<String>,
    /// Session name or prefix (`[A-Za-z0-9._-]`, 1 to 64, optionally after
    /// `tmux:`); for `tmux`, a tmux session name (1 to 64 bytes, no control
    /// characters). `None`: the most recent session.
    pub session: Option<String>,
    /// Create the session.
    pub new: bool,
    /// tmux control mode (never together with `new`).
    pub tmux: bool,
    /// Role `ReadOnly`.
    pub read_only: bool,
    /// View `Independent`.
    pub independent: bool,
    /// New session: profile name (as [`OpenWindow::profile`]).
    pub profile: Option<String>,
    /// New session: the first pane's directory, unchecked here (no NUL; the
    /// daemon's host resolves and checks it).
    pub working_directory: Option<PathBuf>,
    /// New session: the first pane's program; no argument contains NUL.
    pub command: Vec<OsString>,
    /// Activation token (as [`OpenWindow::activation_token`]).
    pub activation_token: Option<String>,
}

/// What [`validate`] accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Validated {
    /// A version-1 kind.
    Instance(InstanceRequest),
    /// `OpenSession` (version 2).
    Session(OpenSessionWindow),
}

/// The SSH alias rule of remote-sessions spec 7.2.
fn host_is_valid(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= crate::MAX_HOST_BYTES
        && !h.starts_with('-')
        && !h.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(
                    c,
                    '"' | '\'' | '`' | '#' | '=' | '\\' | '*' | '?' | '!' | ','
                )
        })
}

/// A session name or prefix (remote-sessions spec 8.2, 11.1).
fn session_is_valid(s: &str) -> bool {
    let plain = |n: &str| {
        !n.is_empty()
            && n.len() <= 64
            && n.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    match s.strip_prefix("tmux:") {
        Some(rest) => plain(rest),
        None => plain(s),
    }
}

/// A tmux session name: 1 to 64 bytes without control characters.
fn tmux_session_is_valid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && !s.chars().any(char::is_control)
}

fn validate_session(o: crate::OpenSessionRequest) -> Result<OpenSessionWindow, String> {
    o.check().map_err(|e| e.to_string())?;
    if let Some(h) = &o.host
        && !host_is_valid(h)
    {
        return Err("invalid SSH host alias".into());
    }
    if let Some(s) = &o.session {
        let ok = if o.tmux {
            tmux_session_is_valid(s)
        } else {
            session_is_valid(s)
        };
        if !ok {
            return Err("invalid session name".into());
        }
    }
    if o.tmux && o.new {
        return Err("a tmux attach cannot create a session".into());
    }
    if !o.new && (o.profile.is_some() || o.working_directory.is_some() || !o.command.is_empty()) {
        return Err("a profile, directory or program needs a new session".into());
    }
    if let Some(p) = &o.profile
        && !profile_is_valid(p)
    {
        return Err("invalid profile name".into());
    }
    let command = o
        .command
        .iter()
        .map(|a| os_string(a, "an argument"))
        .collect::<Result<Vec<_>, _>>()?;
    let working_directory = match &o.working_directory {
        None => None,
        Some(b) => Some(PathBuf::from(os_string(b, "working directory")?)),
    };
    Ok(OpenSessionWindow {
        host: o.host,
        session: o.session,
        new: o.new,
        tmux: o.tmux,
        read_only: o.read_only,
        independent: o.independent,
        profile: o.profile,
        working_directory,
        command,
        activation_token: check_token(o.activation_token)?,
    })
}

/// Non-empty, within the cap, no control characters (it reaches GTK and
/// the compositor as a C string).
pub(crate) fn token_is_valid(t: &str) -> bool {
    !t.is_empty() && t.len() <= MAX_TOKEN_BYTES && !t.chars().any(char::is_control)
}

fn profile_is_valid(p: &str) -> bool {
    !p.is_empty() && p.len() <= MAX_PROFILE_BYTES && !p.chars().any(char::is_control)
}

fn os_string(b: &OsBytes, what: &str) -> Result<OsString, String> {
    let s = b
        .to_os_string()
        .ok_or_else(|| format!("{what} is not a valid OS string"))?;
    if b.0.is_empty() && what == "working directory" {
        return Err("the working directory is empty".into());
    }
    #[cfg(unix)]
    let has_nul = b.0.contains(&0);
    #[cfg(not(unix))]
    let has_nul = b.0.as_chunks::<2>().0.contains(&[0, 0]);
    if has_nul {
        return Err(format!("{what} contains NUL"));
    }
    Ok(s)
}

fn check_token(t: Option<String>) -> Result<Option<String>, String> {
    match t {
        Some(t) if !token_is_valid(&t) => Err("invalid activation token".into()),
        t => Ok(t),
    }
}

/// Validates a request (caps, encodings, the working directory).
pub(crate) fn validate(req: Request) -> Result<Validated, String> {
    match req {
        Request::OpenSession(o) => validate_session(o).map(Validated::Session),
        other => validate_v1(other).map(Validated::Instance),
    }
}

fn validate_v1(req: Request) -> Result<InstanceRequest, String> {
    match req {
        Request::OpenSession(_) => Err("not a version-1 request".into()),
        Request::Activate { activation_token } => Ok(InstanceRequest::Activate {
            activation_token: check_token(activation_token)?,
        }),
        Request::Open(o) => {
            o.check().map_err(|e| e.to_string())?;
            if let Some(p) = &o.profile
                && !profile_is_valid(p)
            {
                return Err("invalid profile name".into());
            }
            let command = o
                .command
                .iter()
                .map(|a| os_string(a, "an argument"))
                .collect::<Result<Vec<_>, _>>()?;
            let working_directory = match &o.working_directory {
                None => None,
                Some(b) => {
                    let p = PathBuf::from(os_string(b, "working directory")?);
                    if !p.is_absolute() {
                        return Err("the working directory is not an absolute path".into());
                    }
                    // The one file-system access a request causes: is it a
                    // directory (following symlinks, as `chdir` will)?
                    if !std::fs::metadata(&p).is_ok_and(|m| m.is_dir()) {
                        return Err(format!("{} is not a directory", p.display()));
                    }
                    Some(p)
                }
            };
            Ok(InstanceRequest::Open(OpenWindow {
                profile: o.profile,
                command,
                working_directory,
                as_tab: o.as_tab,
                activation_token: check_token(o.activation_token)?,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MAX_ARG_BYTES, MAX_ARGS, OpenRequest};

    fn open(o: OpenRequest) -> Result<InstanceRequest, String> {
        match validate(Request::Open(o))? {
            Validated::Instance(i) => Ok(i),
            Validated::Session(_) => panic!("an Open became a session"),
        }
    }

    fn session(o: crate::OpenSessionRequest) -> Result<OpenSessionWindow, String> {
        match validate(Request::OpenSession(o))? {
            Validated::Session(s) => Ok(s),
            Validated::Instance(_) => panic!("an OpenSession became a window"),
        }
    }

    #[test]
    fn a_session_request_validates() {
        let w = session(crate::OpenSessionRequest {
            host: Some("prod-1.example".into()),
            session: Some("work".into()),
            new: true,
            read_only: true,
            profile: Some("fish".into()),
            working_directory: Some(bytes("~/src")),
            command: vec![bytes("htop"), bytes("; rm -rf ~")],
            activation_token: Some("tok".into()),
            ..crate::OpenSessionRequest::default()
        })
        .unwrap();
        assert_eq!(w.host.as_deref(), Some("prod-1.example"));
        assert_eq!(w.session.as_deref(), Some("work"));
        assert!(w.new && w.read_only && !w.independent && !w.tmux);
        // The directory belongs to the daemon's host: no local check.
        assert_eq!(w.working_directory, Some(PathBuf::from("~/src")));
        assert_eq!(w.command, [OsString::from("htop"), "; rm -rf ~".into()]);
        // The minimal request: the local daemon's most recent session.
        assert_eq!(
            session(crate::OpenSessionRequest::default()).unwrap(),
            OpenSessionWindow::default()
        );
        // tmux session names may hold spaces.
        let t = session(crate::OpenSessionRequest {
            tmux: true,
            session: Some("my work".into()),
            ..crate::OpenSessionRequest::default()
        })
        .unwrap();
        assert!(t.tmux);
    }

    #[test]
    fn hostile_session_requests_are_refused() {
        let base = crate::OpenSessionRequest::default;
        let cases = [
            crate::OpenSessionRequest {
                host: Some("-oProxyCommand=sh".into()),
                ..base()
            },
            crate::OpenSessionRequest {
                host: Some("a b".into()),
                ..base()
            },
            crate::OpenSessionRequest {
                host: Some(String::new()),
                ..base()
            },
            crate::OpenSessionRequest {
                host: Some("h".repeat(crate::MAX_HOST_BYTES + 1)),
                ..base()
            },
            crate::OpenSessionRequest {
                session: Some("a;b".into()),
                ..base()
            },
            crate::OpenSessionRequest {
                session: Some("x".repeat(65)),
                ..base()
            },
            crate::OpenSessionRequest {
                tmux: true,
                session: Some("a\u{1b}b".into()),
                ..base()
            },
            crate::OpenSessionRequest {
                tmux: true,
                new: true,
                ..base()
            },
            crate::OpenSessionRequest {
                profile: Some("p".into()),
                ..base()
            },
            crate::OpenSessionRequest {
                new: true,
                profile: Some("a\nb".into()),
                ..base()
            },
            crate::OpenSessionRequest {
                new: true,
                command: vec![bytes("a"); MAX_ARGS + 1],
                ..base()
            },
            crate::OpenSessionRequest {
                activation_token: Some("t\u{7}".into()),
                ..base()
            },
        ];
        for c in cases {
            assert!(session(c.clone()).is_err(), "accepted {c:?}");
        }
        #[cfg(unix)]
        assert!(
            session(crate::OpenSessionRequest {
                new: true,
                working_directory: Some(OsBytes(b"/a\0b".to_vec())),
                ..base()
            })
            .is_err()
        );
    }

    fn bytes(s: &str) -> OsBytes {
        OsBytes::from_os_str(s.as_ref())
    }

    #[test]
    fn a_full_request_validates() {
        let dir = std::env::temp_dir();
        let r = open(OpenRequest {
            command: vec![bytes("vim"), bytes("a b; rm -rf ~")],
            working_directory: Some(OsBytes::from_os_str(dir.as_os_str())),
            profile: Some("fish".into()),
            as_tab: Some(true),
            activation_token: Some("token-1".into()),
        })
        .unwrap();
        let InstanceRequest::Open(w) = r else {
            panic!("open")
        };
        // Arguments stay separate, shell metacharacters untouched.
        assert_eq!(w.command, [OsString::from("vim"), "a b; rm -rf ~".into()]);
        assert_eq!(w.working_directory.as_deref(), Some(dir.as_path()));
        assert_eq!(w.profile.as_deref(), Some("fish"));
        assert_eq!(w.as_tab, Some(true));
    }

    #[test]
    fn hostile_fields_are_refused() {
        let cases = [
            OpenRequest {
                working_directory: Some(bytes("relative/dir")),
                ..OpenRequest::default()
            },
            OpenRequest {
                working_directory: Some(bytes("/nonexistent/ipc-test-dir")),
                ..OpenRequest::default()
            },
            OpenRequest {
                working_directory: Some(OsBytes(Vec::new())),
                ..OpenRequest::default()
            },
            OpenRequest {
                profile: Some(String::new()),
                ..OpenRequest::default()
            },
            OpenRequest {
                profile: Some("a\u{1b}[31m".into()),
                ..OpenRequest::default()
            },
            OpenRequest {
                profile: Some("p".repeat(MAX_PROFILE_BYTES + 1)),
                ..OpenRequest::default()
            },
            OpenRequest {
                activation_token: Some("t\0".into()),
                ..OpenRequest::default()
            },
            OpenRequest {
                activation_token: Some("t".repeat(MAX_TOKEN_BYTES + 1)),
                ..OpenRequest::default()
            },
            OpenRequest {
                command: vec![bytes("a"); MAX_ARGS + 1],
                ..OpenRequest::default()
            },
            OpenRequest {
                command: vec![OsBytes(vec![b'x'; MAX_ARG_BYTES + 1])],
                ..OpenRequest::default()
            },
        ];
        for c in cases {
            assert!(open(c.clone()).is_err(), "accepted {c:?}");
        }
        #[cfg(unix)]
        assert!(
            open(OpenRequest {
                command: vec![OsBytes(b"a\0b".to_vec())],
                ..OpenRequest::default()
            })
            .is_err()
        );
        #[cfg(unix)]
        {
            // A file, not a directory.
            let file = std::env::current_exe().unwrap();
            assert!(
                open(OpenRequest {
                    working_directory: Some(OsBytes::from_os_str(file.as_os_str())),
                    ..OpenRequest::default()
                })
                .is_err()
            );
        }
        assert!(
            validate(Request::Activate {
                activation_token: Some("\u{7}".into())
            })
            .is_err()
        );
    }

    #[test]
    fn caps_are_inclusive() {
        let r = open(OpenRequest {
            command: vec![OsBytes(vec![b'x'; MAX_ARG_BYTES])],
            profile: Some("p".repeat(MAX_PROFILE_BYTES)),
            activation_token: Some("t".repeat(MAX_TOKEN_BYTES)),
            ..OpenRequest::default()
        });
        assert!(r.is_ok(), "{r:?}");
    }
}
