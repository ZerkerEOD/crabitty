//! Starting the session daemon when the person logs in, on every system:
//! a user unit enabled in the user manager (Linux, [`linux`]), an agent in
//! `~/Library/LaunchAgents` (macOS, `macos`), a value under the account's
//! `Run` key (Windows, [`windows`]). The command
//! `sessiond --at-login on|off|status` comes here; the setting
//! `[sessiond] start_at_login` runs the same command when it is saved.
//!
//! Each system's part is a plan made of plain data (files to write,
//! programs to run with their arguments) and the answers it reads, so every
//! system tests the plans; only the few lines that carry a plan out are
//! compiled for their own system. [`status`] reports what the system says,
//! never what was asked last.
//!
//! The root account (and on Windows the SYSTEM account) does not log in to
//! a desktop: every word is refused for it.
//!
//! With `<P>_SESSIOND_START_DEBUG` set, every program run and its answer is
//! written to standard error.

#![cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub mod linux;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod macos;
pub mod windows;

/// What the system does at login now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// The daemon is started at login.
    pub on: bool,
    /// A sentence when the system's state needs a word more (for example,
    /// switched off in the system's own settings).
    pub note: Option<String>,
}

/// Why a word did not do what it was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Refused before anything changed: the account, the system or the
    /// install does not allow it. The sentence says why.
    Refused(String),
    /// Something the system was asked failed. The sentence says what.
    Failed(String),
}

impl Error {
    /// The sentence a person reads.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Refused(m) | Self::Failed(m) => m,
        }
    }

    /// Whether it was refused before anything changed.
    #[must_use]
    pub fn refused(&self) -> bool {
        matches!(self, Self::Refused(_))
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for Error {}

/// The sentence for the root account, on Linux and macOS.
#[must_use]
pub fn root_refusal() -> String {
    format!(
        "The root account does not log in to a desktop, so the daemon is not started at login \
         for it; start root's daemon with `{} sessiond --start` when it is needed.",
        crabitty_brand::BINARY_NAME
    )
}

/// The sentence for the system's own accounts on Windows (SYSTEM, local
/// service, network service).
#[must_use]
pub fn system_account_refusal() -> String {
    "The SYSTEM account does not sign in to a desktop, so the daemon is not started at sign-in \
     for it."
        .to_owned()
}

/// The sentence on a system with none of the three ways.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
const NOT_HERE: &str = "Starting the daemon at login is not available on this system.";

/// Starts the daemon at login from now on (`true`), or no longer
/// (`false`). `session_binary` is the session executable, the program a
/// login starts (on Windows the launcher beside it or in the folder above
/// it is started instead, see [`windows`]).
pub fn set(on: bool, session_binary: &Path) -> Result<(), Error> {
    refuse_system_accounts()?;
    #[cfg(target_os = "linux")]
    {
        linux::set(on, session_binary)
    }
    #[cfg(target_os = "macos")]
    {
        macos::set(on, session_binary)
    }
    #[cfg(windows)]
    {
        windows::set(on, session_binary)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (on, session_binary);
        Err(Error::Refused(NOT_HERE.into()))
    }
}

/// Whether the daemon is started at login, as the system says.
/// `session_binary` as for [`set`].
pub fn status(session_binary: &Path) -> Result<Status, Error> {
    refuse_system_accounts()?;
    #[cfg(target_os = "linux")]
    {
        let _ = session_binary;
        linux::status()
    }
    #[cfg(target_os = "macos")]
    {
        let _ = session_binary;
        macos::status()
    }
    #[cfg(windows)]
    {
        windows::status(session_binary)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = session_binary;
        Err(Error::Refused(NOT_HERE.into()))
    }
}

/// Root (Unix) and the system's own accounts (Windows) are refused.
fn refuse_system_accounts() -> Result<(), Error> {
    #[cfg(unix)]
    if crabitty_privilege::uid::is_root() {
        return Err(Error::Refused(root_refusal()));
    }
    #[cfg(windows)]
    if crabitty_ipc::endpoint::user_sid().is_ok_and(|sid| windows::system_account(&sid)) {
        return Err(Error::Refused(system_account_refusal()));
    }
    Ok(())
}

// ------------------------------------------------------------- programs

/// One program a plan runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Call {
    /// The program: a bare name (found on `PATH`) or an absolute path.
    pub(crate) program: PathBuf,
    /// Its arguments.
    pub(crate) args: Vec<OsString>,
}

