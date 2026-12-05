//! Windows: a value under the account's `Run` key
//! (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, "Run and
//! RunOnce Registry Keys" on Microsoft Learn), which Windows runs when the
//! person signs in. The value is `"<install>\<launcher>.exe" sessiond
//! --start`: the launcher is a window program, so no console window
//! appears, and its path is the one that stays the same from version to
//! version (the session executable lives in a folder named by the build).
//! Learn caps such a command line at 260 characters; a longer one is
//! refused with a sentence.
//!
//! Task Manager and Settings switch an entry off by writing a value of the
//! same name under `…\Explorer\StartupApproved\Run`. Only such a value
//! that is present and marked off counts as switched off (a new entry has
//! none). `status` reports it, `on` removes it again (the person asked for
//! the start in so many words), `off` removes it with the entry.
//!
//! The registry is reached through the system's own `reg.exe` (from
//! `%SystemRoot%\System32`, never through `PATH`), so this crate needs no
//! `unsafe`. The plan, the arguments and the answers are plain data,
//! tested on every system; only the few functions that run `reg.exe` are
//! compiled for Windows.

#![cfg_attr(not(windows), allow(dead_code))]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{Call, Error, Status};

/// The account's `Run` key.
pub(crate) const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

/// Where Task Manager and Settings keep an entry switched off.
pub(crate) const APPROVED_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// The longest command line a `Run` value may hold, in UTF-16 units.
pub(crate) const LINE_MAX: usize = 260;

/// The name of the daemon's value: the app's identifier and the daemon's
/// socket name (the same as the macOS agent's label).
#[must_use]
pub fn value_name() -> String {
    format!(
        "{}.{}",
        crabitty_brand::APP_ID,
        crabitty_brand::SESSION_SOCKET_NAME
    )
}

/// Whether `sid` is one of the system's own accounts (SYSTEM, local
/// service, network service), which never sign in to a desktop.
pub(crate) fn system_account(sid: &str) -> bool {
    matches!(sid, "S-1-5-18" | "S-1-5-19" | "S-1-5-20")
}

/// The launcher that a sign-in starts, for the session executable
/// `session_binary`: in the folder above when the session executable's
/// folder is named `version` (the installer's folder of this build), else
/// beside it (a build tree, an unpacked archive). `is_file` checks a
/// candidate.
pub(crate) fn launcher_near(
    session_binary: &Path,
    version: &str,
    is_file: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let name = format!("{}.exe", crabitty_brand::BINARY_NAME);
    let dir = session_binary.parent()?;
    let mut candidates = Vec::new();
    if dir.file_name().is_some_and(|n| n == version)
        && let Some(up) = dir.parent()
    {
        candidates.push(up.join(&name));
    }
    candidates.push(dir.join(&name));
    candidates.into_iter().find(|p| is_file(p))
}

