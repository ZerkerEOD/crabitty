//! Linux: the daemon's systemd user unit
//! ([`crabitty_brand::SESSIOND_UNIT_NAME`]), enabled in the user manager
//! (`systemctl --user enable`, systemctl(1)), so the manager starts it
//! when the person logs in. When no unit is installed in any folder of
//! the user load path ([`crate::user_unit_dirs`]), `on` first writes one
//! into `$XDG_CONFIG_HOME/systemd/user/` (else `~/.config/systemd/user/`)
//! with the same keys as the shipped unit and the session executable that
//! runs the command, then has the manager read it (`daemon-reload`). `off`
//! disables the unit and leaves its file. Without a user manager for this
//! account (no `$XDG_RUNTIME_DIR/systemd/private`) every word is refused.
//!
//! The plan and the answers are plain data, tested on every system; only
//! [`set`] and [`status`] run on Linux.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{Call, Error, Status};

/// The sentence when this account has no user manager.
#[must_use]
pub fn no_manager_refusal() -> String {
    format!(
        "No systemd user manager runs for this account, so the daemon cannot be set to start \
         at login; start it from your desktop's start-up programs with `{} sessiond --start` \
         instead.",
        crabitty_brand::BINARY_NAME
    )
}

/// The variable the unit sets beside `ExitType=cgroup` (the daemon reads
/// it before a live upgrade).
fn exit_type_variable() -> String {
    format!("{}_SESSIOND_EXIT_TYPE", crabitty_brand::ENV_PREFIX)
}

/// The program as the first word of `ExecStart=` (systemd.service(5),
/// "Command lines"): always in double quotes, with `\` and `"` escaped,
/// `%` written `%%` (no specifier) and `$` written `$$` (no variable).
/// `None` for a path that is not absolute, not UTF-8 or holds a control
/// character.
pub(crate) fn exec_word(program: &Path) -> Option<String> {
    let s = program.to_str()?;
    if !s.starts_with('/') || s.chars().any(char::is_control) {
        return None;
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            c => out.push(c),
        }
    }
    out.push('"');
    Some(out)
}

/// The user unit `on` writes when none is installed: the keys of the
/// shipped unit (`packaging/systemd/`), with `program` (the session
/// executable) in `ExecStart=`. `None` when `program` cannot be written
/// there ([`exec_word`]).
#[must_use]
pub fn unit_text(program: &Path) -> Option<String> {
    let exec = exec_word(program)?;
    Some(format!(
        "# Written by `{bin} sessiond --at-login on`; `{bin} sessiond --at-login off`\n\
         # disables it and leaves this file.\n\
         \n\
         [Unit]\n\
         Description={product} session daemon\n\
         Documentation=man:systemd.service(5)\n\
         \n\
         [Service]\n\
         Type=exec\n\
         ExecStart={exec} daemon --foreground\n\
         ExitType=cgroup\n\
         Environment={var}=cgroup\n\
         Restart=no\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        bin = crabitty_brand::BINARY_NAME,
        product = crabitty_brand::PRODUCT_NAME,
        var = exit_type_variable(),
    ))
}

fn absolute(env: &dyn Fn(&str) -> Option<OsString>, k: &str) -> Option<PathBuf> {
    env(k)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.to_str().is_some_and(|s| s.starts_with('/')))
}

/// Whether this account's user manager runs: its private socket under an
/// absolute `XDG_RUNTIME_DIR` exists.
pub(crate) fn manager_runs(
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> bool {
    absolute(env, "XDG_RUNTIME_DIR").is_some_and(|x| exists(&x.join("systemd").join("private")))
}

/// Where `on` writes the unit when none is installed.
pub(crate) fn unit_file(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let config = absolute(env, "XDG_CONFIG_HOME")
        .or_else(|| absolute(env, "HOME").map(|h| h.join(".config")))?;
    Some(
        config
            .join("systemd")
            .join("user")
            .join(crabitty_brand::SESSIOND_UNIT_NAME),
    )
}

/// `systemctl --user <args>` (found on `PATH`, as the start does).
fn systemctl(args: &[&str]) -> Call {
    let mut all = vec!["--user"];
    all.extend_from_slice(args);
    Call::new("systemctl", &all)
}

/// One step of a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Write the unit file.
    Write {
        /// Where.
        file: PathBuf,
        /// What.
        text: String,
    },
    /// Run a program; it must succeed.
    Run(Call),
}

