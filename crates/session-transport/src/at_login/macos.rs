//! macOS: the daemon's launchd agent in the account's
//! `~/Library/LaunchAgents` (launchd.plist(5)). `on` writes the agent with
//! `RunAtLoad` true, so launchd starts the daemon when the person logs in
//! (not now: nothing is loaded), then clears a "switched off" state that
//! System Settings or `launchctl disable` may have left
//! (`launchctl enable gui/<uid>/<label>`, else in `user/<uid>`). `off`
//! writes the same agent with `RunAtLoad` false and leaves it in place (the
//! start on demand uses it, as an installed agent). The agent runs the
//! session executable in the foreground, is not restarted (`KeepAlive`
//! false), lets the daemon's own children outlive it
//! (`AbandonProcessGroup` true) and, inside the app, names the app's
//! bundle identifier (`AssociatedBundleIdentifiers`) so System Settings
//! shows the app as its owner.
//!
//! An agent installed for every account of the Mac in
//! `/Library/LaunchAgents`, with none of the account's own, is the
//! administrator's: changing it is refused with a sentence that says so.
//!
//! `status` reads `RunAtLoad` from the agent that applies and asks
//! `launchctl print-disabled` whether launchd has it switched off.
//!
//! The plan and the answers are plain data, tested on Linux and macOS;
//! only [`set`] and [`status`] run on macOS.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::path::{Path, PathBuf};

use super::{Call, Error, Status};
use crate::local::launchd::{LAUNCHCTL, agent_file_name, agent_label, domains, plist_text};

/// Whether `program` is inside an app bundle (`<x>.app/Contents/MacOS/`).
pub(crate) fn in_bundle(program: &Path) -> bool {
    let Some(macos) = program.parent() else {
        return false;
    };
    let Some(contents) = macos.parent() else {
        return false;
    };
    macos.file_name().is_some_and(|n| n == "MacOS")
        && contents.file_name().is_some_and(|n| n == "Contents")
        && contents
            .parent()
            .and_then(Path::extension)
            .is_some_and(|e| e == "app")
}

/// The agent `on` (`run_at_load`) and `off` write: the label
/// [`agent_label`], `<program> daemon --foreground` from `/`, the keys of
/// the shipped agent (`packaging/launchd/`), and with `bundle` the app's
/// identifier. `None` when `program` cannot be written into it (not UTF-8,
/// a control character).
#[must_use]
pub fn agent_text(program: &Path, run_at_load: bool, bundle: bool) -> Option<String> {
    let bin = plist_text(program.as_os_str())?;
    let label = plist_text(std::ffi::OsStr::new(&agent_label()))?;
    let at_load = if run_at_load { "<true/>" } else { "<false/>" };
    let owner = if bundle {
        format!(
            "\t<key>AssociatedBundleIdentifiers</key>\n\
             \t<array>\n\
             \t\t<string>{}</string>\n\
             \t</array>\n",
            plist_text(std::ffi::OsStr::new(crabitty_brand::APP_ID))?
        )
    } else {
        String::new()
    };
    Some(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{label}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{bin}</string>\n\
         \t\t<string>daemon</string>\n\
         \t\t<string>--foreground</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t{at_load}\n\
         \t<key>KeepAlive</key>\n\
         \t<false/>\n\
         \t<key>AbandonProcessGroup</key>\n\
         \t<true/>\n\
         \t<key>ProcessType</key>\n\
         \t<string>Interactive</string>\n\
         \t<key>WorkingDirectory</key>\n\
         \t<string>/</string>\n\
         {owner}\
         </dict>\n\
         </plist>\n"
    ))
}