/// The value's command line for `launcher`: the path in double quotes,
/// then `sessiond --start`. Refused when it is longer than [`LINE_MAX`],
/// or the path is not text, holds a double quote or a control character.
pub(crate) fn command_line(launcher: &Path) -> Result<String, Error> {
    let shown = super::clean(&launcher.display().to_string());
    let Some(path) = launcher.to_str() else {
        return Err(Error::Refused(format!(
            "The launcher's path ({shown}) cannot be written into a start-up entry."
        )));
    };
    let path = path
        .strip_prefix(r"\\?\")
        .filter(|p| p.as_bytes().get(1) == Some(&b':'))
        .unwrap_or(path);
    if path.contains('"') || path.chars().any(char::is_control) {
        return Err(Error::Refused(format!(
            "The launcher's path ({shown}) cannot be written into a start-up entry."
        )));
    }
    let line = format!("\"{path}\" sessiond --start");
    let units = line.encode_utf16().count();
    if units > LINE_MAX {
        return Err(Error::Refused(format!(
            "The command that would start the daemon at sign-in is {units} characters long, and \
             Windows runs at most {LINE_MAX}; install the program in a folder with a shorter path."
        )));
    }
    Ok(line)
}

/// `reg.exe` in the system's folder: `%SystemRoot%\System32\reg.exe`
/// (`C:\Windows` when the variable is unset or not absolute).
pub(crate) fn reg_program(system_root: Option<OsString>) -> PathBuf {
    let root = system_root
        .filter(|r| {
            let b = r.to_string_lossy();
            b.len() >= 3
                && b.as_bytes()[1] == b':'
                && (b.as_bytes()[2] == b'\\' || b.as_bytes()[2] == b'/')
        })
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    root.join("System32").join("reg.exe")
}

/// `reg add <key> /v <name> /t REG_SZ /d <data> /f` (`/f`: replace
/// without asking).
pub(crate) fn add_call(reg: &Path, key: &str, name: &str, data: &str) -> Call {
    Call::new(
        reg,
        &["add", key, "/v", name, "/t", "REG_SZ", "/d", data, "/f"],
    )
}

/// `reg delete <key> /v <name> /f`.
pub(crate) fn delete_call(reg: &Path, key: &str, name: &str) -> Call {
    Call::new(reg, &["delete", key, "/v", name, "/f"])
}

/// `reg query <key> /v <name>` (exits 1 when the key or the value is
/// missing).
pub(crate) fn query_call(reg: &Path, key: &str, name: &str) -> Call {
    Call::new(reg, &["query", key, "/v", name])
}

/// The type and data of `name` in what `reg query` printed: a line of the
/// name, its type (`REG_…`) and its data, separated by runs of spaces.
pub(crate) fn parse_query(out: &str, name: &str) -> Option<(String, String)> {
    out.lines().find_map(|l| {
        let rest = l.trim_start().strip_prefix(name)?;
        if !rest.starts_with([' ', '\t']) {
            return None;
        }
        let rest = rest.trim_start();
        let (kind, data) = match rest.split_once([' ', '\t']) {
            Some((k, d)) => (k, d.trim_start_matches([' ', '\t'])),
            None => (rest, ""),
        };
        kind.starts_with("REG_").then(|| {
            (
                kind.to_owned(),
                data.trim_end_matches(['\r', '\n']).to_owned(),
            )
        })
    })
}

/// Whether a `StartupApproved` value marks the entry switched off: a
/// binary value whose first byte is odd (`03…` off, `02…` on, as Task
/// Manager writes them).
pub(crate) fn approved_off(kind: &str, data: &str) -> bool {
    kind == "REG_BINARY"
        && data
            .get(..2)
            .and_then(|b| u8::from_str_radix(b, 16).ok())
            .is_some_and(|b| b & 1 == 1)
}

/// One step of a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Must succeed.
    Run(Call),
    /// May fail (nothing there to remove).
    Try(Call),
}

/// The steps of `on` (with the value's `data`) or `off` (`None`), for the
/// value `name`; `present` says whether the `Run` value exists now.
pub(crate) fn set_plan(reg: &Path, name: &str, data: Option<&str>, present: bool) -> Vec<Step> {
    let mut steps = Vec::new();
    match data {
        Some(d) => steps.push(Step::Run(add_call(reg, RUN_KEY, name, d))),
        None if present => steps.push(Step::Run(delete_call(reg, RUN_KEY, name))),
        None => {}
    }
    steps.push(Step::Try(delete_call(reg, APPROVED_KEY, name)));
    steps
}

/// The status from the `Run` value's data, the `StartupApproved` value's
/// type and data, and the command line this installation would write
/// (`None`: not known).
pub(crate) fn status_from(
    run: Option<&str>,
    approved: Option<(&str, &str)>,
    expected: Option<&str>,
) -> Status {
    let Some(data) = run else {
        return Status {
            on: false,
            note: None,
        };
    };
    let bin = crabitty_brand::BINARY_NAME;
    if approved.is_some_and(|(k, d)| approved_off(k, d)) {
        return Status {
            on: false,
            note: Some(format!(
                "Windows has the daemon's start-up entry switched off (Task Manager, Startup \
                 apps, or Settings, Apps, Startup); `{bin} sessiond --at-login on` switches it \
                 on again."
            )),
        };
    }
    // `reg.exe` prints in the console's code page: only an ASCII command
    // line can be compared with what it printed.
    let other = expected.is_some_and(|e| e.is_ascii() && !data.eq_ignore_ascii_case(e));
    Status {
        on: true,
        note: other.then(|| {
            format!(
                "The start-up entry runs another program ({}); `{bin} sessiond --at-login on` \
                 points it at this installation.",
                super::clean(data)
            )
        }),
    }
}

