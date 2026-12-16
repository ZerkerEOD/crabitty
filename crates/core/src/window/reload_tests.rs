//! A changed setting reaches the open window. Every setting that applies
//! at once and that the window reads is in exactly one of two lists:
//! [`READ_ON_USE`], read from the configuration each time it is used, or
//! [`CACHED_PROBES`], kept in a derived form (renderer options, fonts,
//! colours, the key map, the strip, the bar, the plugin host) that
//! `config_reloaded` must apply again; each of those comes with a probe
//! that changes it through a reload and looks at the effect. A setting
//! added to the table in neither list fails
//! `every_live_setting_the_window_reads_is_listed_once`.
//!
//! Also here: a profile's cursor shape, font and opacity.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Instant;

use crabitty_config::model::{
    CursorShape, Decorations, Hinting, Profile, TabBarMode, ThemeSetting,
};
use crabitty_config::plugin::{PluginTable, PluginValue};
use crabitty_config::status_bar::{BarCommand, BarItem, BarShow, CommandPlace};
use crabitty_config::units::Duration as ConfigDuration;
use crabitty_config::{ActionRef, ApplyScope, ColorValue, Config, ReloadEvent, SETTINGS};
use crabitty_pty::ExitStatus;
use crabitty_render::{Renderer, SurfaceSize, ViewKey};
use crabitty_text::{FontSystem, Scale};
use crabitty_vt_core::term::CursorShape as DrawnShape;

use super::TerminalWindow;
use crate::plugins::PluginsConfig;
use crate::profile::{Detected, ShellKind};
use crate::{
    ClipboardKind, ClipboardToken, Host, Pane, PaneLaunch, PointerShape, PromptId, Waker, apply,
};

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// Records what a reload asks of the shell.
#[derive(Default)]
struct Rec {
    decorations: Option<bool>,
    chrome_changed: u32,
}

impl Host for Rec {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _: ClipboardKind, _: String) {}
    fn read_clipboard(&mut self, _: ClipboardKind, _: ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, visible: bool) {
        self.decorations = Some(visible);
    }
    fn close(&mut self, _: Option<ExitStatus>) {}
    fn chrome_changed(&mut self) {
        self.chrome_changed += 1;
    }
}

thread_local! {
    /// While a probe of this thread watches: what `config_reloaded` gave
    /// the plugin host (the inner `None` until it gave something).
    static PLUGINS_WATCH: RefCell<Option<Option<PluginsConfig>>> = const { RefCell::new(None) };
}

/// Called by `config_reloaded` where it gives the plugin host the
/// reloaded configuration. While a probe of this thread watches, the
/// configuration is kept for the probe and `true` says not to give it to
/// the process's host: that host's echo switch is shared by every test of
/// the process.
pub(super) fn plugins_watched(config: &Config) -> bool {
    PLUGINS_WATCH.with(|w| match &mut *w.borrow_mut() {
        Some(slot) => {
            *slot = Some(PluginsConfig::of(config));
            true
        }
        None => false,
    })
}

// ------------------------------------------------------------- windows

/// The configuration probes start from: the test font, at the size the
/// window's fonts are made with.
fn base() -> Config {
    let mut c = Config::default();
    c.font.family = vec!["TestMono".into()];
    c.font.size = 12.0;
    c
}

/// [`base`] with a status bar at the bottom showing the time.
fn bar_base() -> Config {
    let mut c = base();
    c.status_bar.show = BarShow::Bottom;
    c.status_bar.left = vec![BarItem::Time];
    c
}

/// [`base`] with the user profile `name`.
fn with_profile(name: &str, profile: Profile) -> Config {
    let mut c = base();
    c.profile.insert(name.into(), profile);
    c
}

