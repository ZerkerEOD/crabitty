//! System backdrop (daily-driver spec 16) and the system light/dark
//! preference (spec 9.5). Pure code.
//!
//! Sources (Microsoft Learn, read 2026-11-16):
//! - "DWMWINDOWATTRIBUTE": `DWMWA_SYSTEMBACKDROP_TYPE` (38), "supported
//!   starting with Windows 11 Build 22621"; `DWMWA_USE_IMMERSIVE_DARK_MODE`
//!   (20).
//! - "DWM_SYSTEMBACKDROP_TYPE": `DWMSBT_AUTO` 0, `DWMSBT_NONE` 1,
//!   `DWMSBT_MAINWINDOW` 2 (Mica), `DWMSBT_TRANSIENTWINDOW` 3 (Acrylic),
//!   `DWMSBT_TABBEDWINDOW` 4 (Mica Alt, "tabbed window").
//! - "DwmExtendFrameIntoClientArea": negative margins extend the frame over
//!   the whole window ("sheet of glass").
//!
//! Earlier builds get no backdrop (spec 16: "opaque, dark caption per
//! Phase 2"); the undocumented attribute 1029 of build 22000 is not used
//! (ADR 0110: documented APIs only).

use crabitty_config::model::Backdrop;
use crabitty_core::settings::effect::BlurSupport;

/// First build with `DWMWA_SYSTEMBACKDROP_TYPE`: the core's number, so the
/// note on the settings row and what this shell asks DWM for never
/// disagree.
pub(crate) const BACKDROP_MIN_BUILD: u32 = crabitty_core::settings::effect::BACKDROP_MIN_BUILD;

/// What blur this Windows build gives the settings rows' notes: blur
/// behind the window is the Acrylic material ([`backdrop_choice`]), so a
/// build without materials has none (the shell asks for nothing older:
/// documented APIs only); an unknown build says nothing.
pub(crate) fn blur_support(build: Option<u32>) -> BlurSupport {
    match build {
        None => BlurSupport::Unknown,
        Some(b) if b < BACKDROP_MIN_BUILD => BlurSupport::CompositorLacks,
        Some(_) => BlurSupport::Available,
    }
}

/// `DWM_SYSTEMBACKDROP_TYPE` values.
pub(crate) mod dwmsbt {
    pub(crate) const NONE: u32 = 1;
    pub(crate) const MAINWINDOW: u32 = 2;
    pub(crate) const TRANSIENTWINDOW: u32 = 3;
    pub(crate) const TABBEDWINDOW: u32 = 4;
}

/// What the shell asks DWM for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackdropChoice {
    /// `DWMWA_SYSTEMBACKDROP_TYPE` to set, or `None` on builds without the
    /// attribute (nothing is set).
    pub system_type: Option<u32>,
    /// A material is shown: extend the frame over the whole window and
    /// let the strip's background through (spec 4.3).
    pub material: bool,
}

/// The backdrop for `window.backdrop` and `window.blur` on `build` (`None`
/// when the build is unknown: treated as too old).
pub(crate) fn backdrop_choice(
    backdrop: Backdrop,
    blur: bool,
    build: Option<u32>,
) -> BackdropChoice {
    if build.is_none_or(|b| b < BACKDROP_MIN_BUILD) {
        return BackdropChoice {
            system_type: None,
            material: false,
        };
    }
    let t = match backdrop {
        Backdrop::Auto if blur => dwmsbt::TRANSIENTWINDOW,
        Backdrop::Auto | Backdrop::MicaAlt => dwmsbt::TABBEDWINDOW,
        Backdrop::Mica => dwmsbt::MAINWINDOW,
        Backdrop::Acrylic => dwmsbt::TRANSIENTWINDOW,
        // Set explicitly so a hot reload from a material back to `none`
        // removes it.
        Backdrop::None => dwmsbt::NONE,
    };
    BackdropChoice {
        system_type: Some(t),
        material: t != dwmsbt::NONE,
    }
}

