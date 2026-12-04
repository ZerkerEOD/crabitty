//! The look of our GTK windows (`window_style.rs`): the settings window,
//! plugin panels, the consent dialogs, About and the menus.
//!
//! - the style sheet is not installed until the first of these windows
//!   opens;
//! - every such window carries the class the sheet is scoped under, and
//!   the context menu its own;
//! - a live change of `window.style` reaches an open settings window: its
//!   background is see-through under glass and opaque again when solid;
//! - with `SMOKE_SHOT_DIR`, every window is saved as a PNG for a dark and
//!   a light bundled theme, solid and glass, and once for the light theme
//!   under GTK's dark style (nothing of the toolkit's own colours may
//!   show through).
//!
//! Every step prints a `smoke <key> <value>` line for `tests/smoke.rs`.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use crabitty_config::ActionRef;
use crabitty_config::model::ThemeSetting;
use crabitty_core::action::ActionError;
use crabitty_core::apply;
use crabitty_core::input::{Modifiers, MouseButton};
use crabitty_core::plugins::{
    BridgeError, BridgeStart, Contributions, CoreEvent, FieldKind, FormField, Invocation,
    PanelContent, PanelModel, PanelRow, PluginBridge, PluginRequest, PluginState, PluginSummary,
    Tone, UiEvent,
};
use crabitty_core::{InputEvent, MouseInput, MouseInputKind};
use crabitty_plugin_api::{Capability, Manifest, PluginId, TrustLevel};
use crabitty_plugin_package::grants::{Grant, GrantHow};
use crabitty_plugin_ui::{InstallConsent, MemoryAdmin};
use gtk4::gdk;
use gtk4::prelude::*;

use super::super::window::Shell;
use super::super::window_style::{self, WindowColors};
use super::super::{plugin_dialogs, settings_ui};
use super::{Lines, Plan, grid, patient, say, sleep, tool, wait, x11_window};

const HOSTS: &str = "dev.example.hosts";
const AUDIT: &str = "dev.example.audit";

/// A bridge that only lists two plugins.
#[derive(Clone, Default)]
struct Quiet(Arc<Mutex<Contributions>>);

impl PluginBridge for Quiet {
    fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
        Ok(())
    }
    fn contributions(&self) -> Arc<Contributions> {
        Arc::new(self.0.lock().map(|c| c.clone()).unwrap_or_default())
    }
    fn run_action(&mut self, _: &ActionRef, _: Invocation) -> Result<(), ActionError> {
        Ok(())
    }
    fn ui_event(&mut self, _: &str, _: UiEvent) {}
    fn core_event(&mut self, _: CoreEvent) {}
    fn grants_changed(&mut self) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        Vec::new()
    }
    fn shutdown(&mut self) {}
}

fn summary(id: &str, name: &str, untrusted: bool) -> PluginSummary {
    PluginSummary {
        id: id.into(),
        name: name.into(),
        version: "1.0.0".into(),
        trust: if untrusted { "unsigned" } else { "bundled" },
        untrusted,
        state: PluginState::Active,
        high_risk_active: false,
        high_risk_capability: None,
    }
}

fn row(
    id: &str,
    title: &str,
    group: &str,
    detail: Option<&str>,
    badges: &[&str],
    tone: Tone,
) -> PanelRow {
    PanelRow {
        id: id.into(),
        title: title.into(),
        detail: detail.map(Into::into),
        group: Some(group.into()),
        badges: badges.iter().map(|b| (*b).to_owned()).collect(),
        tone,
    }
}

/// A list panel like a host manager's: groups, details, badges of every
/// tone, row actions and a button row.
fn hosts_list() -> PanelModel {
    PanelModel {
        plugin: HOSTS.into(),
        panel: "hosts".into(),
        title: "Hosts".into(),
        window: None,
        content: PanelContent::List {
            rows: vec![
                row(
                    "web-1",
                    "web-1",
                    "Production",
                    Some("10.0.0.11, last used today 13:12"),
                    &["prod"],
                    Tone::Warning,
                ),
                row(
                    "db-1",
                    "db-1",
                    "Production",
                    Some("10.0.0.21, the server refused the key"),
                    &["prod", "blocked"],
                    Tone::Error,
                ),
                row(
                    "build-1",
                    "build-1",
                    "Lab",
                    Some("10.0.4.2, signed in 20 Nov 09:40"),
                    &["new"],
                    Tone::Accent,
                ),
                row("lab-1", "lab-1", "Lab", None, &[], Tone::Normal),
                row(
                    "pi",
                    "raspberry pi",
                    "Home",
                    Some("192.168.1.5"),
                    &["arm"],
                    Tone::Normal,
                ),
            ],
            row_actions: vec![
                ("connect".into(), "Connect".into(), Tone::Accent),
                ("edit".into(), "Edit".into(), Tone::Normal),
                ("remove".into(), "Remove".into(), Tone::Error),
            ],
        },
        buttons: vec![
            ("add".into(), "Add host".into(), Tone::Accent),
            ("refresh".into(), "Refresh".into(), Tone::Normal),
        ],
    }
}