/// The value of `RunAtLoad` in an agent's text: `Some(false)` when the key
/// is absent (launchd's default), `None` when the file is not an XML
/// property list or the value is not a boolean.
pub(crate) fn run_at_load(text: &str) -> Option<bool> {
    if !text.trim_start().starts_with("<?xml") && !text.trim_start().starts_with("<!DOCTYPE") {
        return None;
    }
    let Some(at) = text.find("<key>RunAtLoad</key>") else {
        return Some(false);
    };
    let rest = text[at + "<key>RunAtLoad</key>".len()..].trim_start();
    if rest.starts_with("<true/>") {
        Some(true)
    } else if rest.starts_with("<false/>") {
        Some(false)
    } else {
        None
    }
}

/// The account's own agent file.
pub(crate) fn user_file(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(agent_file_name())
}

/// The agent file installed for every account.
pub(crate) fn system_file() -> PathBuf {
    Path::new("/Library/LaunchAgents").join(agent_file_name())
}

/// The sentence when the agent is the administrator's.
#[must_use]
pub fn machine_agent_refusal() -> String {
    format!(
        "The daemon's agent is installed for every account of this Mac ({}), so starting it at \
         login is the administrator's choice there; ask them to set RunAtLoad in that file.",
        system_file().display()
    )
}

/// The calls that clear launchd's "switched off" state, tried in order
/// until one succeeds.
pub(crate) fn enable_calls(uid: u32) -> Vec<Call> {
    let label = agent_label();
    domains(uid)
        .iter()
        .map(|d| Call::new(LAUNCHCTL, &["enable", &format!("{d}/{label}")]))
        .collect()
}

/// The calls that list what launchd has switched off, tried in order until
/// one succeeds.
pub(crate) fn disabled_calls(uid: u32) -> Vec<Call> {
    domains(uid)
        .iter()
        .map(|d| Call::new(LAUNCHCTL, &["print-disabled", d]))
        .collect()
}

/// Whether `launchctl print-disabled` lists `label` as switched off:
/// `"<label>" => disabled` (or `=> true` in older versions) is off,
/// `=> enabled` (`=> false`) is not; `None` when the label is not listed.
pub(crate) fn disabled_in(out: &str, label: &str) -> Option<bool> {
    let quoted = format!("\"{label}\"");
    out.lines().find_map(|l| {
        let rest = l
            .trim()
            .strip_prefix(&quoted)?
            .trim_start()
            .strip_prefix("=>")?;
        match rest.trim().trim_end_matches(',') {
            "disabled" | "true" => Some(true),
            "enabled" | "false" => Some(false),
            _ => None,
        }
    })
}

/// One step of a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Write the agent file.
    Write {
        /// Where.
        file: PathBuf,
        /// What.
        text: String,
    },
    /// The first of these calls that succeeds; none: a failure.
    FirstOf(Vec<Call>),
}

/// The steps of `on` (`true`) or `off` for the account with `home` and
/// `uid`; `read` gives a file's text (`None`: missing).
pub(crate) fn set_plan(
    on: bool,
    home: Option<&Path>,
    uid: u32,
    program: &Path,
    read: &dyn Fn(&Path) -> Option<String>,
) -> Result<Vec<Step>, Error> {
    if uid == 0 {
        return Err(Error::Refused(super::root_refusal()));
    }
    let home = home.ok_or_else(|| {
        Error::Refused(
            "HOME does not name an absolute folder, so there is no place for the daemon's agent."
                .into(),
        )
    })?;
    let file = user_file(home);
    if read(&file).is_none()
        && let Some(machine) = read(&system_file())
    {
        // Already as asked: nothing to change, nothing to refuse.
        if !on && run_at_load(&machine) == Some(false) {
            return Ok(Vec::new());
        }
        return Err(Error::Refused(machine_agent_refusal()));
    }
    if !on && read(&file).is_none() {
        return Ok(Vec::new());
    }
    let text = agent_text(program, on, in_bundle(program)).ok_or_else(|| {
        Error::Refused(format!(
            "The session executable's path ({}) cannot be written into the agent file.",
            super::clean(&program.display().to_string())
        ))
    })?;
    let mut steps = vec![Step::Write { file, text }];
    if on {
        steps.push(Step::FirstOf(enable_calls(uid)));
    }
    Ok(steps)
}

