//! Server-side validation: a decoded [`Request`] becomes an
//! [`InstanceRequest`] of plain platform types, or a message for
//! [`Response::Failed`](crate::Response::Failed). Everything here is
//! untrusted input, even from the same user.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::{MAX_PROFILE_BYTES, MAX_TOKEN_BYTES, OsBytes, Request};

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
pub(crate) fn validate(req: Request) -> Result<InstanceRequest, String> {
    match req {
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
        validate(Request::Open(o))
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
                working_directory: Some(bytes("/nonexistent/hermitty-test-dir")),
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