fn field(id: &str, label: &str, kind: FieldKind, value: &str, help: Option<&str>) -> FormField {
    FormField {
        id: id.into(),
        label: label.into(),
        help: help.map(Into::into),
        kind,
        value: value.into(),
        error: None,
    }
}

/// A form panel with every kind of field, one of them refused.
fn host_form() -> PanelModel {
    let mut port = field("port", "Port", FieldKind::Integer(1, 65535), "22", None);
    port.error = Some("Port 22 is already used by another host".into());
    PanelModel {
        plugin: HOSTS.into(),
        panel: "add".into(),
        title: "Add host".into(),
        window: None,
        content: PanelContent::Form(vec![
            field(
                "alias",
                "Alias",
                FieldKind::Text(false),
                "web-2",
                Some("The name you type after ssh"),
            ),
            field("pass", "Key passphrase", FieldKind::Text(true), "", None),
            port,
            field(
                "env",
                "Environment",
                FieldKind::Choice(vec![
                    ("prod".into(), "Production".into()),
                    ("lab".into(), "Lab".into()),
                ]),
                "lab",
                None,
            ),
            field(
                "agent",
                "Use the SSH agent",
                FieldKind::Toggle,
                "true",
                None,
            ),
            field(
                "notes",
                "Notes",
                FieldKind::Multiline,
                "Second web server",
                None,
            ),
        ]),
        buttons: vec![
            ("save".into(), "Save".into(), Tone::Accent),
            ("cancel".into(), "Cancel".into(), Tone::Normal),
        ],
    }
}

fn manifest() -> Option<Manifest> {
    let text = "manifest = 1\nid = \"dev.example.hosts\"\nname = \"Hosts\"\nversion = \"1.2.0\"\n\
                api = \"1.0\"\nkind = \"component\"\npublisher = \"Example Corp\"\n\
                description = \"Lists your SSH hosts.\"\n\
                capabilities = [\"ui.status\", \"ui.panel\", \"scrollback.read\", \
                \"net:https://api.example.com/*\", \"clipboard.read\", \"pty.write:any\"]\n\
                [entry]\ncomponent = \"x.wasm\"\n";
    Manifest::parse(text.as_bytes()).ok()
}

/// A widget rendered by its window's GSK renderer.
fn texture(w: &gtk4::Widget) -> Option<gdk::Texture> {
    let paintable = gtk4::WidgetPaintable::new(Some(w));
    let snapshot = gtk4::Snapshot::new();
    paintable.snapshot(&snapshot, f64::from(w.width()), f64::from(w.height()));
    let node = snapshot.to_node()?;
    let renderer = w.native().and_then(|n| n.renderer())?;
    Some(renderer.render_texture(&node, None))
}

/// The alpha of a window's background as rendered: its bottom right
/// corner, where nothing else is drawn.
fn corner_alpha(w: &gtk4::Window) -> Option<u8> {
    let t = texture(w.upcast_ref())?;
    let (tw, th) = (t.width() as usize, t.height() as usize);
    if tw < 8 || th < 8 {
        return None;
    }
    let stride = tw * 4;
    let mut data = vec![0u8; stride * th];
    t.download(&mut data, stride);
    data.get((th - 4) * stride + (tw - 4) * 4 + 3).copied()
}

async fn shot(w: &impl IsA<gtk4::Widget>, plan: &Plan, lines: &Lines, name: &str) {
    let Some(dir) = &plan.shots else { return };
    let mut t = None;
    for _ in 0..10 {
        t = texture(w.as_ref());
        if t.is_some() {
            break;
        }
        sleep(200).await;
    }
    match t {
        Some(t) => {
            let path = dir.join(format!("{name}.png"));
            match t.save_to_png(&path) {
                Ok(()) => say(lines, "shot", path.display()),
                Err(e) => say(lines, "shot_error", format!("{name}: {e}")),
            }
        }
        None => say(lines, "shot_error", format!("{name}: no texture")),
    }
}