/// The status from the account's agent text, the machine's, and whether
/// launchd has the label switched off.
pub(crate) fn status_from(
    user: Option<&str>,
    machine: Option<&str>,
    disabled: Option<bool>,
) -> Status {
    let Some(text) = user.or(machine) else {
        return Status {
            on: false,
            note: None,
        };
    };
    match run_at_load(text) {
        None => Status {
            on: false,
            note: Some(
                "The daemon's agent file could not be read as a property list in text form, so \
                 whether it starts at login is not known."
                    .into(),
            ),
        },
        Some(false) => Status {
            on: false,
            note: None,
        },
        Some(true) if disabled == Some(true) => Status {
            on: false,
            note: Some(format!(
                "macOS has the daemon's agent switched off (System Settings, General, Login \
                 Items, or `launchctl disable`); `{} sessiond --at-login on` switches it on \
                 again.",
                crabitty_brand::BINARY_NAME
            )),
        },
        Some(true) => Status {
            on: true,
            note: None,
        },
    }
}

/// HOME, when absolute.
#[cfg(target_os = "macos")]
fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

#[cfg(target_os = "macos")]
fn uid() -> u32 {
    crabitty_privilege::uid::effective().unwrap_or(0)
}

/// `on` or `off` for this account.
#[cfg(target_os = "macos")]
pub(crate) fn set(on: bool, program: &Path) -> Result<(), Error> {
    let uid = uid();
    for step in set_plan(on, home().as_deref(), uid, program, &super::read_small)? {
        match step {
            Step::Write { file, text } => super::write_file(&file, &text)?,
            Step::FirstOf(calls) => first_of(&calls)?,
        }
    }
    Ok(())
}

/// Runs the calls until one succeeds; the last refusal otherwise.
#[cfg(target_os = "macos")]
fn first_of(calls: &[Call]) -> Result<(), Error> {
    let mut last = None;
    for c in calls {
        match super::expect(c) {
            Ok(_) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| Error::Failed("No launchd domain was found.".into())))
}

