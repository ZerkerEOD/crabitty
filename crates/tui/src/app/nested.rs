//! The nesting check (spec 8.3): inside a pane of a session (the pane's
//! `<P>_SESSION` variable, 5.11), attaching to the **same** session would
//! draw the session inside itself, so it is refused; attaching to another
//! session works with a warning. `--nested` overrides both.

use std::ffi::OsStr;
use std::path::Path;

use hermitty_core::env::SessionEnv;

/// Where the client runs relative to the target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Nesting {
    /// Not inside a session pane (or the variable does not parse).
    Outside,
    /// Inside a pane of the target session itself.
    Same,
    /// Inside a pane of another session.
    Other,
}

/// Classifies: `env` is the `<P>_SESSION` value, if set; `endpoint` the
/// daemon socket the client attaches through (`None` for a remote host);
/// `target` the session id the attach resolves to, when known.
#[must_use]
pub fn classify(env: Option<&OsStr>, endpoint: Option<&Path>, target: Option<u64>) -> Nesting {
    let Some(here) = env.and_then(SessionEnv::parse) else {
        return Nesting::Outside;
    };
    match (endpoint, target) {
        (Some(e), Some(t)) if same_path(&here.socket, e) && here.session == t => Nesting::Same,
        _ => Nesting::Other,
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// The verdict: `Err` refuses with a message; `Ok(Some)` warns.
///
/// # Errors
/// Attaching to the session the client runs in, without `--nested`.
pub fn verdict(n: &Nesting, nested_flag: bool) -> Result<Option<String>, String> {
    match (n, nested_flag) {
        (Nesting::Outside, _) | (_, true) => Ok(None),
        (Nesting::Same, false) => {
            Err("refusing to attach a session from inside itself (use --nested to force it)".into())
        }
        (Nesting::Other, false) => Ok(Some("attaching from inside another session's pane".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::PathBuf;

    fn value(path: &str, id: u64) -> OsString {
        SessionEnv {
            socket: PathBuf::from(path),
            session: id,
            epoch: 7,
        }
        .value()
    }

    #[test]
    fn outside_any_session() {
        assert_eq!(
            classify(None, Some(Path::new("/s")), Some(1)),
            Nesting::Outside
        );
        let bad = OsString::from("garbage");
        assert_eq!(
            classify(Some(&bad), Some(Path::new("/s")), Some(1)),
            Nesting::Outside
        );
        assert_eq!(verdict(&Nesting::Outside, false), Ok(None));
    }

    #[test]
    fn same_session_is_refused_unless_nested() {
        let v = value("/run/u/sock,with,commas", 3);
        let n = classify(
            Some(&v),
            Some(Path::new("/run/u/sock,with,commas")),
            Some(3),
        );
        assert_eq!(n, Nesting::Same);
        assert!(verdict(&n, false).is_err());
        assert_eq!(verdict(&n, true), Ok(None));
    }

    #[test]
    fn other_sessions_and_hosts_warn() {
        let v = value("/run/u/sock", 3);
        let other = classify(Some(&v), Some(Path::new("/run/u/sock")), Some(4));
        assert_eq!(other, Nesting::Other);
        assert!(verdict(&other, false).unwrap().is_some());
        let remote = classify(Some(&v), None, Some(3));
        assert_eq!(remote, Nesting::Other);
        let unknown = classify(Some(&v), Some(Path::new("/run/u/sock")), None);
        assert_eq!(unknown, Nesting::Other);
        let elsewhere = classify(Some(&v), Some(Path::new("/run/other/sock")), Some(3));
        assert_eq!(elsewhere, Nesting::Other);
    }
}
