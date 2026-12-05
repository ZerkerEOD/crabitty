//! Server-side validation: a decoded [`Request`] becomes an
//! [`InstanceRequest`] of plain platform types, or a message for
//! [`Response::Failed`](crate::Response::Failed). Everything here is
//! untrusted input, even from the same user.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::{MAX_PROFILE_BYTES, MAX_TOKEN_BYTES, OsBytes, Request};

// Version 2 adds `OpenSession` (remote-sessions spec 8.3): validated into
// an [`OpenSessionWindow`], queued apart from the version-1 kinds. Version
// 5's `OpenSessionNoted` becomes the same, with its note.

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
/// one onto `crabitty_core::instance::WindowRequest` (with `as_tab`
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
    /// Version 5 ([`Request::OpenSessionNoted`]): the sentence the new
    /// window shows once, at most [`MAX_NOTE_BYTES`](crate::MAX_NOTE_BYTES)
    /// bytes of UTF-8. Only its length was checked: it may still hold
    /// control characters, so the UI thread cleans it
    /// (`crabitty_core::launch::clean_note`) before a window shows it.
    /// `None` for an `OpenSession`.
    pub note: Option<String>,
}

/// A validated version-3 request about the instance's plain windows, for
/// the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowsRequest {
    /// [`Request::Windows`]: answer [`Response::Windows`](crate::Response::Windows).
    List,
    /// [`Request::Promote`].
    Promote(PromoteWindow),
    /// [`Request::Inside`]: answer
    /// [`Response::Inside`](crate::Response::Inside) from the peer's
    /// process id.
    Inside,
}

/// A validated [`Request::Promote`]: both names follow the name rule
/// ([`window_name_is_valid`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromoteWindow {
    /// The window's exact name; `None`: the window the requesting process
    /// runs in.
    pub window: Option<String>,
    /// Keep the window open as a window of the new session.
    pub keep_open: bool,
    /// Another name, set before the hand-over.
    pub name: Option<String>,
    /// The requester may run inside the window it names.
    pub nested: bool,
}

/// A validated version-4 request about layout files, for the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutRequest {
    /// [`Request::LayoutApply`]: answer
    /// [`Response::LayoutApplied`](crate::Response::LayoutApplied).
    Apply(ApplyLayout),
    /// [`Request::LayoutSave`]: answer
    /// [`Response::LayoutSaved`](crate::Response::LayoutSaved).
    Save(SaveLayout),
}

/// A validated [`Request::LayoutApply`]. Nothing about the file itself has
/// been checked: the path was not opened here. The UI thread reads the
/// file, compares its hash and decides about trust.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyLayout {
    /// An absolute path of at most
    /// [`MAX_LAYOUT_PATH_BYTES`](crate::MAX_LAYOUT_PATH_BYTES) without NUL.
    pub path: PathBuf,
    /// The SHA-256 of the bytes the client read.
    pub file_hash: [u8; 32],
    /// The client's claim that the file is one of the user's own layouts.
    pub user: bool,
}

/// A validated [`Request::LayoutSave`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveLayout {
    /// Only this window (the name rule, [`window_name_is_valid`]).
    pub window: Option<String>,
    /// Write the programs that were started with an argument list.
    pub with_commands: bool,
}

/// What [`validate`] accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Validated {
    /// A version-1 kind.
    Instance(InstanceRequest),
    /// `OpenSession` (version 2).
    Session(OpenSessionWindow),
    /// `Windows`, `Promote` or `Inside` (version 3).
    Windows(WindowsRequest),
    /// `LayoutApply` or `LayoutSave` (version 4).
    Layout(LayoutRequest),
}

/// The name rule of a window and of a session: `[A-Za-z0-9._-]`, 1 to
/// [`MAX_WINDOW_NAME_BYTES`](crate::MAX_WINDOW_NAME_BYTES) bytes.
#[must_use]
pub fn window_name_is_valid(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= crate::MAX_WINDOW_NAME_BYTES
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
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
    match s.strip_prefix("tmux:") {
        Some(rest) => window_name_is_valid(rest),
        None => window_name_is_valid(s),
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
        note: None,
    })
}