/// What the agent files and launchd say.
#[cfg(target_os = "macos")]
pub(crate) fn status() -> Result<Status, Error> {
    let uid = uid();
    let user = home().and_then(|h| super::read_small(&user_file(&h)));
    let machine = super::read_small(&system_file());
    let label = agent_label();
    let disabled = disabled_calls(uid).iter().find_map(|c| {
        super::run(c)
            .ok()
            .filter(|a| a.ok)
            .map(|a| disabled_in(&a.out, &label))
    });
    Ok(status_from(
        user.as_deref(),
        machine.as_deref(),
        disabled.flatten(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &Path) -> Option<String> {
        None
    }

    /// Broken, this shows `on` leaving `RunAtLoad` false, the agent going
    /// somewhere launchd does not read for this account, a switched-off
    /// state left in place, or the daemon started now.
    #[test]
    fn on_writes_the_accounts_agent_with_run_at_load_and_clears_a_switched_off_state() {
        let home = Path::new("/Users/u");
        let steps = set_plan(
            true,
            Some(home),
            501,
            Path::new("/usr/local/lib/x/session"),
            &none,
        )
        .unwrap();
        assert_eq!(steps.len(), 2, "{steps:?}");
        let Step::Write { file, text } = &steps[0] else {
            panic!("{steps:?}");
        };
        assert_eq!(
            file,
            &home.join("Library/LaunchAgents").join(agent_file_name())
        );
        assert_eq!(run_at_load(text), Some(true));
        assert!(text.contains("<key>KeepAlive</key>\n\t<false/>"));
        assert!(text.contains("<key>AbandonProcessGroup</key>\n\t<true/>"));
        assert!(text.contains("\t\t<string>/usr/local/lib/x/session</string>\n\t\t<string>daemon</string>\n\t\t<string>--foreground</string>\n"));
        assert!(!text.contains("AssociatedBundleIdentifiers"));
        let label = agent_label();
        assert_eq!(
            steps[1],
            Step::FirstOf(vec![
                Call::new("/bin/launchctl", &["enable", &format!("gui/501/{label}")]),
                Call::new("/bin/launchctl", &["enable", &format!("user/501/{label}")]),
            ])
        );
        // Nothing loads or starts the job now.
        for s in &steps {
            if let Step::FirstOf(calls) = s {
                for c in calls {
                    assert!(!c.args.iter().any(|a| a == "bootstrap" || a == "kickstart"));
                }
            }
        }
    }

    /// Broken, this shows `off` removing the agent (the start on demand
    /// needs it), leaving `RunAtLoad` true, or writing an agent where
    /// there was none.
    #[test]
    fn off_keeps_the_agent_with_run_at_load_false_and_writes_nothing_new() {
        let home = Path::new("/Users/u");
        let mine = user_file(home);
        let old = agent_text(Path::new("/x"), true, false).unwrap();
        let read = |p: &Path| (p == mine).then(|| old.clone());
        let steps = set_plan(false, Some(home), 501, Path::new("/x"), &read).unwrap();
        assert_eq!(steps.len(), 1, "{steps:?}");
        let Step::Write { file, text } = &steps[0] else {
            panic!("{steps:?}");
        };
        assert_eq!(file, &mine);
        assert_eq!(run_at_load(text), Some(false));
        assert!(
            set_plan(false, Some(home), 501, Path::new("/x"), &none)
                .unwrap()
                .is_empty()
        );
    }

    /// Broken, these show the administrator's agent for every account
    /// changed by one account, or a refusal where nothing needed changing.
    #[test]
    fn the_machines_agent_alone_is_the_administrators() {
        let home = Path::new("/Users/u");
        let off = agent_text(Path::new("/x"), false, false).unwrap();
        let on = agent_text(Path::new("/x"), true, false).unwrap();
        let machine_off = |p: &Path| (p == system_file()).then(|| off.clone());
        let machine_on = |p: &Path| (p == system_file()).then(|| on.clone());
        assert_eq!(
            set_plan(true, Some(home), 501, Path::new("/x"), &machine_off).unwrap_err(),
            Error::Refused(machine_agent_refusal())
        );
        assert!(
            set_plan(false, Some(home), 501, Path::new("/x"), &machine_off)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            set_plan(false, Some(home), 501, Path::new("/x"), &machine_on).unwrap_err(),
            Error::Refused(machine_agent_refusal())
        );
        assert!(machine_agent_refusal().contains("/Library/LaunchAgents"));
        assert!(machine_agent_refusal().contains("administrator"));
        // The account's own agent beside it: that one is changed.
        let mine = user_file(home);
        let both = |p: &Path| (p == mine || p == system_file()).then(|| off.clone());
        assert_eq!(
            set_plan(true, Some(home), 501, Path::new("/x"), &both)
                .unwrap()
                .len(),
            2
        );
    }

    /// Broken, these show root (which has no login session of its own)
    /// given an agent, a missing home accepted, or a path that would
    /// break the property list written into it.
    #[test]
    fn root_no_home_and_an_unwritable_path_are_refused() {
        let home = Path::new("/Users/u");
        assert_eq!(
            set_plan(true, Some(home), 0, Path::new("/x"), &none).unwrap_err(),
            Error::Refused(super::super::root_refusal())
        );
        assert!(
            set_plan(true, None, 501, Path::new("/x"), &none)
                .unwrap_err()
                .refused()
        );
        assert!(
            set_plan(true, Some(home), 501, Path::new("/a\x1bb"), &none)
                .unwrap_err()
                .refused()
        );
    }

    /// Broken, this shows the app's own agent without the app's identifier
    /// (System Settings would name an unknown owner), or a program outside
    /// an app given one.
    #[test]
    fn inside_the_app_the_agent_names_the_bundle() {
        let app = Path::new("/Applications/X.app/Contents/MacOS/session");
        assert!(in_bundle(app));
        assert!(!in_bundle(Path::new("/usr/local/lib/x/session")));
        assert!(!in_bundle(Path::new("/opt/X.app/MacOS/session")));
        assert!(!in_bundle(Path::new("/opt/X/Contents/MacOS/session")));
        let steps = set_plan(true, Some(Path::new("/Users/u")), 501, app, &none).unwrap();
        let Step::Write { text, .. } = &steps[0] else {
            panic!("{steps:?}");
        };
        assert!(text.contains(&format!(
            "<key>AssociatedBundleIdentifiers</key>\n\t<array>\n\t\t<string>{}</string>\n\t</array>\n",
            crabitty_brand::APP_ID
        )));
    }

    /// Broken, these show `RunAtLoad` misread (absent is false), or a
    /// binary property list read as off without a word.
    #[test]
    fn run_at_load_is_read_from_the_text() {
        assert_eq!(
            run_at_load(&agent_text(Path::new("/x"), true, true).unwrap()),
            Some(true)
        );
        assert_eq!(
            run_at_load(&agent_text(Path::new("/x"), false, false).unwrap()),
            Some(false)
        );
        let shipped_style = "<?xml version=\"1.0\"?>\n<plist><dict>\n<key>RunAtLoad</key>\n    <true/>\n</dict></plist>";
        assert_eq!(run_at_load(shipped_style), Some(true));
        assert_eq!(
            run_at_load("<?xml version=\"1.0\"?><plist><dict></dict></plist>"),
            Some(false)
        );
        assert_eq!(run_at_load("bplist00\u{1}"), None);
        let s = status_from(Some("bplist00"), None, None);
        assert!(!s.on);
        assert!(s.note.is_some());
    }

    /// Broken, these show launchd's switched-off state ignored, misread
    /// across the two spellings of `print-disabled`, or another label's
    /// state taken for ours.
    #[test]
    fn a_switched_off_agent_is_reported_off_with_a_word() {
        let label = agent_label();
        let new = format!(
            "disabled services = {{\n\t\"com.example.other\" => enabled\n\t\"{label}\" => disabled\n}}\n"
        );
        assert_eq!(disabled_in(&new, &label), Some(true));
        assert_eq!(
            disabled_in(&format!("\t\"{label}\" => enabled\n"), &label),
            Some(false)
        );
        assert_eq!(
            disabled_in(&format!("\t\"{label}\" => true\n"), &label),
            Some(true)
        );
        assert_eq!(
            disabled_in(&format!("\t\"{label}\" => false\n"), &label),
            Some(false)
        );
        assert_eq!(
            disabled_in("\t\"com.example.other\" => disabled\n", &label),
            None
        );
        assert_eq!(
            disabled_in(&format!("\t\"{label}.more\" => disabled\n"), &label),
            None
        );
        let on = agent_text(Path::new("/x"), true, false).unwrap();
        assert_eq!(
            status_from(Some(&on), None, Some(false)),
            Status {
                on: true,
                note: None
            }
        );
        assert_eq!(
            status_from(Some(&on), None, None),
            Status {
                on: true,
                note: None
            }
        );
        let off = status_from(Some(&on), None, Some(true));
        assert!(!off.on);
        assert!(off.note.unwrap().contains("Login Items"));
        // The account's agent wins over the machine's; none: off.
        let no = agent_text(Path::new("/x"), false, false).unwrap();
        assert!(!status_from(Some(&no), Some(&on), None).on);
        assert!(status_from(None, Some(&on), None).on);
        assert_eq!(
            status_from(None, None, Some(true)),
            Status {
                on: false,
                note: None
            }
        );
    }
}
