//! Which adapter serves this desktop.
//!
//! The choice is made from the environment, in this order: Hyprland's
//! instance variable, sway's socket variable, i3's socket variable with an
//! X11 display, an X11 display, KDE named as the current desktop of a
//! Wayland session, and else the adapter that uses the toolkit alone. The
//! adapters for Hyprland, sway, i3 and other X11 window managers are
//! built; the other desktops are named so the settings page can say what
//! is missing.

use std::path::PathBuf;

use crate::{Caps, Desktop, DesktopKind, Limit, Placer, Toolkit, X11Calls};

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
    /// `SWAYSOCK`: the path of sway's socket.
    pub sway: Option<PathBuf>,
    /// `I3SOCK`: the path of i3's socket.
    pub i3: Option<PathBuf>,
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
            sway: var("SWAYSOCK").map(PathBuf::from),
            i3: var("I3SOCK").map(PathBuf::from),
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
    // The adapters that speak to a socket are built for Linux only.
    let built = (!cfg!(target_os = "linux")).then_some(Limit::NotBuilt);
    if env.hyprland.is_some() {
        desktop(DesktopKind::Hyprland, built)
    } else if env.sway.is_some() {
        desktop(DesktopKind::Sway, built)
    } else if env.i3.is_some() && env.x11 {
        // i3 finds a window by its X11 id, which only an X11 display
        // gives. `I3SOCK` without one names no i3 this process can use.
        desktop(DesktopKind::I3, built)
    } else if env.x11 {
        desktop(DesktopKind::X11, built)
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

/// Whether the desktop [`expected`] names has an adapter that speaks to
/// it here. No socket is opened.
#[must_use]
pub fn has_adapter(desktop: &Desktop) -> bool {
    desktop.limit.is_none()
        && matches!(
            desktop.kind,
            DesktopKind::Hyprland | DesktopKind::Sway | DesktopKind::I3 | DesktopKind::X11
        )
}

/// What the adapter for `desktop` can do while it works; without an
/// adapter, what the toolkit alone does.
#[must_use]
pub fn promised(desktop: &Desktop) -> Caps {
    if !has_adapter(desktop) {
        return Caps::toolkit();
    }
    match desktop.kind {
        DesktopKind::Sway => Caps::sway(),
        DesktopKind::I3 => Caps::i3(),
        DesktopKind::X11 => Caps::x11(),
        _ => Caps::hyprland(),
    }
}

/// The adapter for this desktop. `pid` is this process and `app_id` the
/// application id its windows carry; `x11` the calls into the toolkit's
/// X11 part, which only the adapter for other X11 window managers uses
/// (without them that desktop is served as not built).
///
/// For Hyprland, sway and i3 this opens the desktop's sockets and asks
/// for its version, which can take as long as two request deadlines; on
/// X11 it asks the toolkit what the window manager offers. Call it off
/// the thread that draws. A socket that fails a check, a desktop that
/// does not answer, a version that is too old and a window manager
/// without workspaces all give the adapter that uses the toolkit alone,
/// with the reason in its [`Desktop::limit`].
#[must_use]
pub fn open(
    env: &Env,
    pid: u32,
    app_id: &str,
    x11: Option<Box<dyn X11Calls>>,
) -> Box<dyn Placer + Send> {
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
    #[cfg(target_os = "linux")]
    if desktop.kind == DesktopKind::Sway {
        let guard = crate::socket::Guard::current();
        return match crate::sway::Sway::connect(env, guard, pid, app_id) {
            Ok(adapter) => Box::new(adapter),
            Err((limit, version)) => Box::new(Toolkit::new(Desktop {
                version,
                limit: Some(limit),
                ..desktop
            })),
        };
    }
    #[cfg(target_os = "linux")]
    if desktop.kind == DesktopKind::I3 && desktop.limit.is_none() {
        let guard = crate::socket::Guard::current();
        return match crate::i3::I3::connect(env, guard) {
            Ok(adapter) => Box::new(adapter),
            Err((limit, version)) => Box::new(Toolkit::new(Desktop {
                version,
                limit: Some(limit),
                ..desktop
            })),
        };
    }
    if desktop.kind == DesktopKind::X11 && desktop.limit.is_none() {
        let Some(calls) = x11 else {
            return Box::new(Toolkit::new(Desktop {
                limit: Some(Limit::NotBuilt),
                ..desktop
            }));
        };
        return match crate::x11::X11::connect(calls) {
            Ok(adapter) => Box::new(adapter),
            Err(limit) => Box::new(Toolkit::new(Desktop {
                limit: Some(limit),
                ..desktop
            })),
        };
    }
    let _ = (pid, app_id, x11);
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
            sway: Some(PathBuf::from("/run/user/1000/sway-ipc.sock")),
            i3: Some(PathBuf::from("/run/user/1000/i3/ipc-socket.1")),
            current_desktop: Some("KDE".to_owned()),
            x11: true,
            wayland: true,
        };
        let built = (!cfg!(target_os = "linux")).then_some(Limit::NotBuilt);
        assert_eq!(kind(&all), (DesktopKind::Hyprland, built));
        let mut env = Env {
            hyprland: None,
            ..all
        };
        assert_eq!(kind(&env), (DesktopKind::Sway, built));
        env.sway = None;
        assert_eq!(kind(&env), (DesktopKind::I3, built));
        env.i3 = None;
        assert_eq!(kind(&env), (DesktopKind::X11, built));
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

    /// Every combination of `I3SOCK`, `SWAYSOCK`, the session type and an
    /// X11 display picks the adapter the module text names.
    #[test]
    fn i3_sway_and_x11_are_chosen_for_every_combination() {
        let built = (!cfg!(target_os = "linux")).then_some(Limit::NotBuilt);
        for sway in [false, true] {
            for i3 in [false, true] {
                for x11 in [false, true] {
                    for wayland in [false, true] {
                        let env = Env {
                            runtime_dir: Some(PathBuf::from("/run/user/1000")),
                            sway: sway.then(|| PathBuf::from("/run/user/1000/sway-ipc.sock")),
                            i3: i3.then(|| PathBuf::from("/run/user/1000/i3/ipc-socket.1")),
                            x11,
                            wayland,
                            ..Env::default()
                        };
                        let want = if sway {
                            DesktopKind::Sway
                        } else if i3 && x11 {
                            DesktopKind::I3
                        } else if x11 {
                            DesktopKind::X11
                        } else {
                            DesktopKind::Other
                        };
                        let got = expected(&env);
                        assert_eq!(
                            (got.kind, got.limit),
                            (
                                want,
                                if want == DesktopKind::Other {
                                    None
                                } else {
                                    built
                                }
                            ),
                            "{env:?}"
                        );
                        assert_eq!(
                            has_adapter(&got),
                            want != DesktopKind::Other && built.is_none()
                        );
                    }
                }
            }
        }
        let promised_for = |kind| {
            promised(&Desktop {
                kind,
                version: None,
                name: None,
                wayland: false,
                limit: None,
            })
        };
        assert_eq!(promised_for(DesktopKind::I3), Caps::i3());
        assert_eq!(promised_for(DesktopKind::X11), Caps::x11());
        assert_eq!(promised_for(DesktopKind::Gnome), Caps::toolkit());
    }

    /// Without the toolkit's X11 calls the X11 adapter is not built; KDE
    /// has no adapter: both open no socket.
    #[test]
    fn a_desktop_without_an_adapter_gets_the_toolkit_one() {
        let env = Env {
            x11: true,
            ..Env::default()
        };
        let adapter = open(&env, 1, "test.app.Terminal", None);
        assert_eq!(adapter.desktop().kind, DesktopKind::X11);
        assert_eq!(adapter.desktop().limit, Some(Limit::NotBuilt));
        assert_eq!(adapter.caps(), Caps::toolkit());
        let kde = Env {
            current_desktop: Some("KDE".to_owned()),
            wayland: true,
            ..Env::default()
        };
        let adapter = open(&kde, 1, "test.app.Terminal", None);
        assert_eq!(adapter.desktop().kind, DesktopKind::Kde);
        assert!(!has_adapter(&adapter.desktop()));
        assert_eq!(promised(&adapter.desktop()), Caps::toolkit());
    }

    /// An i3 socket that fails its checks gives the adapter that opens no
    /// socket, with the reason.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_i3_socket_that_fails_its_checks_is_not_used() {
        let env = Env {
            runtime_dir: Some(PathBuf::from("/nonexistent")),
            i3: Some(PathBuf::from("/nonexistent/i3/ipc-socket.1")),
            x11: true,
            ..Env::default()
        };
        let adapter = open(&env, 1, "test.app.Terminal", None);
        assert_eq!(adapter.desktop().kind, DesktopKind::I3);
        assert_eq!(adapter.desktop().limit, Some(Limit::NoAnswer));
        assert_eq!(adapter.caps(), Caps::toolkit());
    }

    /// A sway socket that fails its checks gives the adapter that opens
    /// no socket, with the reason.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_sway_socket_that_fails_its_checks_is_not_used() {
        let env = Env {
            runtime_dir: Some(PathBuf::from("/nonexistent")),
            sway: Some(PathBuf::from("/nonexistent/sway-ipc.sock")),
            wayland: true,
            ..Env::default()
        };
        let expected = expected(&env);
        assert!(has_adapter(&expected));
        assert_eq!(promised(&expected), Caps::sway());
        let adapter = open(&env, 1, "test.app.Terminal", None);
        assert_eq!(adapter.desktop().kind, DesktopKind::Sway);
        assert_eq!(adapter.desktop().limit, Some(Limit::NoAnswer));
        assert_eq!(adapter.caps(), Caps::toolkit());
    }
}