/// The `reg.exe` to run.
#[cfg(windows)]
fn reg() -> PathBuf {
    reg_program(std::env::var_os("SystemRoot"))
}

/// The value `name` under `key`: `Some((type, data))`, `None` when it (or
/// the key) is missing.
#[cfg(windows)]
pub(crate) fn read_value(key: &str, name: &str) -> Result<Option<(String, String)>, Error> {
    let call = query_call(&reg(), key, name);
    let a = super::run(&call).map_err(|e| {
        Error::Failed(format!(
            "`{}` could not be started: {}.",
            call.words(),
            super::clean(&e.to_string())
        ))
    })?;
    Ok(if a.ok {
        parse_query(&a.out, name)
    } else {
        None
    })
}

/// Writes (`Some(data)`) or removes (`None`) the value `name`, with its
/// `StartupApproved` state.
#[cfg(windows)]
pub(crate) fn set_value(name: &str, data: Option<&str>) -> Result<(), Error> {
    let present = read_value(RUN_KEY, name)?.is_some();
    for step in set_plan(&reg(), name, data, present) {
        match step {
            Step::Run(c) => {
                super::expect(&c)?;
            }
            Step::Try(c) => {
                let _ = super::run(&c);
            }
        }
    }
    // Read back what was asked: what a sign-in will find.
    let now = read_value(RUN_KEY, name)?;
    match (data, now) {
        (None, None) => Ok(()),
        (None, Some(_)) => Err(Error::Failed(
            "The start-up entry is still there after it was removed.".into(),
        )),
        (Some(_), None) => Err(Error::Failed(
            "The start-up entry is not there after it was written.".into(),
        )),
        (Some(d), Some((_, got))) if d.is_ascii() && !got.eq_ignore_ascii_case(d) => {
            Err(Error::Failed(format!(
                "The start-up entry reads back as {} instead of {}.",
                super::clean(&got),
                super::clean(d)
            )))
        }
        (Some(_), Some(_)) => Ok(()),
    }
}

/// The launcher for this session executable, or a sentence.
#[cfg(windows)]
fn launcher(session_binary: &Path) -> Result<PathBuf, Error> {
    launcher_near(session_binary, crabitty_config::dirs::VERSION, &|p| {
        p.is_file()
    })
    .ok_or_else(|| {
        Error::Failed(format!(
            "{}.exe was not found beside {} or in the folder above it, so there is nothing to \
             start at sign-in.",
            crabitty_brand::BINARY_NAME,
            super::clean(&session_binary.display().to_string())
        ))
    })
}

/// `on` or `off` for this account.
#[cfg(windows)]
pub(crate) fn set(on: bool, session_binary: &Path) -> Result<(), Error> {
    let data = if on {
        Some(command_line(&launcher(session_binary)?)?)
    } else {
        None
    };
    set_value(&value_name(), data.as_deref())
}