impl Call {
    pub(crate) fn new(program: impl Into<PathBuf>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(OsString::from).collect(),
        }
    }

    /// The call as a person would type it (for a sentence).
    pub(crate) fn words(&self) -> String {
        let name = self
            .program
            .file_name()
            .map_or_else(|| self.program.clone().into_os_string(), ToOwned::to_owned);
        let mut v = vec![name.to_string_lossy().into_owned()];
        v.extend(self.args.iter().map(|a| a.to_string_lossy().into_owned()));
        clean(&v.join(" "))
    }
}

/// What a program answered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Answer {
    /// It exited 0.
    pub(crate) ok: bool,
    /// Its standard output (at most [`OUTPUT_MAX`] bytes, lossy).
    pub(crate) out: String,
    /// Its standard error (the same bound).
    pub(crate) err: String,
}

/// How long one program may take.
const CALL_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The most of each output stream that is read.
const OUTPUT_MAX: u64 = 1 << 20;

/// Whether each call and its answer go to standard error.
fn debug() -> bool {
    std::env::var_os(format!(
        "{}_SESSIOND_START_DEBUG",
        crabitty_brand::ENV_PREFIX
    ))
    .is_some()
}

/// Runs `call` with null standard input and both outputs read, bounded by
/// [`CALL_WAIT`] (a program still running then is killed and counts as
/// failed). `Err` when it could not be started.
pub(crate) fn run(call: &Call) -> std::io::Result<Answer> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let mut cmd = Command::new(&call.program);
    cmd.args(&call.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.current_dir("/");
    let mut child = cmd.spawn()?;
    let reader = |r: Option<Box<dyn std::io::Read + Send>>| {
        r.map(|r| {
            std::thread::spawn(move || {
                let mut v = Vec::new();
                let _ = r.take(OUTPUT_MAX).read_to_end(&mut v);
                v
            })
        })
    };
    let out = reader(
        child
            .stdout
            .take()
            .map(|o| Box::new(o) as Box<dyn std::io::Read + Send>),
    );
    let err = reader(
        child
            .stderr
            .take()
            .map(|e| Box::new(e) as Box<dyn std::io::Read + Send>),
    );
    let deadline = Instant::now() + CALL_WAIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let text = |h: Option<std::thread::JoinHandle<Vec<u8>>>| {
        h.and_then(|h| h.join().ok())
            .map(|v| String::from_utf8_lossy(&v).into_owned())
            .unwrap_or_default()
    };
    let answer = Answer {
        ok: status.is_some_and(|s| s.success()),
        out: text(out),
        err: text(err),
    };
    if debug() {
        eprintln!(
            "at-login: {:?} {:?}: {:?}: {} | {}",
            call.program,
            call.args,
            status,
            answer.out.trim(),
            answer.err.trim()
        );
    }
    Ok(answer)
}

/// Runs `call` and requires success: `Err` with a sentence naming the
/// call and the first line it said otherwise.
pub(crate) fn expect(call: &Call) -> Result<Answer, Error> {
    match run(call) {
        Ok(a) if a.ok => Ok(a),
        Ok(a) => Err(Error::Failed(format!(
            "`{}` did not succeed{}.",
            call.words(),
            reason(&a.err)
                .or_else(|| reason(&a.out))
                .map_or_else(String::new, |r| format!(": {r}"))
        ))),
        Err(e) => Err(Error::Failed(format!(
            "`{}` could not be started: {}.",
            call.words(),
            clean(&e.to_string())
        ))),
    }
}

/// The first non-empty line of a program's message, cleaned.
pub(crate) fn reason(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| clean(l.trim_end_matches('.')))
}

/// Text from a program or a path, safe to show: control characters
/// dropped, at most 200 characters.
pub(crate) fn clean(text: &str) -> String {
    let mut out: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
    if text.chars().filter(|c| !c.is_control()).count() > 200 {
        out.push('…');
    }
    out
}

// ---------------------------------------------------------------- files

/// Reads a small text file (at most 256 KiB); `None` when it is missing,
/// larger or unreadable.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn read_small(path: &Path) -> Option<String> {
    use std::io::Read as _;
    let f = std::fs::File::open(path).ok()?;
    let mut v = Vec::new();
    f.take(256 * 1024 + 1).read_to_end(&mut v).ok()?;
    if v.len() > 256 * 1024 {
        return None;
    }
    String::from_utf8(v).ok()
}