/// GTK's dark style: `gtk-interface-color-scheme` where it exists, else
/// `gtk-application-prefer-dark-theme`.
fn dark(settings: &gtk4::Settings, on: bool) {
    let name = "gtk-interface-color-scheme";
    if let Some(pspec) = settings.find_property(name) {
        let value = gtk4::glib::EnumClass::with_type(pspec.value_type())
            .and_then(|c| c.to_value_by_nick(if on { "dark" } else { "default" }));
        if let Some(v) = value {
            settings.set_property_from_value(name, &v);
        }
    } else {
        settings.set_gtk_application_prefer_dark_theme(on);
    }
}

/// Every descendant of `w` (and `w`) with the CSS node name `name`.
fn nodes(w: &gtk4::Widget, name: &str, out: &mut Vec<gtk4::Widget>) {
    if w.css_name() == name {
        out.push(w.clone());
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        nodes(&c, name, out);
        child = c.next_sibling();
    }
}

/// Marks the second `name` node below `w` as under the pointer (there is
/// no pointer to move in every test display).
fn hover_second(w: &gtk4::Widget, name: &str) {
    let mut found = Vec::new();
    nodes(w, name, &mut found);
    if let Some(item) = found.get(1).or(found.first()) {
        item.set_state_flags(gtk4::StateFlags::PRELIGHT, false);
    }
}

const BASE: &str = "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n";

fn config_text(theme: &str, glass: bool) -> String {
    let style = if glass { "glass" } else { "solid" };
    format!("theme = \"{theme}\"\n{BASE}\n[window]\nstyle = \"{style}\"\n")
}

/// Rewrites the config (hot reload) and waits until the terminal and the
/// installed style sheet, when there is one, follow.
async fn set_look(shell: &Rc<Shell>, plan: &Plan, theme: &str, glass: bool) -> bool {
    let Some(path) = &plan.config else {
        return false;
    };
    let Ok(colors) = crabitty_config::theme_colors(None, &ThemeSetting::Name(theme.into())) else {
        return false;
    };
    let _ = std::fs::write(path, config_text(theme, glass));
    let seen = wait(patient(5), || {
        shell
            .with_term(|t, _| {
                let c = t.config();
                c.colors == colors && apply::window_look(&c.window).glass == glass
            })
            .unwrap_or(false)
    })
    .await;
    let look = shell
        .with_term(|t, _| apply::window_look(&t.config().window))
        .unwrap_or_else(|| apply::window_look(&Default::default()));
    let want = WindowColors::from_theme(&colors, look);
    let styled = wait(patient(3), || {
        window_style::installed().is_none_or(|c| c == want)
    })
    .await;
    // The windows redraw.
    sleep(400).await;
    seen && styled
}

fn menu_visible(shell: &Rc<Shell>) -> bool {
    shell
        .popover
        .borrow()
        .as_ref()
        .is_some_and(|p| p.is_visible())
}

/// A right click in the middle of the focused pane.
fn right_click(shell: &Rc<Shell>) {
    let at = shell
        .with_term(|t, _| {
            t.layout().rect_of(t.focused_pane()).map(|r| {
                (
                    f64::from(r[0]) + f64::from(r[2]) / 2.0,
                    f64::from(r[1]) + f64::from(r[3]) / 2.0,
                )
            })
        })
        .flatten()
        .unwrap_or((100.0, 100.0));
    let b = MouseButton::Right;
    for kind in [MouseInputKind::Press(b), MouseInputKind::Release(b)] {
        shell.input(InputEvent::Mouse(MouseInput {
            kind,
            x: at.0,
            y: at.1,
            mods: Modifiers::NONE,
            clicks: 1,
        }));
    }
}

/// The popover of a drop-down.
fn popover_of(dropdown: &gtk4::Widget) -> Option<gtk4::Popover> {
    let mut child = dropdown.first_child();
    while let Some(c) = child {
        if let Ok(p) = c.clone().downcast::<gtk4::Popover>() {
            return Some(p);
        }
        child = c.next_sibling();
    }
    None
}