/// The steps of `on` (`true`) or `off`.
pub(crate) fn set_plan(
    on: bool,
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
    program: &Path,
) -> Result<Vec<Step>, Error> {
    if !manager_runs(env, exists) {
        return Err(Error::Refused(no_manager_refusal()));
    }
    let installed = crate::user_unit_installed(env, exists);
    let unit = crabitty_brand::SESSIOND_UNIT_NAME;
    let mut steps = Vec::new();
    if on {
        if !installed {
            let file = unit_file(env).ok_or_else(|| {
                Error::Refused(
                    "Neither HOME nor XDG_CONFIG_HOME names an absolute folder, so there is no \
                     place for the daemon's unit."
                        .into(),
                )
            })?;
            let text = unit_text(program).ok_or_else(|| {
                Error::Refused(format!(
                    "The session executable's path ({}) cannot be written into a unit file.",
                    super::clean(&program.display().to_string())
                ))
            })?;
            steps.push(Step::Write { file, text });
            steps.push(Step::Run(systemctl(&["daemon-reload"])));
        }
        steps.push(Step::Run(systemctl(&["enable", "--", unit])));
    } else if installed {
        steps.push(Step::Run(systemctl(&["disable", "--", unit])));
    }
    Ok(steps)
}

/// The question `status` asks: `None` when no unit is installed (then
/// nothing starts the daemon at login).
pub(crate) fn status_call(
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<Option<Call>, Error> {
    if !manager_runs(env, exists) {
        return Err(Error::Refused(no_manager_refusal()));
    }
    Ok(crate::user_unit_installed(env, exists)
        .then(|| systemctl(&["is-enabled", "--", crabitty_brand::SESSIOND_UNIT_NAME])))
}

/// What `systemctl --user is-enabled` printed, as a status
/// (systemctl(1), "is-enabled": `enabled` and `enabled-runtime` start the
/// unit with its target; every other state does not).
pub(crate) fn status_from(out: &str) -> Status {
    let word = out.split_whitespace().next().unwrap_or("");
    match word {
        "enabled" | "enabled-runtime" => Status {
            on: true,
            note: None,
        },
        "masked" | "masked-runtime" => Status {
            on: false,
            note: Some(format!(
                "The daemon's unit is masked, so nothing can start it; `systemctl --user unmask \
                 {}` lifts that.",
                crabitty_brand::SESSIOND_UNIT_NAME
            )),
        },
        _ => Status {
            on: false,
            note: None,
        },
    }
}

/// `on` or `off` for this account.
#[cfg(target_os = "linux")]
pub(crate) fn set(on: bool, program: &Path) -> Result<(), Error> {
    let env = |k: &str| std::env::var_os(k);
    for step in set_plan(on, &env, &|p| p.exists(), program)? {
        match step {
            Step::Write { file, text } => super::write_file(&file, &text)?,
            Step::Run(call) => {
                super::expect(&call)?;
            }
        }
    }
    Ok(())
}

/// What the user manager says.
#[cfg(target_os = "linux")]
pub(crate) fn status() -> Result<Status, Error> {
    let env = |k: &str| std::env::var_os(k);
    let Some(call) = status_call(&env, &|p| p.exists())? else {
        return Ok(Status {
            on: false,
            note: None,
        });
    };
    // `is-enabled` exits non-zero for every state but the enabled ones,
    // and prints the state either way; no state at all is a failure.
    let answer = super::run(&call).map_err(|e| {
        Error::Failed(format!(
            "`{}` could not be started: {}.",
            call.words(),
            super::clean(&e.to_string())
        ))
    })?;
    if answer.out.trim().is_empty() {
        let why = super::reason(&answer.err).unwrap_or_else(|| "no answer".into());
        return Err(Error::Failed(format!(
            "`{}` did not answer: {why}.",
            call.words()
        )));
    }
    Ok(status_from(&answer.out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| OsString::from(*v))
        }
    }

    const ENV: &[(&str, &str)] = &[("HOME", "/home/u"), ("XDG_RUNTIME_DIR", "/run/user/1000")];

    fn manager(p: &Path) -> bool {
        p == Path::new("/run/user/1000/systemd/private")
    }

    fn own_unit() -> PathBuf {
        Path::new("/home/u/.config/systemd/user").join(crabitty_brand::SESSIOND_UNIT_NAME)
    }

    /// Broken, this shows `on` without a unit enabling nothing (no file
    /// written, or no reload before the enable), or writing the unit into
    /// a folder the user manager does not read.
    #[test]
    fn on_without_a_unit_writes_one_reloads_and_enables() {
        let env = env_of(ENV);
        let steps = set_plan(true, &env, &manager, Path::new("/opt/x/lib/session")).unwrap();
        assert_eq!(steps.len(), 3, "{steps:?}");
        let Step::Write { file, text } = &steps[0] else {
            panic!("{steps:?}");
        };
        assert_eq!(file, &own_unit());
        // (The user load path takes only absolute folders, and "/home/u"
        // is not one on Windows.)
        #[cfg(unix)]
        assert!(crate::user_unit_dirs(&env).contains(&file.parent().unwrap().to_path_buf()));
        assert!(text.contains("\nExecStart=\"/opt/x/lib/session\" daemon --foreground\n"));
        let unit = crabitty_brand::SESSIOND_UNIT_NAME;
        assert_eq!(
            steps[1..],
            [
                Step::Run(Call::new("systemctl", &["--user", "daemon-reload"])),
                Step::Run(Call::new("systemctl", &["--user", "enable", "--", unit])),
            ]
        );
        // XDG_CONFIG_HOME, when set, is where the unit goes.
        let cfg = env_of(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "/cfg"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ]);
        assert_eq!(
            unit_file(&cfg).unwrap(),
            Path::new("/cfg/systemd/user").join(unit)
        );
    }

    /// Broken, these show an installed unit (the package's or the
    /// person's own) overwritten, or `off` touching a unit that is not
    /// there.
    #[test]
    fn an_installed_unit_is_only_enabled_or_disabled() {
        let env = env_of(ENV);
        let unit = crabitty_brand::SESSIOND_UNIT_NAME;
        let packaged = Path::new("/usr/lib/systemd/user").join(unit);
        let exists = |p: &Path| manager(p) || p == packaged;
        assert_eq!(
            set_plan(true, &env, &exists, Path::new("/x")).unwrap(),
            [Step::Run(Call::new(
                "systemctl",
                &["--user", "enable", "--", unit]
            ))]
        );
        assert_eq!(
            set_plan(false, &env, &exists, Path::new("/x")).unwrap(),
            [Step::Run(Call::new(
                "systemctl",
                &["--user", "disable", "--", unit]
            ))]
        );
        // Nothing installed: nothing to turn off.
        assert!(
            set_plan(false, &env, &manager, Path::new("/x"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            status_call(&env, &exists).unwrap(),
            Some(Call::new(
                "systemctl",
                &["--user", "is-enabled", "--", unit]
            ))
        );
        assert_eq!(status_call(&env, &manager).unwrap(), None);
    }

    /// Broken, these show a word going ahead without a user manager, or a
    /// path that would break the unit file written into it.
    #[test]
    fn no_user_manager_or_an_unwritable_path_is_refused() {
        let env = env_of(ENV);
        for on in [true, false] {
            let e = set_plan(on, &env, &|_| false, Path::new("/x")).unwrap_err();
            assert_eq!(e, Error::Refused(no_manager_refusal()));
        }
        assert_eq!(
            status_call(&env, &|_| false).unwrap_err(),
            Error::Refused(no_manager_refusal())
        );
        let no_runtime = env_of(&[("HOME", "/home/u")]);
        assert!(set_plan(true, &no_runtime, &|_| true, Path::new("/x")).is_err());
        let e = set_plan(true, &env, &manager, Path::new("/a\nb")).unwrap_err();
        assert!(e.refused(), "{e:?}");
        assert!(set_plan(true, &env, &manager, Path::new("relative/x")).is_err());
        let no_home = env_of(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        assert!(
            set_plan(true, &no_home, &manager, Path::new("/x"))
                .unwrap_err()
                .refused()
        );
    }

    /// Broken, these show a path with a space, a quote, a backslash, a
    /// percent or a dollar sign read by systemd as something else.
    #[test]
    fn the_program_is_quoted_for_systemd() {
        assert_eq!(
            exec_word(Path::new("/opt/x y/s")).unwrap(),
            "\"/opt/x y/s\""
        );
        assert_eq!(
            exec_word(Path::new("/a\"b\\c%d$e")).unwrap(),
            "\"/a\\\"b\\\\c%%d$$e\""
        );
        assert_eq!(exec_word(Path::new("/a\tb")), None);
        assert_eq!(exec_word(Path::new("a/b")), None);
    }

    /// Broken, these show a state that does not start the unit read as
    /// on, or a masked unit left without a word.
    #[test]
    fn only_the_enabled_states_count_as_on() {
        for w in ["enabled\n", "enabled-runtime"] {
            assert_eq!(
                status_from(w),
                Status {
                    on: true,
                    note: None
                }
            );
        }
        for w in [
            "disabled\n",
            "static",
            "linked",
            "indirect",
            "generated",
            "not-found",
            "",
        ] {
            assert_eq!(
                status_from(w),
                Status {
                    on: false,
                    note: None
                },
                "{w}"
            );
        }
        let masked = status_from("masked\n");
        assert!(!masked.on);
        assert!(masked.note.unwrap().contains("systemctl --user unmask"));
    }
}