/// Writes `text` to `file` whole or not at all: the folder is made when
/// missing (mode 0755) and must be a folder of this account; the text
/// goes into a new temporary file beside it (created exclusively, never
/// through a link, mode 0644), which is then renamed over `file` (a link
/// at `file` is replaced, never followed).
#[cfg(unix)]
pub(crate) fn write_file(file: &Path, text: &str) -> Result<(), Error> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};

    let failed = |e: &dyn std::fmt::Display| {
        Error::Failed(format!(
            "{} cannot be written: {}.",
            clean(&file.display().to_string()),
            clean(&e.to_string())
        ))
    };
    let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
        return Err(failed(&"it has no folder"));
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)
        .map_err(|e| failed(&e))?;
    let meta = std::fs::metadata(dir).map_err(|e| failed(&e))?;
    let uid = crabitty_privilege::uid::effective();
    if !meta.is_dir() || Some(meta.uid()) != uid {
        return Err(Error::Refused(format!(
            "{} is not a folder of this account, so nothing is written there.",
            clean(&dir.display().to_string())
        )));
    }
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(text.as_bytes())?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, file));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(failed(&e));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows a refusal counted as a failure (or the other
    /// way), or a sentence lost on the way to the person.
    #[test]
    fn an_error_keeps_its_kind_and_its_sentence() {
        let r = Error::Refused("no.".into());
        let f = Error::Failed("bad.".into());
        assert!(r.refused());
        assert!(!f.refused());
        assert_eq!(r.message(), "no.");
        assert_eq!(f.to_string(), "bad.");
        assert!(root_refusal().contains("root account does not log in to a desktop"));
        assert!(root_refusal().contains(&format!(
            "`{} sessiond --start`",
            crabitty_brand::BINARY_NAME
        )));
        assert!(system_account_refusal().contains("SYSTEM account does not sign in"));
    }

    /// Broken, these show a program's message reaching a terminal with
    /// its control characters, unbounded, or as an empty reason.
    #[test]
    fn what_a_program_said_is_cleaned_and_bounded() {
        assert_eq!(
            reason("\n  \nFailed to connect to bus.\nmore"),
            Some("Failed to connect to bus".into())
        );
        assert_eq!(reason("  \n"), None);
        assert_eq!(clean("a\x1b[31mb\r\n"), "a[31mb");
        let long = "x".repeat(500);
        let c = clean(&long);
        assert_eq!(c.chars().count(), 201);
        assert!(c.ends_with('…'));
        let call = Call::new(
            "/usr/bin/systemctl",
            &["--user", "enable", "--", "u.service"],
        );
        assert_eq!(call.words(), "systemctl --user enable -- u.service");
    }

    /// Broken, this shows a hanging or failing program counted as a
    /// success, or its output lost.
    #[cfg(unix)]
    #[test]
    fn a_program_is_run_with_its_output_read_and_its_status_kept() {
        let ok = run(&Call::new("/bin/sh", &["-c", "echo out; echo err >&2"])).unwrap();
        assert!(ok.ok);
        assert_eq!(ok.out.trim(), "out");
        assert_eq!(ok.err.trim(), "err");
        let bad = run(&Call::new("/bin/sh", &["-c", "echo why >&2; exit 3"])).unwrap();
        assert!(!bad.ok);
        let e = expect(&Call::new("/bin/sh", &["-c", "echo why >&2; exit 3"])).unwrap_err();
        assert_eq!(
            e,
            Error::Failed("`sh -c echo why >&2; exit 3` did not succeed: why.".into())
        );
        assert!(run(&Call::new("/nonexistent/program", &[])).is_err());
    }

    /// Broken, this shows a file written through a link planted at its
    /// name, left half-written, or written with the wrong mode.
    #[cfg(unix)]
    #[test]
    fn a_file_is_replaced_whole_and_a_link_at_its_name_is_not_followed() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("at-login-w-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("elsewhere");
        let file = dir.join("sub").join("agent.plist");
        write_file(&file, "one").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o644
        );
        std::fs::write(&target, "keep").unwrap();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();
        write_file(&file, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert!(
            !std::fs::symlink_metadata(&file)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
        // No temporary file is left behind.
        let left: Vec<_> = std::fs::read_dir(dir.join("sub")).unwrap().collect();
        assert_eq!(left.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