/// A version-5 session window with its note: the session request is
/// validated as an `OpenSession`; the note only for its length (the
/// decoder has made sure it is UTF-8).
fn validate_noted(
    open: crate::OpenSessionRequest,
    note: Option<String>,
) -> Result<OpenSessionWindow, String> {
    if note
        .as_ref()
        .is_some_and(|n| n.len() > crate::MAX_NOTE_BYTES)
    {
        return Err("the note for the new window is too long".into());
    }
    let mut w = validate_session(open)?;
    w.note = note;
    Ok(w)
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
        Request::OpenSessionNoted { open, note } => {
            validate_noted(open, note).map(Validated::Session)
        }
        Request::Windows => Ok(Validated::Windows(WindowsRequest::List)),
        Request::Inside => Ok(Validated::Windows(WindowsRequest::Inside)),
        Request::Promote {
            window,
            keep_open,
            name,
            nested,
        } => {
            let bad = |n: &Option<String>| n.as_deref().is_some_and(|n| !window_name_is_valid(n));
            if bad(&window) {
                return Err("invalid window name".into());
            }
            if bad(&name) {
                return Err("invalid session name".into());
            }
            Ok(Validated::Windows(WindowsRequest::Promote(PromoteWindow {
                window,
                keep_open,
                name,
                nested,
            })))
        }
        Request::LayoutApply {
            path,
            file_hash,
            user,
        } => {
            if path.0.is_empty() || path.0.len() > crate::MAX_LAYOUT_PATH_BYTES {
                return Err("invalid layout file path".into());
            }
            let path = PathBuf::from(os_string(&path, "the layout file's path")?);
            if !path.is_absolute() {
                return Err("the layout file's path is not an absolute path".into());
            }
            Ok(Validated::Layout(LayoutRequest::Apply(ApplyLayout {
                path,
                file_hash,
                user,
            })))
        }
        Request::LayoutSave {
            window,
            with_commands,
        } => {
            if window.as_deref().is_some_and(|w| !window_name_is_valid(w)) {
                return Err("invalid window name".into());
            }
            Ok(Validated::Layout(LayoutRequest::Save(SaveLayout {
                window,
                with_commands,
            })))
        }
        other => validate_v1(other).map(Validated::Instance),
    }
}