/// A window made as a shell makes one: fonts and renderer from the
/// files' configuration, its first pane started with `profile`.
fn window_with(config: Config, profile: Option<&str>) -> TerminalWindow {
    let fonts = FontSystem::new(
        &apply::font_config(&config, None),
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("the test font loads");
    let surface = SurfaceSize {
        width: 800,
        height: 600,
        scale: Scale(1.0),
    };
    let size = crabitty_vt_core::Size::new(80, 24);
    let mut pane = Pane::message(
        "",
        "test",
        apply::engine_config(&config, size),
        Arc::new(NoWake),
    );
    pane.set_launch(PaneLaunch {
        profile: profile.map(str::to_owned),
        ..PaneLaunch::default()
    });
    let renderer = Renderer::new(fonts, apply::render_options(&config), surface);
    let mut w = TerminalWindow::new(config, pane, renderer);
    w.disable_discovery();
    w
}

/// A reload of the files' configuration with `change` made to it, as the
/// watcher sends it (the window works out what changed itself).
fn reload(w: &mut TerminalWindow, host: &mut Rec, change: impl FnOnce(&mut Config)) {
    let mut c = w.file_config().clone();
    change(&mut c);
    w.config_reloaded(
        host,
        ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
}

// --------------------------------------------------------------- probes

/// A probe: `Err` says what the reload left as it was.
type Probe = fn() -> Result<(), String>;

/// Makes `change` to a window made with `start()` through a reload, and
/// compares what `look` sees with a window made with the changed
/// configuration: the change shows (the new window looks otherwise than
/// the old one), and the reloaded window looks like the new one.
fn like_a_new_window(
    start: fn() -> Config,
    change: fn(&mut Config),
    look: fn(&TerminalWindow) -> String,
) -> Result<(), String> {
    let mut changed = start();
    change(&mut changed);
    let mut w = window_with(start(), None);
    let before = look(&w);
    let fresh = look(&window_with(changed, None));
    if before == fresh {
        return Err(format!("the probe's change does not show: {before}"));
    }
    let mut host = Rec::default();
    reload(&mut w, &mut host, change);
    let after = look(&w);
    if after == fresh {
        Ok(())
    } else {
        Err(format!("after the reload: {after}; a new window: {fresh}"))
    }
}

fn pane_colors(w: &TerminalWindow) -> String {
    format!("{:?}", w.pane().lock().config().colors)
}

fn render_options(w: &TerminalWindow) -> String {
    format!("{:?}", w.renderer().options())
}

fn highlight_colors(w: &TerminalWindow) -> String {
    format!("{:?}", w.renderer().highlight_colors())
}

fn keymap(w: &TerminalWindow) -> String {
    format!("{:?}", w.keymap().bindings())
}

fn title_mode(w: &TerminalWindow) -> String {
    format!("{:?}", w.title_mode)
}

fn bar_spec(w: &TerminalWindow) -> String {
    format!("{:?}", w.bar)
}

fn colors(change: fn(&mut Config)) -> Result<(), String> {
    like_a_new_window(base, change, pane_colors)
}

fn options(change: fn(&mut Config)) -> Result<(), String> {
    like_a_new_window(base, change, render_options)
}

fn highlights(change: fn(&mut Config)) -> Result<(), String> {
    like_a_new_window(base, change, highlight_colors)
}

fn bar(change: fn(&mut Config)) -> Result<(), String> {
    like_a_new_window(bar_base, change, bar_spec)
}

/// The font system takes the changed `[font]` (its generation moves only
/// when the configuration it is given differs from its own).
fn fonts(change: fn(&mut Config)) -> Result<(), String> {
    let mut w = window_with(base(), None);
    let before = w.renderer().fonts().generation();
    let mut host = Rec::default();
    reload(&mut w, &mut host, change);
    if w.renderer().fonts().generation() > before {
        Ok(())
    } else {
        Err("the fonts kept their configuration".into())
    }
}

/// The plugin host is given the changed `[plugins]` and `[plugin]`.
fn plugins(change: fn(&mut Config)) -> Result<(), String> {
    let mut changed = base();
    change(&mut changed);
    let want = PluginsConfig::of(&changed);
    if want == PluginsConfig::of(&base()) {
        return Err("the probe's change does not show".into());
    }
    let mut w = window_with(base(), None);
    let mut host = Rec::default();
    PLUGINS_WATCH.with(|p| *p.borrow_mut() = Some(None));
    reload(&mut w, &mut host, change);
    let given = PLUGINS_WATCH.with(|p| p.borrow_mut().take()).flatten();
    match given {
        Some(g) if g == want => Ok(()),
        Some(_) => Err("the plugin host was given another configuration".into()),
        None => Err("the plugin host was given nothing".into()),
    }
}

/// The detected profile `auto:zsh` leaves the window's profile list
/// (menus, palette) with the change.
fn detection(change: fn(&mut Config)) -> Result<(), String> {
    let listed = |w: &TerminalWindow| {
        w.registry()
            .dynamic()
            .iter()
            .any(|e| e.action.as_str() == "new_tab:auto:zsh")
    };
    let mut w = window_with(base(), None);
    w.process_state().set_detected(vec![Detected {
        id: "auto:zsh".into(),
        kind: ShellKind::Zsh,
        profile: Profile {
            program: Some("/bin/zsh".into()),
            ..Profile::default()
        },
    }]);
    w.profiles_wake();
    if !listed(&w) {
        return Err("the detected profile is not listed to start with".into());
    }
    let mut host = Rec::default();
    reload(&mut w, &mut host, change);
    if listed(&w) {
        Err("the detected profile is still listed".into())
    } else {
        Ok(())
    }
}

/// `window.decorations`: the shell is told, and the window says so.
fn decorations() -> Result<(), String> {
    let mut w = window_with(base(), None);
    let mut host = Rec::default();
    reload(&mut w, &mut host, |c| {
        c.window.decorations = Decorations::None
    });
    if host.decorations == Some(false) && !w.decorations() {
        Ok(())
    } else {
        Err(format!("the shell was told {:?}", host.decorations))
    }
}

/// `tabs.show`: the strip's height the shell was told of follows, and the
/// pane gets the rows a new window's pane has.
fn tabs_show() -> Result<(), String> {
    let mut changed = base();
    changed.tabs.show = TabBarMode::Always;
    let fresh = window_with(changed, None).pane().lock().size();
    let mut w = window_with(base(), None);
    let before = w.pane().lock().size();
    if before == fresh {
        return Err("the probe's change does not show".into());
    }
    let mut host = Rec::default();
    reload(&mut w, &mut host, |c| c.tabs.show = TabBarMode::Always);
    let size = w.pane().lock().size();
    let strip = w.strip_height;
    if strip > 0 && strip == w.strip_height_now() && host.chrome_changed > 0 && size == fresh {
        Ok(())
    } else {
        Err(format!(
            "strip {strip}, told {} times, pane {size:?}, a new window's {fresh:?}",
            host.chrome_changed
        ))
    }
}

/// The colours of the theme `classic` as the loader resolves them.
fn classic(c: &mut Config) {
    let theme = ThemeSetting::Name("classic".into());
    c.colors = crabitty_config::theme_colors(None, &theme).expect("a built-in theme");
    c.theme = theme;
}

fn a_command() -> BarCommand {
    BarCommand {
        name: "probe".into(),
        argv: vec!["true".into()],
        command: None,
        shell: false,
        interval: ConfigDuration::from_secs(5),
        timeout: ConfigDuration::from_secs(1),
        on: CommandPlace::Here,
    }
}

/// Settings the window keeps in a derived form, each with its probe.
const CACHED_PROBES: &[(&str, Probe)] = &[
    // Broken, this shows the panes keeping the old theme's colours.
    ("theme", || colors(classic)),
    // Broken, this shows a detected profile hidden or turned off that the
    // menus and the palette still offer.
    ("profile_detection.enabled", || {
        detection(|c| c.profile_detection.enabled = false)
    }),
    ("profile_detection.hidden", || {
        detection(|c| c.profile_detection.hidden = vec!["auto:zsh".into()])
    }),
    // Broken, these show the fonts keeping the old `[font]`.
    ("font.family", || {
        fonts(|c| c.font.family = vec!["TestMono".into(), "Second".into()])
    }),
    ("font.size", || fonts(|c| c.font.size = 14.0)),
    ("font.features", || {
        fonts(|c| c.font.features = vec!["ss01".into()])
    }),
    ("font.ligatures", || {
        fonts(|c| c.font.ligatures = !c.font.ligatures)
    }),
    ("font.hinting", || {
        fonts(|c| {
            c.font.hinting = if c.font.hinting == Hinting::Full {
                Hinting::None
            } else {
                Hinting::Full
            }
        })
    }),
    ("font.builtin_box_drawing", || {
        fonts(|c| c.font.builtin_box_drawing = !c.font.builtin_box_drawing)
    }),
    // Broken, these show the panes keeping their old default colours.
    ("colors.foreground", || {
        colors(|c| c.colors.foreground = ColorValue::new(1, 2, 3))
    }),
    ("colors.background", || {
        colors(|c| c.colors.background = ColorValue::new(4, 5, 6))
    }),
    ("colors.cursor", || {
        colors(|c| c.colors.cursor = Some(ColorValue::new(7, 8, 9)))
    }),
    ("colors.palette", || {
        colors(|c| c.colors.palette = vec![ColorValue::new(1, 1, 1)])
    }),
    // Broken, these show the renderer keeping its old options.
    ("colors.cursor_text", || {
        options(|c| c.colors.cursor_text = Some(ColorValue::new(8, 8, 8)))
    }),
    ("colors.selection_background", || {
        options(|c| c.colors.selection_background = ColorValue::new(2, 2, 2))
    }),
    ("colors.selection_foreground", || {
        options(|c| c.colors.selection_foreground = Some(ColorValue::new(3, 3, 3)))
    }),
    ("colors.bold_is_bright", || {
        options(|c| c.colors.bold_is_bright = !c.colors.bold_is_bright)
    }),
    ("colors.minimum_contrast", || {
        options(|c| c.colors.minimum_contrast = 2.0)
    }),
    ("cursor.shape", || {
        options(|c| c.cursor.shape = CursorShape::Bar)
    }),
    ("window.padding", || {
        options(|c| c.window.padding = c.window.padding.saturating_add(7))
    }),
    ("window.opacity", || options(|c| c.window.opacity = 0.5)),
    // Broken, these show search matches drawn in the old colours.
    ("colors.search_match_background", || {
        highlights(|c| c.colors.search_match_background = Some(ColorValue::new(1, 2, 1)))
    }),
    ("colors.search_match_foreground", || {
        highlights(|c| c.colors.search_match_foreground = Some(ColorValue::new(2, 1, 2)))
    }),
    ("colors.search_current_background", || {
        highlights(|c| c.colors.search_current_background = Some(ColorValue::new(3, 1, 3)))
    }),
    ("colors.search_current_foreground", || {
        highlights(|c| c.colors.search_current_foreground = Some(ColorValue::new(1, 3, 1)))
    }),
    // Broken, this shows the title bar kept or dropped against the file.
    ("window.decorations", decorations),
    // Broken, this shows the strip not appearing until something else
    // changes, or the pane keeping rows the strip now covers.
    ("tabs.show", tabs_show),
    // Broken, this shows tab titles made the old way.
    ("tabs.title", || {
        like_a_new_window(base, |c| c.tabs.title = "program".into(), title_mode)
    }),
    // Broken, this shows a new key binding doing nothing.
    ("keybinds", || {
        like_a_new_window(
            base,
            |c| {
                c.keybinds.insert(
                    "ctrl+shift+f9".into(),
                    ActionRef::parse("new_tab").expect("a built-in action"),
                );
            },
            keymap,
        )
    }),
    // Broken, these show the status bar drawn from its old table.
    ("status_bar.show", || {
        bar(|c| c.status_bar.show = BarShow::Off)
    }),
    ("status_bar.left", || {
        bar(|c| c.status_bar.left.push(BarItem::Date))
    }),
    ("status_bar.center", || {
        bar(|c| c.status_bar.center = vec![BarItem::Host])
    }),
    ("status_bar.right", || {
        bar(|c| c.status_bar.right = vec![BarItem::Folder])
    }),
    ("status_bar.interval", || {
        bar(|c| c.status_bar.interval = ConfigDuration::from_secs(7))
    }),
    ("status_bar.separator", || {
        bar(|c| c.status_bar.separator = " ¦ ".into())
    }),
    ("status_bar.format.time", || {
        bar(|c| c.status_bar.format.time.push('!'))
    }),
    ("status_bar.format.date", || {
        bar(|c| c.status_bar.format.date.push('!'))
    }),
    ("status_bar.format.cpu", || {
        bar(|c| c.status_bar.format.cpu.push('!'))
    }),
    ("status_bar.format.load", || {
        bar(|c| c.status_bar.format.load.push('!'))
    }),
    ("status_bar.format.memory", || {
        bar(|c| c.status_bar.format.memory.push('!'))
    }),
    ("status_bar.format.disk", || {
        bar(|c| c.status_bar.format.disk.push('!'))
    }),
    ("status_bar.format.battery", || {
        bar(|c| c.status_bar.format.battery.push('!'))
    }),
    ("status_bar.format.uptime", || {
        bar(|c| c.status_bar.format.uptime.push('!'))
    }),
    ("status_bar.command", || {
        bar(|c| c.status_bar.command = vec![a_command()])
    }),
    // Broken, these show the plugin host running with its old settings.
    ("plugins.enabled", || {
        plugins(|c| c.plugins.enabled = !c.plugins.enabled)
    }),
    ("plugins.allow_untrusted", || {
        plugins(|c| c.plugins.allow_untrusted = !c.plugins.allow_untrusted)
    }),
    ("plugins.disabled", || {
        plugins(|c| c.plugins.disabled = vec!["com.example.demo".into()])
    }),
    ("plugins.developer_mode", || {
        plugins(|c| c.plugins.developer_mode = !c.plugins.developer_mode)
    }),
    ("plugins.registry_url", || {
        plugins(|c| c.plugins.registry_url = "https://plugins.example.org/".into())
    }),
    ("plugins.memory_limit_mb", || {
        plugins(|c| c.plugins.memory_limit_mb = c.plugins.memory_limit_mb.saturating_add(1))
    }),
    ("plugins.call_timeout_ms", || {
        plugins(|c| c.plugins.call_timeout_ms = c.plugins.call_timeout_ms.saturating_add(1))
    }),
    ("plugins.hide_typed_echo", || {
        plugins(|c| c.plugins.hide_typed_echo = !c.plugins.hide_typed_echo)
    }),
    ("plugin", || {
        plugins(|c| {
            c.plugin.insert(
                "com.example.demo".into(),
                PluginTable([("level".to_owned(), PluginValue::Integer(3))].into()),
            );
        })
    }),
];

/// Settings read from the configuration each time they are used, with
/// where.
const READ_ON_USE: &[(&str, &str)] = &[
    ("colors.accent", "chrome_colors, at each frame"),
    ("colors.divider", "chrome_colors, at each frame"),
    ("colors.tab_bar_background", "chrome_colors, at each frame"),
    (
        "colors.tab_active_background",
        "chrome_colors, at each frame",
    ),
    (
        "colors.tab_active_foreground",
        "chrome_colors, at each frame",
    ),
    (
        "colors.tab_inactive_foreground",
        "chrome_colors, at each frame",
    ),
    (
        "colors.letterbox",
        "a session window's chrome, at each frame",
    ),
    ("cursor.blink", "on_wake, at each wake"),
    ("cursor.blink_interval_ms", "blink_interval, at each blink"),
    ("window.blur", "the shells, from config() after each reload"),
    (
        "window.backdrop",
        "the Windows shell, from config() after each reload",
    ),
    (
        "window.style",
        "the shells, from config() after each reload (set_glass)",
    ),
    ("window.option_as_meta", "the macOS shell, at each key"),
    (
        "window.toasts",
        "show_toast, and a reload that turns it off clears the toast",
    ),
    ("shell.on_exit", "a pane's exit"),
    ("clipboard.osc52_write", "a program's clipboard write"),
    ("clipboard.osc52_read", "a program's clipboard read"),
    ("clipboard.copy_on_select", "the end of a selection"),
    ("clipboard.trim_trailing_spaces", "each copy"),
    ("clipboard.confirm_multiline_paste", "each paste"),
    ("mouse.hide_while_typing", "each key"),
    ("mouse.scroll_lines", "each wheel step"),
    (
        "mouse.program_scroll_steps",
        "each wheel step a program that uses the mouse receives",
    ),
    ("mouse.touchpad_scroll_speed", "each touchpad movement"),
    ("mouse.scroll_acceleration", "each wheel step"),
    ("mouse.right_click", "each right click"),
    ("selection.word_separators", "each selection and each frame"),
    ("tabs.new_tab_position", "each layout change (apply_intent)"),
    ("tabs.working_directory", "each new tab"),
    ("tabs.confirm_close", "each close"),
    (
        "tabs.status_pills",
        "chrome_model and the status bar row, at each frame",
    ),
    (
        "splits.divider_width",
        "the layout, at each frame and each resize",
    ),
    ("splits.inactive_dim", "each frame"),
    ("splits.focus_follows_mouse", "each pointer move"),
    ("splits.working_directory", "each split"),
    ("search.case", "when a search bar opens"),
    ("search.regex", "when a search bar opens"),
    ("search.wrap", "when a search bar opens"),
    ("search.max_matches", "when a search bar opens"),
    (
        "notifications.enabled",
        "each notification; the local event bus is configured at each reload",
    ),
    ("notifications.when", "each notification"),
    ("notifications.osc", "each notification"),
    ("notifications.bell", "each bell"),
    (
        "notifications.command_finished_seconds",
        "each finished command",
    ),
    ("links.detect_urls", "each pointer move"),
    ("links.modifier", "each pointer move and click"),
    ("links.confirm", "each link opened"),
    (
        "instance.open",
        "each open request, from the configuration in force",
    ),
    ("parking.preview", "the tray's height, at each frame"),
    ("parking.preview_rows", "the tray's height, at each frame"),
    ("parking.notify", "each parked task's end"),
    ("parking.ctrl_z", "each Ctrl+Z"),
    ("jobs.notify", "each job report"),
    (
        "restore.after_crash",
        "the shells, at start; their reload hooks take the new policy",
    ),
    (
        "restore.after_quit",
        "the shells, at quit; their reload hooks take the new policy",
    ),
    ("restore.placement", "the shells, when a window is placed"),
    (
        "restore.max_windows",
        "the shells, when windows are restored",
    ),
    (
        "restore.persist_scrollback",
        "the shells' reload hooks and each save",
    ),
    (
        "layouts.offer_project",
        "the shells, at each folder reported; their reload hooks",
    ),
    ("overview.expand", "when the overview opens"),
    ("overview.enter", "when the overview opens"),
    ("session.reattach_banner", "each reattach"),
    ("sessions.on_close", "each close"),
    ("sessions.on_idle_close", "each close"),
    (
        "sessiond.host_label",
        "the local event bus, configured at each reload",
    ),
    (
        "sessiond.host_tags",
        "the local event bus, configured at each reload",
    ),
    (
        "sessiond.limits.event_rate",
        "the local event bus, configured at each reload",
    ),
    (
        "sessiond.start_at_login",
        "the settings window, when it saves the setting",
    ),
    (
        "notify.long_command",
        "the local event bus, configured at each reload",
    ),
    (
        "notify.default_rules",
        "each trigger shown inline; the local event bus at each reload",
    ),
    (
        "notify.log_text",
        "the local event bus, configured at each reload",
    ),
    (
        "notify.rule",
        "the local event bus, configured at each reload",
    ),
    (
        "notify.channel",
        "the local event bus, configured at each reload",
    ),
    (
        "notify.trigger",
        "each wake (the output taps); the local event bus at each reload",
    ),
];

/// Whether the window applies `path` itself: the settings table's reader
/// says so (the window alone, or the window and the session daemon). A
/// setting of the daemon alone, of the terminal client or of a connection
/// is not the window's to apply.
fn read_by_the_window(path: &str) -> bool {
    crabitty_config::setting(path).is_some_and(|s| s.reader.in_window())
}

fn live(path: &str) -> bool {
    SETTINGS
        .iter()
        .any(|s| s.path == path && s.scope == ApplyScope::Live)
}

// ---------------------------------------------------------------- tests

// Broken, this shows a setting that claims to apply at once, that the
// window reads, and that nobody made sure reaches an open window (in
// neither list), or one listed twice.
#[test]
fn every_live_setting_the_window_reads_is_listed_once() {
    let mut wrong = Vec::new();
    for s in SETTINGS {
        if s.scope != ApplyScope::Live || !read_by_the_window(s.path) {
            continue;
        }
        let n = CACHED_PROBES.iter().filter(|(k, _)| *k == s.path).count()
            + READ_ON_USE.iter().filter(|(k, _)| *k == s.path).count();
        if n != 1 {
            wrong.push(format!("{} is listed {n} times", s.path));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// Broken, this shows a list naming a setting that is gone, that no longer
// applies at once, or that the window does not read: the list would hide
// a missing one.
#[test]
fn every_listed_setting_is_a_live_setting_the_window_reads() {
    let listed = CACHED_PROBES
        .iter()
        .map(|(k, _)| *k)
        .chain(READ_ON_USE.iter().map(|(k, _)| *k));
    let wrong: Vec<&str> = listed
        .filter(|k| !live(k) || !read_by_the_window(k))
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}

// Broken, this names each setting the window keeps in a derived form
// that a reload leaves as it was (the cursor shape was one).
#[test]
fn every_cached_setting_is_applied_again_by_a_reload() {
    let failed: Vec<String> = CACHED_PROBES
        .iter()
        .filter_map(|(k, probe)| probe().err().map(|e| format!("{k}: {e}")))
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

// Broken, this shows the fault the setting had: a changed `cursor.shape`
// reaching an open window only with a colour or window change, or a new
// window.
#[test]
fn a_changed_cursor_shape_reaches_an_open_window() {
    let mut w = window_with(base(), None);
    let mut host = Rec::default();
    let _ = w.capture_single(Instant::now());
    assert_eq!(
        w.renderer().view_cursor_shape(ViewKey::PRIMARY),
        DrawnShape::Block
    );
    reload(&mut w, &mut host, |c| c.cursor.shape = CursorShape::Bar);
    assert_eq!(w.renderer().options().cursor_shape, DrawnShape::Bar);
    let _ = w.capture_single(Instant::now());
    assert_eq!(
        w.renderer().view_cursor_shape(ViewKey::PRIMARY),
        DrawnShape::Bar
    );
    reload(&mut w, &mut host, |c| {
        c.cursor.shape = CursorShape::Underline
    });
    assert_eq!(w.renderer().options().cursor_shape, DrawnShape::Underline);
}

// Broken, this shows a pane whose profile names a cursor shape drawn with
// the window's shape, a profile's changed shape kept until a new window,
// or the shape kept after the profile no longer names one.
#[test]
fn a_profile_names_the_cursor_its_panes_draw() {
    let config = with_profile(
        "thin",
        Profile {
            cursor_shape: Some(CursorShape::Bar),
            ..Profile::default()
        },
    );
    let mut plain = window_with(config.clone(), None);
    let mut w = window_with(config, Some("thin"));
    let mut host = Rec::default();
    let now = Instant::now();
    // The window's own shape stays the file's; the pane draws its own.
    assert_eq!(w.renderer().options().cursor_shape, DrawnShape::Block);
    let _ = w.capture_single(now);
    assert_eq!(
        w.renderer().view_cursor_shape(ViewKey::PRIMARY),
        DrawnShape::Bar
    );
    let _ = plain.capture_single(now);
    assert_eq!(
        plain.renderer().view_cursor_shape(ViewKey::PRIMARY),
        DrawnShape::Block
    );
    reload(&mut w, &mut host, |c| {
        c.profile.get_mut("thin").expect("the profile").cursor_shape = Some(CursorShape::Underline);
    });
    let _ = w.capture_single(now);
    assert_eq!(
        w.renderer().view_cursor_shape(ViewKey::PRIMARY),
        DrawnShape::Underline
    );
    reload(&mut w, &mut host, |c| {
        c.profile.get_mut("thin").expect("the profile").cursor_shape = None;
    });
    let _ = w.capture_single(now);
    assert_eq!(
        w.renderer().view_cursor_shape(ViewKey::PRIMARY),
        DrawnShape::Block
    );
}

// Broken, this shows a window whose first pane runs a profile drawn with
// the global font and opacity, a reload dropping the profile's look (or
// keeping it after the profile changed), or an opacity step saved where
// the window does not take it from.
#[test]
fn a_profile_window_takes_its_font_and_opacity_and_keeps_them_on_reload() {
    let config = with_profile(
        "big",
        Profile {
            font_family: Some(vec!["TestMono".into(), "Second".into()]),
            font_size: Some(20.0),
            opacity: Some(0.8),
            ..Profile::default()
        },
    );
    let plain = window_with(config.clone(), None);
    let mut w = window_with(config, Some("big"));
    let mut host = Rec::default();
    assert_eq!(w.window_profile(), Some("big"));
    assert_eq!(w.config().font.size, 20.0);
    assert_eq!(w.config().font.family, ["TestMono", "Second"]);
    assert_eq!(w.file_config().font.size, 12.0);
    assert_eq!(w.renderer().options().opacity, 0.8);
    assert_eq!(plain.renderer().options().opacity, 1.0);
    assert!(
        w.renderer().metrics().cell_height > plain.renderer().metrics().cell_height,
        "the profile's size is drawn"
    );
    // What the profile sets wins over the files' keys...
    reload(&mut w, &mut host, |c| {
        c.font.size = 13.0;
        c.window.opacity = 0.9;
    });
    assert_eq!(w.file_config().font.size, 13.0);
    assert_eq!(w.config().font.size, 20.0);
    assert_eq!(w.renderer().options().opacity, 0.8);
    // ...and a change of the profile shows at once.
    let cell = w.renderer().metrics().cell_height;
    reload(&mut w, &mut host, |c| {
        let p = c.profile.get_mut("big").expect("the profile");
        p.font_size = Some(30.0);
        p.opacity = Some(0.6);
    });
    assert_eq!(w.config().font.size, 30.0);
    assert_eq!(w.renderer().options().opacity, 0.6);
    assert!(w.renderer().metrics().cell_height > cell);
    // An opacity step saves what the window takes its opacity from.
    assert_eq!(w.opacity_edit(0.5).path, ["profile", "big", "opacity"]);
    assert_eq!(plain.opacity_edit(0.5).path, ["window", "opacity"]);
    // A tab leaving the window takes the files' configuration along.
    assert_eq!(w.file_config().font.size, 13.0);
    // The profile gone from the files: their look.
    reload(&mut w, &mut host, |c| {
        c.profile.remove("big");
    });
    assert_eq!(w.config().font.size, 13.0);
    assert_eq!(w.renderer().options().opacity, 0.9);
    assert_eq!(w.opacity_edit(0.5).path, ["window", "opacity"]);
}

// Broken, this shows the settings window told the wrong things about the
// window it was opened from: a cursor a program chose not seen (the row
// would look as if it worked), glass or a session misreported.
#[test]
fn the_settings_window_learns_what_the_window_knows() {
    let mut w = window_with(base(), None);
    let f = w.settings_facts();
    assert!(!f.session && !f.cursor_chosen_by_program && !f.glass_shown && !f.backdrop_shown);
    // DECSCUSR 5: a blinking bar the program chose.
    w.pane().lock().advance(b"\x1b[5 q");
    assert!(w.settings_facts().cursor_chosen_by_program);
    // DECSCUSR 0 gives the choice back.
    w.pane().lock().advance(b"\x1b[0 q");
    assert!(!w.settings_facts().cursor_chosen_by_program);
    let mut host = Rec::default();
    w.set_glass(&mut host, true);
    assert!(w.settings_facts().glass_shown);
    w.set_transparent_strip(&mut host, true);
    assert!(w.settings_facts().backdrop_shown);
}