/// What the registry says.
#[cfg(windows)]
pub(crate) fn status(session_binary: &Path) -> Result<Status, Error> {
    let name = value_name();
    let run = read_value(RUN_KEY, &name)?;
    let approved = read_value(APPROVED_KEY, &name)?;
    let expected = launcher(session_binary)
        .ok()
        .and_then(|l| command_line(&l).ok());
    Ok(status_from(
        run.as_ref().map(|(_, d)| d.as_str()),
        approved.as_ref().map(|(k, d)| (k.as_str(), d.as_str())),
        expected.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, these show the version's folder started at sign-in (it is
    /// gone after the next update), or no launcher found in a build tree.
    #[test]
    fn the_launcher_is_the_one_that_stays_across_versions() {
        let exe = format!("{}.exe", crabitty_brand::BINARY_NAME);
        let installed = Path::new("/Users/u/AppData/Local/Programs/App/b123/session.exe");
        let up = Path::new("/Users/u/AppData/Local/Programs/App").join(&exe);
        let beside = Path::new("/Users/u/AppData/Local/Programs/App/b123").join(&exe);
        assert_eq!(
            launcher_near(installed, "b123", &|p| p == up || p == beside),
            Some(up.clone())
        );
        // A build tree: beside it.
        let tree = Path::new("/src/target/release/session.exe");
        let next = Path::new("/src/target/release").join(&exe);
        assert_eq!(
            launcher_near(tree, "b123", &|p| p == next),
            Some(next.clone())
        );
        // A folder named otherwise is never climbed out of.
        assert_eq!(launcher_near(tree, "b123", &|p| p == up), None);
    }

    /// Broken, these show a command line Windows would cut or misread
    /// (unquoted path, a quote in it, longer than it runs) accepted.
    #[test]
    fn the_command_line_is_quoted_and_bounded() {
        assert_eq!(
            command_line(Path::new(r"C:\Users\u\AppData\Local\Programs\App\app.exe")).unwrap(),
            r#""C:\Users\u\AppData\Local\Programs\App\app.exe" sessiond --start"#
        );
        assert_eq!(
            command_line(Path::new(r"\\?\C:\P\app.exe")).unwrap(),
            r#""C:\P\app.exe" sessiond --start"#
        );
        let fixed = "\"\" sessiond --start".len();
        let fits = format!(r"C:\{}", "a".repeat(LINE_MAX - fixed - 3));
        assert_eq!(
            command_line(Path::new(&fits))
                .unwrap()
                .encode_utf16()
                .count(),
            LINE_MAX
        );
        let long = format!(r"C:\{}", "a".repeat(LINE_MAX - fixed - 2));
        let e = command_line(Path::new(&long)).unwrap_err();
        assert!(e.refused());
        assert!(e.message().contains("261 characters"), "{e}");
        assert!(
            command_line(Path::new("C:\\a\"b.exe"))
                .unwrap_err()
                .refused()
        );
        assert!(
            command_line(Path::new("C:\\a\nb.exe"))
                .unwrap_err()
                .refused()
        );
    }

    /// Broken, these show `reg.exe` taken from `PATH` or a relative
    /// folder, or the registry asked something other than these calls.
    #[test]
    fn the_registry_calls_are_exactly_these() {
        let reg = reg_program(Some(OsString::from(r"D:\Win")));
        assert_eq!(reg, Path::new(r"D:\Win").join("System32").join("reg.exe"));
        for bad in [None, Some(OsString::from("Win")), Some(OsString::new())] {
            assert_eq!(
                reg_program(bad),
                Path::new(r"C:\Windows").join("System32").join("reg.exe")
            );
        }
        let name = value_name();
        assert_eq!(
            name,
            format!(
                "{}.{}",
                crabitty_brand::APP_ID,
                crabitty_brand::SESSION_SOCKET_NAME
            )
        );
        let data = r#""C:\P\app.exe" sessiond --start"#;
        let on = set_plan(&reg, &name, Some(data), false);
        assert_eq!(
            on,
            [
                Step::Run(Call::new(
                    &reg,
                    &[
                        "add", RUN_KEY, "/v", &name, "/t", "REG_SZ", "/d", data, "/f"
                    ]
                )),
                Step::Try(Call::new(
                    &reg,
                    &["delete", APPROVED_KEY, "/v", &name, "/f"]
                )),
            ]
        );
        assert_eq!(
            set_plan(&reg, &name, None, true),
            [
                Step::Run(Call::new(&reg, &["delete", RUN_KEY, "/v", &name, "/f"])),
                Step::Try(Call::new(
                    &reg,
                    &["delete", APPROVED_KEY, "/v", &name, "/f"]
                )),
            ]
        );
        // Nothing there: only the switched-off state is cleared.
        assert_eq!(set_plan(&reg, &name, None, false).len(), 1);
        assert_eq!(
            query_call(&reg, RUN_KEY, &name).args,
            ["query", RUN_KEY, "/v", name.as_str()].map(OsString::from)
        );
        assert!(system_account("S-1-5-18"));
        assert!(!system_account("S-1-5-21-1-2-3-1001"));
    }

    /// Broken, these show `reg query`'s answer misread: another value
    /// taken for ours, the data cut at a space, or a line ending kept.
    #[test]
    fn reg_query_answers_are_read_exactly() {
        let name = value_name();
        let out = format!(
            "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\r\n    {name}.x    REG_SZ    other\r\n    {name}    REG_SZ    \"C:\\P Q\\app.exe\" sessiond --start\r\n\r\n"
        );
        assert_eq!(
            parse_query(&out, &name),
            Some((
                "REG_SZ".into(),
                "\"C:\\P Q\\app.exe\" sessiond --start".into()
            ))
        );
        assert_eq!(parse_query("ERROR: not found\r\n", &name), None);
        let bin = format!("    {name}    REG_BINARY    030000004A3B2C1D00000000\r\n");
        let (k, d) = parse_query(&bin, &name).unwrap();
        assert!(approved_off(&k, &d));
        assert!(!approved_off("REG_BINARY", "020000000000000000000000"));
        assert!(!approved_off("REG_SZ", "03"));
        assert!(!approved_off("REG_BINARY", ""));
    }

    /// Broken, these show an entry switched off in Task Manager reported
    /// as on, an absent switch read as off, or an entry for another
    /// installation left without a word.
    #[test]
    fn the_status_reads_the_entry_and_the_switch() {
        let mine = r#""C:\P\app.exe" sessiond --start"#;
        assert_eq!(
            status_from(None, None, Some(mine)),
            Status {
                on: false,
                note: None
            }
        );
        assert_eq!(
            status_from(Some(mine), None, Some(mine)),
            Status {
                on: true,
                note: None
            }
        );
        assert_eq!(
            status_from(Some(mine), Some(("REG_BINARY", "02000000")), Some(mine)),
            Status {
                on: true,
                note: None
            }
        );
        let off = status_from(Some(mine), Some(("REG_BINARY", "0300000011")), Some(mine));
        assert!(!off.on);
        assert!(off.note.unwrap().contains("Task Manager"));
        let other = status_from(
            Some(r#""D:\Old\app.exe" sessiond --start"#),
            None,
            Some(mine),
        );
        assert!(other.on);
        assert!(other.note.unwrap().contains("another program"));
        // Not comparable (the expected line is not ASCII, or not known).
        assert_eq!(
            status_from(
                Some("x"),
                None,
                Some("\"C:\\Users\\Jos\u{e9}\\app.exe\" sessiond --start")
            ),
            Status {
                on: true,
                note: None
            }
        );
        assert_eq!(
            status_from(Some("x"), None, None),
            Status {
                on: true,
                note: None
            }
        );
    }

    /// The real `Run` key of the account the test runs as, under a test
    /// value name of its own, removed again whatever happens. Broken, this
    /// shows a value that does not read back as written (the quoting of
    /// `reg.exe`'s arguments), that stays after `off`, or a status that
    /// does not follow the key.
    #[cfg(windows)]
    #[test]
    fn the_real_run_key_takes_a_test_value_and_gives_it_back() {
        // Only on a build machine: a person's own start-up entries are
        // never written by a test run.
        if std::env::var_os("CI").is_none() {
            eprintln!("SKIPPED: the real Run key is only written on a build machine (CI is not set)");
            return;
        }
        struct Gone(String);
        impl Drop for Gone {
            fn drop(&mut self) {
                let reg = reg();
                let _ = super::super::run(&delete_call(&reg, RUN_KEY, &self.0));
                let _ = super::super::run(&delete_call(&reg, APPROVED_KEY, &self.0));
            }
        }
        let name = format!("{}.test-{}", value_name(), std::process::id());
        let _gone = Gone(name.clone());
        let data = r#""C:\Windows\System32\cmd.exe" /d /c exit 0"#;
        set_value(&name, Some(data)).unwrap();
        let (kind, got) = read_value(RUN_KEY, &name)
            .unwrap()
            .expect("the value is there");
        eprintln!("read back: {kind} {got}");
        assert_eq!(kind, "REG_SZ");
        assert_eq!(got, data);
        let approved = read_value(APPROVED_KEY, &name).unwrap();
        eprintln!("switch: {approved:?}");
        let s = status_from(
            Some(&got),
            approved.as_ref().map(|(k, d)| (k.as_str(), d.as_str())),
            Some(data),
        );
        assert_eq!(
            s,
            Status {
                on: true,
                note: None
            }
        );
        // Writing it again changes nothing.
        set_value(&name, Some(data)).unwrap();
        set_value(&name, None).unwrap();
        assert_eq!(read_value(RUN_KEY, &name).unwrap(), None);
        // Removing what is not there is not an error.
        set_value(&name, None).unwrap();
    }
}