pub(crate) async fn scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, config_text("crab-crimson", false));
    }
    let x11 = if plan.wayland {
        None
    } else {
        x11_window(&shell).await
    };
    if let Some(id) = &x11 {
        let _ = tool("xdotool", &["windowfocus", "--sync", id]).await;
    }
    let prompt = wait(patient(10), || {
        grid(&shell)
            .iter()
            .any(|r| r.ends_with('$') || r.ends_with('#'))
    })
    .await;
    say(&lines, "prompt", prompt);
    let Some(app) = shell.app() else {
        say(&lines, "error", "no app");
        return;
    };
    let ready = set_look(&shell, &plan, "crab-crimson", false).await;
    // Frames were drawn and the config was reloaded: no style sheet yet.
    say(
        &lines,
        "style_before",
        format!(
            "ready={ready} installed={}",
            window_style::installed().is_some()
        ),
    );

    // ---- two plugins, one of them with grants
    let bridge = Quiet::default();
    if let Ok(mut c) = bridge.0.lock() {
        c.plugins = vec![
            summary(HOSTS, "Hosts", true),
            summary(AUDIT, "Audit Log", false),
        ];
        c.generation += 1;
    }
    app.instance
        .borrow()
        .process_state()
        .set_plugin_bridge(Box::new(bridge));
    let mut admin = MemoryAdmin::default();
    if let Ok(id) = PluginId::parse(HOSTS) {
        for (capability, how) in [
            (Capability::ScrollbackRead, GrantHow::Individual),
            (Capability::UiStatus, GrantHow::Install),
        ] {
            admin
                .grants
                .plugin
                .entry(id.clone())
                .or_default()
                .push(Grant {
                    capability,
                    how,
                    at: 1_794_821_400,
                });
        }
    }
    *app.plugin_admin.borrow_mut() = Box::new(admin);

    // ---- the first window of ours installs the sheet
    app.open_settings(&shell);
    wait(patient(5), || app.settings.borrow().is_some()).await;
    let settings = app.settings.borrow().as_ref().map(|s| s.window.clone());
    let Some(settings) = settings else {
        say(&lines, "error", "no settings window");
        return;
    };
    wait(patient(3), || settings.is_mapped()).await;
    sleep(300).await;
    say(
        &lines,
        "style_first",
        format!(
            "installed={} glass={}",
            window_style::installed().is_some(),
            window_style::installed().is_some_and(|c| c.glass)
        ),
    );

    // ---- a live change of window.style reaches the open window
    let to_glass = set_look(&shell, &plan, "crab-crimson", true).await;
    let glass = window_style::installed().is_some_and(|c| c.glass);
    let glass_alpha = corner_alpha(&settings);
    let to_solid = set_look(&shell, &plan, "crab-crimson", false).await;
    let solid = window_style::installed().is_some_and(|c| !c.glass);
    let solid_alpha = corner_alpha(&settings);
    say(
        &lines,
        "style_live",
        format!(
            "glass={} translucent={} solid={} opaque={}",
            to_glass && glass,
            glass_alpha.is_some_and(|a| a < 250),
            to_solid && solid,
            solid_alpha == Some(255)
        ),
    );
    say(
        &lines,
        "style_alpha",
        format!("glass={glass_alpha:?} solid={solid_alpha:?}"),
    );

    // ---- the other windows
    let list = app.show_plugin_panel(&hosts_list());
    list.window.set_size_request(600, 520);
    let form = app.show_plugin_panel(&host_form());
    wait(patient(3), || {
        list.window.is_mapped() && form.window.is_mapped()
    })
    .await;
    let _ = list.select_row("db-1");
    if let Ok(action) = ActionRef::parse("show_about") {
        shell.menu_chosen(action);
    }
    wait(patient(5), || app.about.borrow().is_some()).await;
    let about = app.about.borrow().clone();
    if let Some(a) = &about {
        wait(patient(3), || a.is_mapped()).await;
    }
    right_click(&shell);
    let menu_open = wait(patient(2), || menu_visible(&shell)).await;
    let menu = shell.popover.borrow().clone();
    let menu_class = menu
        .as_ref()
        .is_some_and(|p| p.has_css_class(window_style::MENU_CLASS));
    if let Some(p) = &menu {
        p.popdown();
    }
    let consent_model =
        manifest().map(|m| InstallConsent::new(&m, TrustLevel::Unsigned, true, None));
    let mut consent_class = false;
    if let Some(model) = &consent_model {
        let c = plugin_dialogs::install_consent(Some(&shell.window), model, Box::new(|_| {}));
        wait(patient(2), || c.window.is_mapped()).await;
        consent_class = c.window.has_css_class(window_style::WINDOW_CLASS);
        c.cancel.emit_clicked();
    }
    say(
        &lines,
        "style_classes",
        format!(
            "settings={} panel={} consent={consent_class} about={} menu={}",
            settings.has_css_class(window_style::WINDOW_CLASS),
            list.window.has_css_class(window_style::WINDOW_CLASS)
                && form.window.has_css_class(window_style::WINDOW_CLASS),
            about
                .as_ref()
                .is_some_and(|a| a.has_css_class(window_style::WINDOW_CLASS)),
            menu_open && menu_class
        ),
    );

    // ---- pictures: each theme, solid and glass
    if plan.shots.is_some() {
        let gtk = gtk4::Settings::default();
        for (theme, glass, gtk_dark) in [
            ("crab-crimson", false, false),
            ("crab-crimson", true, false),
            ("coral-reef", false, false),
            ("coral-reef", true, false),
            ("coral-reef", false, true),
        ] {
            if let Some(g) = &gtk {
                dark(g, gtk_dark);
            }
            let ok = set_look(&shell, &plan, theme, glass).await;
            let tag = format!(
                "{theme}_{}{}",
                if glass { "glass" } else { "solid" },
                if gtk_dark { "-gtkdark" } else { "" }
            );
            say(&lines, "look", format!("{tag} {ok}"));
            for page in ["appearance", "cursor", "window", "plugins"] {
                if let Some(s) = app.settings.borrow().as_ref() {
                    s.select_page(page);
                }
                sleep(400).await;
                shot(&settings, &plan, &lines, &format!("{tag}_settings_{page}")).await;
            }
            // An open drop-down on the Cursor page.
            if let Some(s) = app.settings.borrow().as_ref() {
                s.select_page("cursor");
            }
            sleep(300).await;
            let dropdown = app
                .settings
                .borrow()
                .as_ref()
                .and_then(|s| s.control("cursor.shape"))
                .and_then(|w| {
                    let mut found = Vec::new();
                    nodes(&w, "dropdown", &mut found);
                    found.into_iter().next()
                });
            if let Some(d) = &dropdown
                && let Some(p) = popover_of(d)
            {
                p.popup();
                wait(patient(2), || p.is_mapped()).await;
                sleep(300).await;
                hover_second(p.upcast_ref(), "row");
                sleep(200).await;
                shot(&p, &plan, &lines, &format!("{tag}_dropdown")).await;
                p.popdown();
                sleep(200).await;
            }
            // The search with nothing found.
            let search = settings_ui::find_named(settings.upcast_ref(), "settings-search")
                .and_then(|w| w.downcast::<gtk4::SearchEntry>().ok());
            if let Some(e) = &search {
                e.set_text("zzzz");
                sleep(500).await;
                shot(&settings, &plan, &lines, &format!("{tag}_settings_search")).await;
                e.set_text("");
                sleep(300).await;
            }
            shot(&list.window, &plan, &lines, &format!("{tag}_panel_list")).await;
            shot(&form.window, &plan, &lines, &format!("{tag}_panel_form")).await;
            if let Some(a) = &about {
                shot(a, &plan, &lines, &format!("{tag}_about")).await;
            }
            right_click(&shell);
            let open = wait(patient(2), || menu_visible(&shell)).await;
            let popover = shell.popover.borrow().clone();
            if let (true, Some(p)) = (open, popover) {
                sleep(300).await;
                hover_second(p.upcast_ref(), "modelbutton");
                sleep(200).await;
                shot(&p, &plan, &lines, &format!("{tag}_menu")).await;
                p.popdown();
                sleep(200).await;
            }
            if let Some(model) = &consent_model {
                let c =
                    plugin_dialogs::install_consent(Some(&shell.window), model, Box::new(|_| {}));
                wait(patient(2), || c.window.is_mapped()).await;
                if let Some(first) = c.checks.first() {
                    first.set_active(true);
                }
                // Past the delay that arms the accept button.
                sleep(900).await;
                shot(&c.window, &plan, &lines, &format!("{tag}_consent")).await;
                c.cancel.emit_clicked();
                sleep(200).await;
            }
            let question = crabitty_plugin_ui::FirstUse::new(
                "Hosts (unsigned plugin)",
                Some("unsigned".into()),
                &Capability::ClipboardRead,
            );
            let c = plugin_dialogs::first_use(Some(&shell.window), &question, Box::new(|_| {}));
            wait(patient(2), || c.window.is_mapped()).await;
            sleep(900).await;
            shot(&c.window, &plan, &lines, &format!("{tag}_first_use")).await;
            c.cancel.emit_clicked();
            sleep(200).await;
        }
        if let Some(g) = &gtk {
            dark(g, false);
        }
    }

    // ---- close everything and leave
    list.window.close();
    form.window.close();
    if let Some(a) = &about {
        a.close();
    }
    settings.close();
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, BASE);
    }
    sleep(300).await;
    say(&lines, "exiting", "");
    super::type_line(&shell, &plan, "exit").await;
}
