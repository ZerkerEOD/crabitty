//! Which adapter serves this desktop.
//!
//! The choice is made from the environment, in this order: Hyprland's
//! instance variable, sway's socket variable, i3's socket variable, an X11
//! display, KDE named as the current desktop of a Wayland session, and
//! else the adapter that uses the toolkit alone. Only the Hyprland adapter
//! is built; the other desktops are named so the settings page can say
//! what is missing.

use std::path::PathBuf;

use crate::{Desktop, DesktopKind, Limit, Placer, Toolkit};

/// The longest desktop name that is shown.
const MAX_DESKTOP_NAME: usize = 32;

/// What the choice of an adapter depends on. A test fills this in by
/// hand; nothing in this crate reads the process environment except
/// [`Env::from_process`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Env {
    /// `XDG_RUNTIME_DIR`.
    pub runtime_dir: Option<PathBuf>,
    /// `HYPRLAND_INSTANCE_SIGNATURE`.
    pub hyprland: Option<String>,
    /// Whether `SWAYSOCK` is set.
    pub sway: bool,
    /// Whether `I3SOCK` is set.
    pub i3: bool,
    /// `XDG_CURRENT_DESKTOP`.
    pub current_desktop: Option<String>,
    /// Whether the toolkit's display is an X11 display.
    pub x11: bool,
    /// Whether the toolkit's display is a Wayland display.
    pub wayland: bool,
}

impl Env {
    /// The process environment, with what the toolkit says about its
    /// display. A variable that is set to nothing counts as not set.
    #[must_use]
    pub fn from_process(x11: bool, wayland: bool) -> Self {
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        Self {
            runtime_dir: var("XDG_RUNTIME_DIR").map(PathBuf::from),
            hyprland: var("HYPRLAND_INSTANCE_SIGNATURE").map(|v| v.to_string_lossy().into_owned()),
            sway: var("SWAYSOCK").is_some(),
            i3: var("I3SOCK").is_some(),
            current_desktop: var("XDG_CURRENT_DESKTOP").map(|v| v.to_string_lossy().into_owned()),
            x11,
            wayland,
        }
    }

    fn current_desktop_has(&self, name: &str) -> bool {
        self.current_desktop
            .as_deref()
            .is_some_and(|list| list.split(':').any(|part| part.eq_ignore_ascii_case(name)))
    }

    /// The first name in `XDG_CURRENT_DESKTOP`, when it is short and made
    /// of plain characters.
    fn desktop_name(&self) -> Option<String> {
        let first = self.current_desktop.as_deref()?.split(':').next()?.trim();
        let plain = (1..=MAX_DESKTOP_NAME).contains(&first.len())
            && first
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'_' | b'.' | b'-'));
        plain.then(|| first.to_owned())
    }
}

/// The desktop the environment names, without asking it anything: no
/// socket is opened. For Hyprland this assumes that the adapter will
/// work; [`open`] finds out.
#[must_use]
pub fn expected(env: &Env) -> Desktop {
    let desktop = |kind, limit| Desktop {
        kind,
        version: None,
        name: None,
        wayland: env.wayland,
        limit,
    };
    if env.hyprland.is_some() {
        // The adapter is built for Linux only.
        let limit = (!cfg!(target_os = "linux")).then_some(Limit::NotBuilt);
        desktop(DesktopKind::Hyprland, limit)
    } else if env.sway {
        desktop(DesktopKind::Sway, Some(Limit::NotBuilt))
    } else if env.i3 {
        desktop(DesktopKind::I3, Some(Limit::NotBuilt))
    } else if env.x11 {
        desktop(DesktopKind::X11, Some(Limit::NotBuilt))
    } else if env.wayland && env.current_desktop_has("KDE") {
        desktop(DesktopKind::Kde, Some(Limit::NotBuilt))
    } else if env.current_desktop_has("GNOME") {
        desktop(DesktopKind::Gnome, None)
    } else {
        Desktop {
            name: env.desktop_name(),
            ..desktop(DesktopKind::Other, None)
        }
    }
}

