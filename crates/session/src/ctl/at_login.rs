//! `sessiond --at-login on|off|status`: whether the system starts the
//! session daemon when the person logs in
//! (`crabitty_session_transport::at_login`: the user unit on Linux, the
//! launchd agent on macOS, the `Run` entry on Windows). `on` and `off`
//! also record the choice as the setting `[sessiond] start_at_login` in
//! the user's config file, so the setting and the system agree; saving
//! that setting in the settings window runs this command. `status` says
//! what the system does, and says so when it differs from the setting.
//!
//! The program a login starts is this session executable (on Windows the
//! launcher found from it).

use std::path::Path;

use crabitty_core::launch::{AtLogin, exit_code};
use crabitty_session_transport::at_login::{self, Error, Status};

use super::run::Console;

/// Runs `sessiond --at-login`; the exit status.
pub(crate) fn run(op: AtLogin, con: &mut Console<'_>) -> u8 {
    let program = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            return fail(
                con,
                &Error::Failed(format!(
                    "The session executable's own path is not known: {e}."
                )),
            );
        }
    };
    let setting = setting_in_force();
    match op {
        AtLogin::Status => match at_login::status(&program) {
            Ok(s) => {
                for line in status_lines(&s, setting) {
                    let _ = writeln!(con.out, "{line}");
                }
                exit_code::SUCCESS
            }
            Err(e) => fail(con, &e),
        },
        AtLogin::On | AtLogin::Off => {
            let on = op == AtLogin::On;
            if let Err(e) = at_login::set(on, &program) {
                return fail(con, &e);
            }
            let _ = writeln!(con.out, "{}", done(on));
            if setting != Some(on)
                && let Err(m) = save_setting(on)
            {
                let _ = writeln!(con.err, "{}: {m}", crabitty_brand::BINARY_NAME);
            }
            after_set(on, &program, con)
        }
    }
}

/// After `on` or `off`: what the system says now. A system that still
/// says otherwise is a failure, with its reason.
fn after_set(on: bool, program: &Path, con: &mut Console<'_>) -> u8 {
    match at_login::status(program) {
        Ok(s) if s.on == on => {
            if let Some(n) = &s.note {
                let _ = writeln!(con.out, "{n}");
            }
            exit_code::SUCCESS
        }
        Ok(s) => {
            let _ = writeln!(
                con.err,
                "{}: {}",
                crabitty_brand::BINARY_NAME,
                s.note.unwrap_or_else(|| still(on))
            );
            exit_code::FAILURE
        }
        // The change was made; the question after it is only a check.
        Err(e) => {
            let _ = writeln!(con.err, "{}: {}", crabitty_brand::BINARY_NAME, e.message());
            exit_code::SUCCESS
        }
    }
}

/// Prints the sentence; the exit status for it (refused: 7).
fn fail(con: &mut Console<'_>, e: &Error) -> u8 {
    let _ = writeln!(con.err, "{}: {}", crabitty_brand::BINARY_NAME, e.message());
    exit_for(e)
}

/// The exit status for an error: refused before anything changed is
/// [`exit_code::REFUSED`], anything else [`exit_code::FAILURE`].
fn exit_for(e: &Error) -> u8 {
    if e.refused() {
        exit_code::REFUSED
    } else {
        exit_code::FAILURE
    }
}

/// What `on` and `off` say when they are done.
fn done(on: bool) -> &'static str {
    if on {
        "The daemon will start when you log in."
    } else {
        "The daemon will no longer start when you log in."
    }
}

/// When the system still says otherwise after `on` or `off`.
fn still(on: bool) -> String {
    format!(
        "The system still reports that the daemon {} at login; `{} sessiond --at-login status` \
         shows what it says.",
        if on { "does not start" } else { "starts" },
        crabitty_brand::BINARY_NAME
    )
}

/// What `status` prints: the system's state, its note, and a sentence
/// when the setting (`None`: not known) asks for the other.
fn status_lines(s: &Status, setting: Option<bool>) -> Vec<String> {
    let mut v = vec![if s.on {
        "The daemon starts when you log in.".to_owned()
    } else {
        "The daemon does not start when you log in.".to_owned()
    }];
    if let Some(n) = &s.note {
        v.push(n.clone());
    }
    let bin = crabitty_brand::BINARY_NAME;
    match setting {
        Some(true) if !s.on => v.push(format!(
            "Your settings ask for it to start at login ([sessiond] start_at_login = true); \
             `{bin} sessiond --at-login on` sets the system up again."
        )),
        Some(false) if s.on => v.push(format!(
            "Your settings ask for it not to start at login ([sessiond] start_at_login = false); \
             `{bin} sessiond --at-login off` turns it off in the system too."
        )),
        _ => {}
    }
    v
}

/// `[sessiond] start_at_login` as the configuration in force has it
/// (`None` when the configuration does not load).
fn setting_in_force() -> Option<bool> {
    let sources = crabitty_config::Sources::platform_default(None);
    crabitty_config::load(&sources)
        .ok()
        .map(|l| l.config.sessiond.start_at_login)
}

/// Records the choice in the user's config file; a sentence when it could
/// not be.
fn save_setting(on: bool) -> Result<(), String> {
    use crabitty_config::edit::{Edit, Value};
    let sources = crabitty_config::Sources::platform_default(None);
    let Some(path) = sources.user else {
        return Err(
            "The setting [sessiond] start_at_login was not saved: no config file location is \
             known."
                .into(),
        );
    };
    crabitty_core::instance::apply_edits_to(
        &path,
        &[Edit::set("sessiond.start_at_login", Value::Boolean(on))],
    )
    .map_err(|e| {
        format!(
            "The setting [sessiond] start_at_login was not saved in {}: {}.",
            path.display(),
            e.to_string().trim_end_matches('.')
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows a refusal (root, no user manager, a path too
    /// long) given the general failure status, or a failure given 7.
    #[test]
    fn a_refusal_is_seven_and_a_failure_is_one() {
        assert_eq!(exit_for(&Error::Refused("no.".into())), exit_code::REFUSED);
        assert_eq!(exit_for(&Error::Failed("bad.".into())), exit_code::FAILURE);
    }

    /// Broken, these show the status said the wrong way round, the
    /// system's own note lost, or a setting that asks for the other left
    /// without a word (or a word printed when both agree).
    #[test]
    fn the_status_says_what_the_system_does_and_when_the_setting_differs() {
        let on = Status {
            on: true,
            note: None,
        };
        let off = Status {
            on: false,
            note: Some("Switched off elsewhere.".into()),
        };
        assert_eq!(
            status_lines(&on, Some(true)),
            ["The daemon starts when you log in."]
        );
        assert_eq!(status_lines(&on, None).len(), 1);
        let lines = status_lines(&off, Some(true));
        assert_eq!(lines[0], "The daemon does not start when you log in.");
        assert_eq!(lines[1], "Switched off elsewhere.");
        assert!(lines[2].contains("start_at_login = true"), "{lines:?}");
        assert!(lines[2].contains("sessiond --at-login on"), "{lines:?}");
        let lines = status_lines(&on, Some(false));
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("sessiond --at-login off"), "{lines:?}");
        assert_eq!(status_lines(&off, Some(false)).len(), 2);
    }

    /// Broken, these show `on` and `off` answered with each other's
    /// sentence.
    #[test]
    fn on_and_off_say_which_they_did() {
        assert_eq!(done(true), "The daemon will start when you log in.");
        assert_eq!(
            done(false),
            "The daemon will no longer start when you log in."
        );
        assert!(still(true).contains("does not start"));
        assert!(still(false).contains("daemon starts"));
    }
}
