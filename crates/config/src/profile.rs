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

/// [`resolve`], with the profile's `theme` resolved into its colours
/// (daily-driver spec 8 and 9.2). [`apply`] only records the theme's name:
/// colours are resolved at the TOML table level by the loader, so the
/// profile's theme is put above the file layers of `sources` and only the
/// `[colors]` keys no layer sets come from it. With `sources` `None` the
/// theme's colours apply over the defaults. A theme that cannot be loaded
/// (a broken theme file) leaves `base`'s colours.
pub fn resolve_in(
    base: &Config,
    name: &str,
    sources: Option<&crate::Sources>,
) -> Result<Config, UnknownProfile> {
    let mut c = resolve(base, name)?;
    if let Some(theme) = base.profile.get(name).and_then(|p| p.theme.as_ref())
        && let Ok(colors) = crate::load::theme_colors(sources, theme)
    {
        c.colors = colors;
    }
    Ok(c)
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

    #[test]
    fn a_profile_theme_changes_the_colours_but_not_explicit_ones() {
        use crate::model::ThemeSetting;
        let dir = std::env::temp_dir().join(format!("cfg-profile-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let user = dir.join("config.toml");
        std::fs::write(&user, "[colors]\nforeground = \"#123456\"\n").unwrap();
        let sources = crate::Sources {
            user: Some(user),
            ..crate::Sources::default()
        };
        let mut base = crate::load(&sources).unwrap().config;
        base.profile.insert(
            "old".into(),
            Profile {
                theme: Some(ThemeSetting::Name("classic".into())),
                ..Profile::default()
            },
        );
        let classic = crate::parse_str("theme = \"classic\"", crate::Layer::User)
            .unwrap()
            .config
            .colors;
        let c = resolve_in(&base, "old", Some(&sources)).unwrap();
        assert_eq!(c.theme, ThemeSetting::Name("classic".into()));
        assert_eq!(c.colors.background, classic.background);
        assert_eq!(c.colors.palette, classic.palette);
        assert_eq!(
            c.colors.foreground,
            crate::ColorValue::new(0x12, 0x34, 0x56)
        );
        assert_ne!(
            base.colors.palette, classic.palette,
            "the default theme differs"
        );
        // Without sources the theme's colours apply over the defaults.
        let c = resolve_in(&base, "old", None).unwrap();
        assert_eq!(c.colors, classic);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