/// The adapter for this desktop. `pid` is this process and `app_id` the
/// application id its windows carry.
///
/// For Hyprland this opens the desktop's sockets and asks for its
/// version, which can take as long as two request deadlines: call it off
/// the thread that draws. A socket that fails a check, a desktop that
/// does not answer and a version that is too old all give the adapter
/// that uses the toolkit alone, with the reason in its
/// [`Desktop::limit`].
#[must_use]
pub fn open(env: &Env, pid: u32, app_id: &str) -> Box<dyn Placer + Send> {
    let desktop = expected(env);
    #[cfg(target_os = "linux")]
    if desktop.kind == DesktopKind::Hyprland {
        let guard = crate::socket::Guard::current();
        return match crate::hyprland::Hyprland::connect(env, guard, pid, app_id) {
            Ok(adapter) => Box::new(adapter),
            Err((limit, version)) => Box::new(Toolkit::new(Desktop {
                version,
                limit: Some(limit),
                ..desktop
            })),
        };
    }
    let _ = (pid, app_id);
    Box::new(Toolkit::new(desktop))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(env: &Env) -> (DesktopKind, Option<Limit>) {
        let d = expected(env);
        (d.kind, d.limit)
    }

    #[test]
    fn the_adapter_is_chosen_in_the_documented_order() {
        let all = Env {
            runtime_dir: None,
            hyprland: Some("abc_1_2".to_owned()),
            sway: true,
            i3: true,
            current_desktop: Some("KDE".to_owned()),
            x11: true,
            wayland: true,
        };
        let hyprland = (!cfg!(target_os = "linux")).then_some(Limit::NotBuilt);
        assert_eq!(kind(&all), (DesktopKind::Hyprland, hyprland));
        let mut env = Env {
            hyprland: None,
            ..all
        };
        assert_eq!(kind(&env), (DesktopKind::Sway, Some(Limit::NotBuilt)));
        env.sway = false;
        assert_eq!(kind(&env), (DesktopKind::I3, Some(Limit::NotBuilt)));
        env.i3 = false;
        assert_eq!(kind(&env), (DesktopKind::X11, Some(Limit::NotBuilt)));
        env.x11 = false;
        assert_eq!(kind(&env), (DesktopKind::Kde, Some(Limit::NotBuilt)));
        // KDE is its own case on Wayland only.
        env.wayland = false;
        assert_eq!(kind(&env), (DesktopKind::Other, None));
        env.wayland = true;
        env.current_desktop = Some("ubuntu:GNOME".to_owned());
        assert_eq!(kind(&env), (DesktopKind::Gnome, None));
        env.current_desktop = Some("COSMIC".to_owned());
        assert_eq!(kind(&env), (DesktopKind::Other, None));
        assert_eq!(expected(&env).name.as_deref(), Some("COSMIC"));
        assert_eq!(kind(&Env::default()), (DesktopKind::Other, None));
        assert_eq!(expected(&Env::default()).name, None);
    }

    #[test]
    fn a_desktop_name_is_shown_only_when_it_is_plain() {
        let name = |text: &str| {
            expected(&Env {
                current_desktop: Some(text.to_owned()),
                wayland: true,
                ..Env::default()
            })
            .name
        };
        assert_eq!(name("niri").as_deref(), Some("niri"));
        assert_eq!(name("Budgie:GNOME"), None, "GNOME is its own case");
        assert_eq!(name("river:wlroots").as_deref(), Some("river"));
        assert_eq!(name("a\u{1b}[31mb"), None);
        assert_eq!(name("<b>x</b>"), None);
        assert_eq!(name(&"a".repeat(33)), None);
        assert_eq!(name(":"), None);
    }

    /// Every desktop but Hyprland gets the adapter that opens no socket.
    #[test]
    fn a_desktop_without_an_adapter_gets_the_toolkit_one() {
        let env = Env {
            sway: true,
            wayland: true,
            ..Env::default()
        };
        let adapter = open(&env, 1, "test.app.Terminal");
        assert_eq!(adapter.desktop().kind, DesktopKind::Sway);
        assert_eq!(adapter.caps(), crate::Caps::toolkit());
    }
}
