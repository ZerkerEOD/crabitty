//! Profile layers (spec 5.4 "profile" layer; `docs/specs/daily-driver.md`
//! section 8).
//!
//! A profile is a flat set of optional overrides
//! ([`Profile`](crate::model::Profile)). Resolving one copies every set
//! field over the window's configuration; nothing else changes, so a
//! profile never resets a key the user set. Detected profiles (core's
//! `profile` module) are converted into the same type, so user and
//! detected profiles resolve alike.
//!
//! **Skeleton status.** [`resolve`] is complete; the loader does not accept
//! `[profile.NAME]` tables yet (work package WP-P adds their validation in
//! `validate.rs`, reusing the key table with the profile's flat names).

use crate::Config;
use crate::model::Profile;

/// A profile name that is not defined.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownProfile(pub String);

impl std::fmt::Display for UnknownProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no profile named {:?}", self.0)
    }
}

impl std::error::Error for UnknownProfile {}

/// `base` with the user profile `name` applied.
pub fn resolve(base: &Config, name: &str) -> Result<Config, UnknownProfile> {
    let p = base
        .profile
        .get(name)
        .ok_or_else(|| UnknownProfile(name.to_owned()))?;
    Ok(apply(base, p))
}

/// `base` with `profile` applied (user or detected).
pub fn apply(base: &Config, profile: &Profile) -> Config {
    let mut c = base.clone();
    if let Some(v) = &profile.program {
        c.shell.program = Some(v.clone());
    }
    if let Some(v) = &profile.args {
        c.shell.args = v.clone();
    }
    if let Some(v) = profile.login {
        c.shell.login = v;
    }
    if let Some(v) = &profile.working_directory {
        c.shell.working_directory = Some(v.clone());
    }
    if let Some(v) = &profile.env {
        c.shell
            .env
            .extend(v.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    if let Some(v) = &profile.term {
        c.shell.term = Some(v.clone());
    }
    if let Some(v) = &profile.theme {
        c.theme = v.clone();
    }
    if let Some(v) = &profile.font_family {
        c.font.family = v.clone();
    }
    if let Some(v) = profile.font_size {
        c.font.size = v;
    }
    if let Some(v) = profile.opacity {
        c.window.opacity = v;
    }
    if let Some(v) = profile.cursor_shape {
        c.cursor.shape = v;
    }
    if let Some(v) = profile.scrollback_lines {
        c.scrollback.lines = v;
    }
    if let Some(v) = profile.shell_integration {
        c.shell_integration.enabled = v;
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_changes_only_what_it_sets() {
        let mut base = Config::default();
        base.font.family = vec!["Iosevka".into()];
        base.shell.env.insert("A".into(), "1".into());
        base.profile.insert(
            "wsl".into(),
            Profile {
                program: Some("wsl.exe".into()),
                args: Some(vec!["-d".into(), "Ubuntu".into()]),
                env: Some([("B".to_owned(), "2".to_owned())].into()),
                font_size: Some(13.0),
                ..Profile::default()
            },
        );
        let c = resolve(&base, "wsl").unwrap();
        assert_eq!(c.shell.program.as_deref(), Some("wsl.exe"));
        assert_eq!(c.shell.args, ["-d", "Ubuntu"]);
        assert_eq!(c.font.size, 13.0);
        assert_eq!(
            c.font.family,
            ["Iosevka"],
            "unset keys keep the user's value"
        );
        assert_eq!(c.shell.env.len(), 2, "env is added to");
        assert_eq!(resolve(&base, "nope"), Err(UnknownProfile("nope".into())));
    }
}