fn validate_v1(req: Request) -> Result<InstanceRequest, String> {
    match req {
        Request::OpenSession(_)
        | Request::OpenSessionNoted { .. }
        | Request::Windows
        | Request::Promote { .. }
        | Request::Inside
        | Request::LayoutApply { .. }
        | Request::LayoutSave { .. } => Err("not a version-1 request".into()),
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
            other => panic!("an Open became {other:?}"),
        }
    }

    fn session(o: crate::OpenSessionRequest) -> Result<OpenSessionWindow, String> {
        match validate(Request::OpenSession(o))? {
            Validated::Session(s) => Ok(s),
            other => panic!("an OpenSession became {other:?}"),
        }
    }

    fn promote(window: Option<&str>, name: Option<&str>) -> Result<Validated, String> {
        validate(Request::Promote {
            window: window.map(str::to_owned),
            keep_open: true,
            name: name.map(str::to_owned),
            nested: false,
        })
    }

    #[test]
    fn the_window_requests_validate() {
        assert_eq!(
            validate(Request::Windows).unwrap(),
            Validated::Windows(WindowsRequest::List)
        );
        assert_eq!(
            validate(Request::Inside).unwrap(),
            Validated::Windows(WindowsRequest::Inside)
        );
        assert_eq!(
            validate(Request::Promote {
                window: Some("default-1".into()),
                keep_open: false,
                name: Some("work.2_a".into()),
                nested: true,
            })
            .unwrap(),
            Validated::Windows(WindowsRequest::Promote(PromoteWindow {
                window: Some("default-1".into()),
                keep_open: false,
                name: Some("work.2_a".into()),
                nested: true,
            }))
        );
        // No name at all: the requester's own window, its name kept.
        assert!(promote(None, None).is_ok());
        // The longest name is a name.
        let longest = "n".repeat(crate::MAX_WINDOW_NAME_BYTES);
        assert!(promote(Some(&longest), Some(&longest)).is_ok());
    }

    #[test]
    fn bad_window_names_are_refused() {
        let long = "n".repeat(crate::MAX_WINDOW_NAME_BYTES + 1);
        for bad in [
            "",
            "a b",
            "a/b",
            "../x",
            "tmux:work",
            "caf\u{e9}",
            "a\nb",
            "a\u{1b}[2J",
            "-\0",
            long.as_str(),
        ] {
            assert_eq!(
                promote(Some(bad), None).unwrap_err(),
                "invalid window name",
                "{bad:?}"
            );
            assert_eq!(
                promote(None, Some(bad)).unwrap_err(),
                "invalid session name",
                "{bad:?}"
            );
            assert!(!window_name_is_valid(bad));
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

    fn noted(
        open: crate::OpenSessionRequest,
        note: Option<String>,
    ) -> Result<OpenSessionWindow, String> {
        match validate(Request::OpenSessionNoted { open, note })? {
            Validated::Session(s) => Ok(s),
            other => panic!("an OpenSessionNoted became {other:?}"),
        }
    }

    // Broken, this would show the note lost between the wire and the UI
    // thread, or a noted request validated less strictly than a plain one.
    #[test]
    fn a_noted_session_request_validates_as_a_plain_one_with_its_note() {
        let open = crate::OpenSessionRequest {
            session: Some("work".into()),
            read_only: true,
            ..crate::OpenSessionRequest::default()
        };
        let w = noted(open.clone(), Some("Also open in: a phone.".into())).unwrap();
        assert_eq!(w.note.as_deref(), Some("Also open in: a phone."));
        let plain = session(open.clone()).unwrap();
        assert_eq!(plain.note, None);
        assert_eq!(
            OpenSessionWindow {
                note: None,
                ..w.clone()
            },
            plain
        );
        // Without a note: exactly the plain request.
        assert_eq!(noted(open.clone(), None).unwrap(), plain);
        // Control characters are left for the instance to clean: only
        // the length is this crate's to judge.
        let raw = "a\u{1b}[2J\nb\u{202e}";
        assert_eq!(
            noted(open.clone(), Some(raw.into()))
                .unwrap()
                .note
                .as_deref(),
            Some(raw)
        );
        // The longest note passes.
        let most = "n".repeat(crate::MAX_NOTE_BYTES);
        assert_eq!(noted(open, Some(most.clone())).unwrap().note, Some(most));
    }

    // Broken, this would show a note longer than a window keeps reaching
    // the UI thread, or a hostile session request slipping through
    // because it carries a note.
    #[test]
    fn a_noted_request_over_the_cap_or_hostile_is_refused() {
        let over = "n".repeat(crate::MAX_NOTE_BYTES + 1);
        assert_eq!(
            noted(crate::OpenSessionRequest::default(), Some(over)).unwrap_err(),
            "the note for the new window is too long"
        );
        for open in [
            crate::OpenSessionRequest {
                host: Some("-oProxyCommand=sh".into()),
                ..crate::OpenSessionRequest::default()
            },
            crate::OpenSessionRequest {
                tmux: true,
                new: true,
                ..crate::OpenSessionRequest::default()
            },
            crate::OpenSessionRequest {
                activation_token: Some("t\u{7}".into()),
                ..crate::OpenSessionRequest::default()
            },
        ] {
            assert!(
                noted(open.clone(), Some("fine".into())).is_err(),
                "accepted {open:?}"
            );
        }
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

    #[cfg(unix)]
    fn apply(path: &[u8]) -> Result<Validated, String> {
        validate(Request::LayoutApply {
            path: OsBytes(path.to_vec()),
            file_hash: [9; 32],
            user: false,
        })
    }

    fn save(window: Option<&str>) -> Result<Validated, String> {
        validate(Request::LayoutSave {
            window: window.map(str::to_owned),
            with_commands: true,
        })
    }

    #[cfg(unix)]
    #[test]
    fn the_layout_requests_validate() {
        assert_eq!(
            apply(b"/home/u/work/dev.toml").unwrap(),
            Validated::Layout(LayoutRequest::Apply(ApplyLayout {
                path: PathBuf::from("/home/u/work/dev.toml"),
                file_hash: [9; 32],
                user: false,
            }))
        );
        // The path is not opened here: a file that does not exist is the
        // UI thread's to report.
        assert!(apply(b"/nonexistent/x.toml").is_ok());
        let mut longest = vec![b'/'];
        longest.resize(crate::MAX_LAYOUT_PATH_BYTES, b'a');
        assert!(apply(&longest).is_ok());
    }

    #[test]
    fn the_request_to_save_a_layout_validates() {
        assert_eq!(
            save(Some("default-1")).unwrap(),
            Validated::Layout(LayoutRequest::Save(SaveLayout {
                window: Some("default-1".into()),
                with_commands: true,
            }))
        );
        assert!(save(None).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn hostile_layout_requests_are_refused() {
        let mut long = vec![b'/'];
        long.resize(crate::MAX_LAYOUT_PATH_BYTES + 1, b'a');
        for bad in [
            &b""[..],
            b"dev.toml",
            b"./dev.toml",
            b"~/dev.toml",
            b"/home/u/a\0b.toml",
            &long,
        ] {
            assert!(apply(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn a_hostile_window_name_to_save_is_refused() {
        let long = "n".repeat(crate::MAX_WINDOW_NAME_BYTES + 1);
        for bad in [
            "",
            "a b",
            "a/b",
            "../x",
            "a\nb",
            "a\u{1b}[2J",
            long.as_str(),
        ] {
            assert_eq!(
                save(Some(bad)).unwrap_err(),
                "invalid window name",
                "{bad:?}"
            );
        }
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
