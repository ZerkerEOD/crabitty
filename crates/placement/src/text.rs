//! What the settings page says about this desktop.

use crate::{Caps, Desktop, DesktopKind, HYPRLAND_MINIMUM, Limit, SetWhen};

/// What every desktop gives, whatever else it lacks.
const WITHOUT: &str =
    "Windows come back with their size, and maximised or full screen, on the workspace you are on.";

/// One or two sentences for the settings page: what reopened windows get
/// on this desktop, and why not more.
#[must_use]
pub fn describe(desktop: &Desktop, caps: &Caps) -> String {
    match (desktop.kind, desktop.limit) {
        (DesktopKind::Hyprland, None) if caps.workspace.set == SetWhen::BeforeShow => {
            "On Hyprland a window comes back on its workspace, and a floating window also at its position and size.".to_owned()
        }
        (DesktopKind::Hyprland, None) if caps.workspace.set == SetWhen::AfterShow => {
            "On Hyprland a window is put back on its workspace, and a floating window also at its position and size. A window is moved after it appears, so it can show on the current workspace for a moment.".to_owned()
        }
        (DesktopKind::Hyprland, Some(Limit::TooOld)) => format!(
            "This version of Hyprland is older than {}.{}, so a window cannot be put back on its workspace. {WITHOUT}",
            HYPRLAND_MINIMUM.major, HYPRLAND_MINIMUM.minor
        ),
        (DesktopKind::Hyprland, None | Some(Limit::NoAnswer)) => format!(
            "Hyprland did not answer as expected, so a window cannot be put back on its workspace until the next start. {WITHOUT}"
        ),
        (DesktopKind::Sway, None) if caps.workspace.set == SetWhen::AfterShow => {
            "On sway a window is put back on its workspace, and a floating window also at its position and size. A window is moved after it appears, so it can show on the current workspace for a moment.".to_owned()
        }
        (DesktopKind::Sway, None | Some(Limit::NoAnswer)) => format!(
            "Sway did not answer as expected, so a window cannot be put back on its workspace until the next start. {WITHOUT}"
        ),
        (DesktopKind::I3, None) if caps.workspace.set == SetWhen::AfterShow => {
            "On i3 a window is put back on its workspace, and a floating window also at its size, but not at its position. A window is moved after it appears, so it can show on the current workspace for a moment.".to_owned()
        }
        (DesktopKind::I3, None | Some(Limit::NoAnswer)) => format!(
            "i3 did not answer as expected, so a window cannot be put back on its workspace until the next start. {WITHOUT}"
        ),
        (DesktopKind::X11, None) if caps.workspace.set == SetWhen::AfterShow => {
            "On this X11 desktop a window is put back on its workspace, but not at its position. A window is moved after it appears, so it can show on the current workspace for a moment.".to_owned()
        }
        (DesktopKind::X11, Some(Limit::Unsupported)) => format!(
            "This window manager does not let an application choose the workspace of its windows. {WITHOUT}"
        ),
        (DesktopKind::X11, None | Some(Limit::NoAnswer)) => format!(
            "The window manager did not answer as expected, so a window cannot be put back on its workspace until the next start. {WITHOUT}"
        ),
        (kind, Some(_)) => {
            let name = match kind {
                DesktopKind::Hyprland => "Hyprland on this system",
                DesktopKind::Sway => "sway",
                DesktopKind::I3 => "i3",
                DesktopKind::Kde => "KDE",
                DesktopKind::Gnome => "GNOME",
                DesktopKind::X11 | DesktopKind::Other => "desktops that use X11",
            };
            format!(
                "Putting a window back on its workspace is not built yet for {name}. {WITHOUT}"
            )
        }
        (kind, None) => {
            let name = match kind {
                DesktopKind::Gnome => "GNOME",
                _ => desktop.name.as_deref().unwrap_or("this desktop"),
            };
            let wayland = if desktop.wayland { " under Wayland" } else { "" };
            format!(
                "On {name}{wayland} an application cannot choose the workspace or the position of its windows. {WITHOUT}"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Version;

    fn desktop(kind: DesktopKind, limit: Option<Limit>) -> Desktop {
        Desktop {
            kind,
            version: None,
            name: None,
            wayland: true,
            limit,
        }
    }

    #[test]
    fn gnome_gets_the_sentence_of_the_specification() {
        assert_eq!(
            describe(&desktop(DesktopKind::Gnome, None), &Caps::toolkit()),
            "On GNOME under Wayland an application cannot choose the workspace or the position of its windows. Windows come back with their size, and maximised or full screen, on the workspace you are on."
        );
    }

    #[test]
    fn another_desktop_gets_the_same_sentence_with_its_name() {
        let mut d = desktop(DesktopKind::Other, None);
        d.name = Some("niri".to_owned());
        assert_eq!(
            describe(&d, &Caps::toolkit()),
            "On niri under Wayland an application cannot choose the workspace or the position of its windows. Windows come back with their size, and maximised or full screen, on the workspace you are on."
        );
        d.name = None;
        d.wayland = false;
        assert_eq!(
            describe(&d, &Caps::toolkit()),
            "On this desktop an application cannot choose the workspace or the position of its windows. Windows come back with their size, and maximised or full screen, on the workspace you are on."
        );
    }

    #[test]
    fn hyprland_is_described_by_what_it_can_do_now() {
        let working = desktop(DesktopKind::Hyprland, None);
        // The workspace is set before the window shows.
        assert_eq!(
            describe(&working, &Caps::hyprland()),
            "On Hyprland a window comes back on its workspace, and a floating window also at its position and size."
        );
        let mut after = Caps::hyprland();
        after.workspace.set = SetWhen::AfterShow;
        assert_eq!(
            describe(&working, &after),
            "On Hyprland a window is put back on its workspace, and a floating window also at its position and size. A window is moved after it appears, so it can show on the current workspace for a moment."
        );
        // The adapter turned itself off.
        assert_eq!(
            describe(&working, &Caps::NONE),
            "Hyprland did not answer as expected, so a window cannot be put back on its workspace until the next start. Windows come back with their size, and maximised or full screen, on the workspace you are on."
        );
        assert_eq!(
            describe(
                &desktop(DesktopKind::Hyprland, Some(Limit::NoAnswer)),
                &Caps::toolkit()
            ),
            describe(&working, &Caps::NONE)
        );
        let mut old = desktop(DesktopKind::Hyprland, Some(Limit::TooOld));
        old.version = Some(Version {
            major: 0,
            minor: 54,
            patch: 2,
        });
        assert_eq!(
            describe(&old, &Caps::toolkit()),
            "This version of Hyprland is older than 0.56, so a window cannot be put back on its workspace. Windows come back with their size, and maximised or full screen, on the workspace you are on."
        );
    }

    #[test]
    fn sway_is_described_by_what_it_can_do_now() {
        let working = desktop(DesktopKind::Sway, None);
        assert_eq!(
            describe(&working, &Caps::sway()),
            "On sway a window is put back on its workspace, and a floating window also at its position and size. A window is moved after it appears, so it can show on the current workspace for a moment."
        );
        let off = "Sway did not answer as expected, so a window cannot be put back on its workspace until the next start. Windows come back with their size, and maximised or full screen, on the workspace you are on.";
        assert_eq!(describe(&working, &Caps::NONE), off);
        assert_eq!(
            describe(
                &desktop(DesktopKind::Sway, Some(Limit::NoAnswer)),
                &Caps::toolkit()
            ),
            off
        );
    }

    #[test]
    fn i3_and_x11_are_described_by_what_they_can_do_now() {
        assert_eq!(
            describe(&desktop(DesktopKind::I3, None), &Caps::i3()),
            "On i3 a window is put back on its workspace, and a floating window also at its size, but not at its position. A window is moved after it appears, so it can show on the current workspace for a moment."
        );
        let i3_off = "i3 did not answer as expected, so a window cannot be put back on its workspace until the next start. Windows come back with their size, and maximised or full screen, on the workspace you are on.";
        assert_eq!(
            describe(&desktop(DesktopKind::I3, None), &Caps::NONE),
            i3_off
        );
        assert_eq!(
            describe(
                &desktop(DesktopKind::I3, Some(Limit::NoAnswer)),
                &Caps::toolkit()
            ),
            i3_off
        );
        assert_eq!(
            describe(&desktop(DesktopKind::X11, None), &Caps::x11()),
            "On this X11 desktop a window is put back on its workspace, but not at its position. A window is moved after it appears, so it can show on the current workspace for a moment."
        );
        assert_eq!(
            describe(
                &desktop(DesktopKind::X11, Some(Limit::Unsupported)),
                &Caps::toolkit()
            ),
            "This window manager does not let an application choose the workspace of its windows. Windows come back with their size, and maximised or full screen, on the workspace you are on."
        );
        let x11_off = "The window manager did not answer as expected, so a window cannot be put back on its workspace until the next start. Windows come back with their size, and maximised or full screen, on the workspace you are on.";
        assert_eq!(
            describe(&desktop(DesktopKind::X11, None), &Caps::NONE),
            x11_off
        );
        assert_eq!(
            describe(
                &desktop(DesktopKind::X11, Some(Limit::NoAnswer)),
                &Caps::toolkit()
            ),
            x11_off
        );
    }

    #[test]
    fn a_desktop_whose_adapter_is_not_built_says_so() {
        for (kind, name) in [
            (DesktopKind::Sway, "sway"),
            (DesktopKind::I3, "i3"),
            (DesktopKind::Kde, "KDE"),
            (DesktopKind::X11, "desktops that use X11"),
        ] {
            assert_eq!(
                describe(&desktop(kind, Some(Limit::NotBuilt)), &Caps::toolkit()),
                format!(
                    "Putting a window back on its workspace is not built yet for {name}. Windows come back with their size, and maximised or full screen, on the workspace you are on."
                )
            );
        }
    }

    /// No sentence carries a name from the environment that was not
    /// reduced to plain characters, and none is empty.
    #[test]
    fn every_case_gives_plain_sentences() {
        let kinds = [
            DesktopKind::Hyprland,
            DesktopKind::Sway,
            DesktopKind::I3,
            DesktopKind::X11,
            DesktopKind::Kde,
            DesktopKind::Gnome,
            DesktopKind::Other,
        ];
        let limits = [
            None,
            Some(Limit::NotBuilt),
            Some(Limit::TooOld),
            Some(Limit::NoAnswer),
            Some(Limit::Unsupported),
        ];
        for kind in kinds {
            for limit in limits {
                for caps in [
                    Caps::NONE,
                    Caps::toolkit(),
                    Caps::hyprland(),
                    Caps::i3(),
                    Caps::x11(),
                ] {
                    let text = describe(&desktop(kind, limit), &caps);
                    assert!(text.ends_with('.'), "{text}");
                    assert!(text.is_ascii(), "{text}");
                    assert!(!text.contains("  "), "{text}");
                }
            }
        }
    }
}