/// The build number from the registry's `CurrentBuildNumber` string
/// (`HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion`).
pub(crate) fn parse_build(s: &str) -> Option<u32> {
    s.trim().parse().ok().filter(|&b| b > 0)
}

/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize`,
/// value `AppsUseLightTheme` (spec 9.5): 0 means apps use the dark theme.
pub(crate) const PERSONALIZE_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
/// The value name.
pub(crate) const APPS_USE_LIGHT_THEME: &str = "AppsUseLightTheme";

/// The preference from the `AppsUseLightTheme` DWORD (absent: unknown).
pub(crate) fn prefers_dark(apps_use_light_theme: Option<u32>) -> Option<bool> {
    apps_use_light_theme.map(|v| v == 0)
}

/// Whether a `WM_SETTINGCHANGE` names the colour set (its `lParam` string
/// is `ImmersiveColorSet` when the light/dark choice changes).
pub(crate) fn is_color_set_change(area: &str) -> bool {
    area == "ImmersiveColorSet"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backdrop_table() {
        let new = Some(22631);
        let c = |b, blur| backdrop_choice(b, blur, new).system_type;
        assert_eq!(c(Backdrop::Auto, false), Some(dwmsbt::TABBEDWINDOW));
        assert_eq!(c(Backdrop::Auto, true), Some(dwmsbt::TRANSIENTWINDOW));
        assert_eq!(c(Backdrop::Mica, true), Some(dwmsbt::MAINWINDOW));
        assert_eq!(c(Backdrop::MicaAlt, false), Some(dwmsbt::TABBEDWINDOW));
        assert_eq!(c(Backdrop::Acrylic, false), Some(dwmsbt::TRANSIENTWINDOW));
        assert_eq!(c(Backdrop::None, true), Some(dwmsbt::NONE));
        assert!(!backdrop_choice(Backdrop::None, false, new).material);
        assert!(backdrop_choice(Backdrop::Auto, false, new).material);
        for old in [None, Some(19045), Some(22000), Some(22620)] {
            let r = backdrop_choice(Backdrop::Acrylic, true, old);
            assert_eq!(r.system_type, None);
            assert!(!r.material);
        }
        assert!(backdrop_choice(Backdrop::Mica, false, Some(22621)).material);
    }

    #[test]
    fn builds_and_preferences() {
        assert_eq!(parse_build("22631"), Some(22631));
        assert_eq!(parse_build(" 19045\n"), Some(19045));
        assert_eq!(parse_build("x"), None);
        assert_eq!(parse_build("0"), None);
        assert_eq!(prefers_dark(Some(0)), Some(true));
        assert_eq!(prefers_dark(Some(1)), Some(false));
        assert_eq!(prefers_dark(None), None);
        assert!(is_color_set_change("ImmersiveColorSet"));
        assert!(!is_color_set_change("Policy"));
    }

    // Broken, this shows the blur row silent on a Windows build that has
    // no backdrop materials (blur then does nothing), a note on a build
    // that has them, or a note made up from a build nobody knows.
    #[test]
    fn blur_follows_the_build() {
        assert_eq!(blur_support(None), BlurSupport::Unknown);
        assert_eq!(blur_support(Some(19045)), BlurSupport::CompositorLacks);
        assert_eq!(
            blur_support(Some(BACKDROP_MIN_BUILD - 1)),
            BlurSupport::CompositorLacks
        );
        assert_eq!(
            blur_support(Some(BACKDROP_MIN_BUILD)),
            BlurSupport::Available
        );
        assert_eq!(blur_support(Some(26100)), BlurSupport::Available);
        // The shell asks DWM for a material from the same build on.
        assert!(
            backdrop_choice(Backdrop::Auto, true, Some(BACKDROP_MIN_BUILD))
                .system_type
                .is_some()
        );
    }
}
