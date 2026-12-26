//! Phase 4 plugin UI smoke scenario (`docs/specs/plugins.md` 6.6, 7.2,
//! 9.5; work package UI), against a fake bridge installed in the
//! process's state, so it needs no plugin host:
//!
//! - status segments in the strip, a click running the segment's action;
//! - the high-risk indicator drawn in the strip (and floating when there
//!   is no strip), in a dark and a light bundled theme;
//! - text, list and form panels: attribution, events back through the
//!   bridge, filtering, row actions, form values, replacement, closing;
//! - a hostile panel model (huge lists, long and bidirectional text)
//!   bounded and shown quickly;
//! - the plugin file chooser named after the plugin, cancelled;
//! - the install consent dialog refusing early and plugin-sent input,
//!   and Enter cancelling;
//! - the settings window's Plugins page: badge, permissions (a bundled
//!   plugin's listed with no Revoke, a stored consent's Revoke), the id
//!   only in About, the enable switch writing `plugins.disabled` for the
//!   card and its part; a plugin's settings in its
//!   card (written to its table, the section staying open), no plugin
//!   entries in the page list, a search hit's "Show in Plugins", and a
//!   state change reaching the card in place;
//! - a plugin's palette prompt, attributed and answered.
//!
//! Every step prints a `smoke <key> <value>` line for `tests/smoke.rs`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::action::ActionError;
use crabitty_core::input::{Key, Modifiers, MouseButton, NamedKey};
use crabitty_core::plugin_ui::PluginPrompt;
use crabitty_core::plugins::{
    BridgeError, BridgeStart, Contributions, CoreEvent, FieldKind, FormField, Invocation,
    PanelContent, PanelModel, PanelRow, Permission, PermissionHow, PluginBridge, PluginDetail,
    PluginRequest, PluginSetting, PluginSettingKind, PluginSettingsPage, PluginState,
    PluginSummary, StartupBand, StatusSegment, Tone, UiEvent,
};
use crabitty_core::{InputEvent, MouseInput, MouseInputKind, TerminalWindow};
use crabitty_plugin_api::{Capability, Manifest, PluginId, TrustLevel};
use crabitty_plugin_package::grants::{Grant, GrantHow};
use crabitty_plugin_ui::{InstallConsent, MemoryAdmin};
use gtk4::gdk;
use gtk4::prelude::*;

use super::super::window::Shell;
use super::super::{plugin_dialogs, plugin_panel};
use super::{Lines, Plan, grid, key_event, patient, say, sleep, tool, wait, x11_window};

const HOSTS: &str = "dev.example.hosts";
const AUDIT: &str = "dev.example.audit";
/// The audit plugin's half in the session daemon: a part of
/// its card.
const AUDIT_PART: &str = "dev.example.audit-service";

/// A bridge that records what the UI sends it.
#[derive(Clone, Default)]
struct Fake {
    log: Arc<Mutex<Vec<String>>>,
    contributions: Arc<Mutex<Contributions>>,
}

impl Fake {
    fn log(&self) -> Vec<String> {
        self.log.lock().map(|l| l.clone()).unwrap_or_default()
    }

    fn has(&self, needle: &str) -> bool {
        self.log().iter().any(|l| l.contains(needle))
    }

    fn edit(&self, f: impl FnOnce(&mut Contributions)) {
        if let Ok(mut c) = self.contributions.lock() {
            f(&mut c);
            c.generation += 1;
        }
    }
}

impl PluginBridge for Fake {
    fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
        Ok(())
    }
    fn contributions(&self) -> Arc<Contributions> {
        Arc::new(
            self.contributions
                .lock()
                .map(|c| c.clone())
                .unwrap_or_default(),
        )
    }
    fn run_action(&mut self, action: &ActionRef, _: Invocation) -> Result<(), ActionError> {
        if let Ok(mut l) = self.log.lock() {
            l.push(format!("run {}", action.as_str()));
        }
        Ok(())
    }
    fn ui_event(&mut self, plugin: &str, event: UiEvent) {
        if let Ok(mut l) = self.log.lock() {
            l.push(format!("ui {plugin} {event:?}"));
        }
    }
    fn core_event(&mut self, _: CoreEvent) {}
    fn grants_changed(&mut self) {
        if let Ok(mut l) = self.log.lock() {
            l.push("grants_changed".into());
        }
    }
    fn set_enabled(&mut self, plugin: &str, enabled: bool) {
        if let Ok(mut l) = self.log.lock() {
            l.push(format!("enabled {plugin} {enabled}"));
        }
    }
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        Vec::new()
    }
    fn shutdown(&mut self) {}
}

fn summary(id: &str, name: &str, untrusted: bool, active: bool) -> PluginSummary {
    PluginSummary {
        id: id.into(),
        name: name.into(),
        version: "1.0.0".into(),
        trust: if untrusted { "unsigned" } else { "bundled" },
        untrusted,
        state: PluginState::Active,
        high_risk_active: active,
        high_risk_capability: None,
    }
}

/// What the host publishes beside a summary: where it runs, the card it
/// is a part of, its permissions.
fn detail(
    id: &str,
    part_of: Option<&str>,
    gui: bool,
    permissions: &[(&str, PermissionHow)],
) -> PluginDetail {
    PluginDetail {
        id: id.into(),
        part_of: part_of.map(str::to_owned),
        gui,
        daemon: !gui,
        starts: Vec::new(),
        at_startup: StartupBand::NotAtStartup,
        ran_this_session: false,
        startup_pending: false,
        permissions: permissions
            .iter()
            .map(|(c, how)| Permission {
                capability: (*c).into(),
                how: *how,
                revocable: matches!(how, PermissionHow::Stored { .. }),
            })
            .collect(),
        problems: Vec::new(),
    }
}

fn segment(
    plugin: &str,
    item: &str,
    text: &str,
    action: Option<&str>,
    tone: Tone,
) -> StatusSegment {
    StatusSegment {
        plugin: plugin.into(),
        item: item.into(),
        window: None,
        text: text.into(),
        tooltip: None,
        action: action.and_then(|a| ActionRef::parse(a).ok()),
        tone,
        right: true,
        priority: 0,
        icon: None,
        short: None,
    }
}

fn row(id: &str, title: &str, group: Option<&str>, detail: Option<&str>) -> PanelRow {
    PanelRow {
        id: id.into(),
        title: title.into(),
        detail: detail.map(Into::into),
        group: group.map(Into::into),
        badges: if group == Some("prod") {
            vec!["prod".into()]
        } else {
            Vec::new()
        },
        tone: if group == Some("prod") {
            Tone::Warning
        } else {
            Tone::Normal
        },
    }
}

fn panel(
    id: &str,
    title: &str,
    content: PanelContent,
    buttons: &[(&str, &str, Tone)],
) -> PanelModel {
    PanelModel {
        plugin: HOSTS.into(),
        panel: id.into(),
        title: title.into(),
        window: None,
        content,
        buttons: buttons
            .iter()
            .map(|(i, l, t)| ((*i).to_owned(), (*l).to_owned(), *t))
            .collect(),
    }
}

/// The panel background where nothing is drawn: the caption line's empty
/// right end, as rendered; `-` when not read back.
async fn panel_background(p: &plugin_panel::PanelWindow) -> String {
    let Some(want) = plugin_panel::style::installed() else {
        return "no-style".into();
    };
    let w: gtk4::Widget = p.window.clone().upcast();
    let Some(cap) = p.widget("panel-caption") else {
        return "-".into();
    };
    let Some(b) = cap.compute_bounds(&w) else {
        return "-".into();
    };
    let mut t = None;
    for _ in 0..10 {
        t = texture(&w);
        if t.is_some() {
            break;
        }
        sleep(200).await;
    }
    let Some(t) = t else {
        return "-".into();
    };
    let got = pixel(
        &t,
        &w,
        f64::from(b.x() + b.width() - 4.0),
        f64::from(b.y() + b.height() / 2.0),
    );
    let bg = want.bg;
    if near(got, [bg[0], bg[1], bg[2], 255]) {
        "theme".into()
    } else {
        format!("{got:?} want {bg:?}")
    }
}

/// About ten rows of every kind, for the screenshot and the row checks.
fn mixed_list() -> PanelModel {
    let r = |id: &str,
             title: &str,
             group: Option<&str>,
             detail: Option<&str>,
             badges: &[&str],
             tone| {
        PanelRow {
            badges: badges.iter().map(|b| (*b).to_owned()).collect(),
            tone,
            ..row(id, title, group, detail)
        }
    };
    let rows = vec![
        r(
            "1",
            "Signed in from a new device",
            Some("Today"),
            Some("13:12 from 192.168.1.20"),
            &["new"],
            Tone::Normal,
        ),
        r(
            "2",
            "Password changed",
            Some("Today"),
            Some("12:40"),
            &["account"],
            Tone::Accent,
        ),
        r(
            "3",
            "Sign-in failed twice",
            Some("Today"),
            Some("11:05 from 203.0.113.9"),
            &["security", "2 tries"],
            Tone::Warning,
        ),
        r(
            "4",
            "Server refused the key",
            Some("Today"),
            Some("10:58 on build-1"),
            &["ssh", "prod", "blocked", "urgent"],
            Tone::Error,
        ),
        r(
            "5",
            "Copied 1,204 files from the old home folder to the new disk while the backup was still running in the background",
            Some("Today"),
            Some(
                "Files that already existed on the new disk were kept in place and the copies were skipped. \
                 Folders you excluded in the settings were left out as well, and three files that could not be \
                 read were listed in the log with the reason for each",
            ),
            &[],
            Tone::Normal,
        ),
        r(
            "6",
            "Opened a shell on db-1",
            Some("20 Nov"),
            None,
            &["prod"],
            Tone::Warning,
        ),
        r(
            "7",
            "Closed the shell on db-1",
            Some("20 Nov"),
            Some("after 42 minutes"),
            &[],
            Tone::Normal,
        ),
        r(
            "8",
            "Plugin updated",
            Some("20 Nov"),
            Some("Version 1.2.0"),
            &["update"],
            Tone::Accent,
        ),
        r(
            "9",
            "Disk almost full",
            None,
            Some("2 GB left on /home"),
            &["disk"],
            Tone::Error,
        ),
        r("10", "Scheduled check ran", None, None, &[], Tone::Normal),
    ];
    panel(
        "log",
        "Hosts activity",
        PanelContent::List {
            rows,
            row_actions: Vec::new(),
        },
        &[],
    )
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

/// A widget rendered by its window's GSK renderer.
fn texture(w: &gtk4::Widget) -> Option<gdk::Texture> {
    let paintable = gtk4::WidgetPaintable::new(Some(w));
    let snapshot = gtk4::Snapshot::new();
    paintable.snapshot(&snapshot, f64::from(w.width()), f64::from(w.height()));
    let node = snapshot.to_node()?;
    let renderer = w.native().and_then(|n| n.renderer())?;
    Some(renderer.render_texture(&node, None))
}

/// RGB at a widget-logical point of a texture.
fn pixel(t: &gdk::Texture, w: &gtk4::Widget, x: f64, y: f64) -> [u8; 3] {
    let (tw, th) = (t.width() as usize, t.height() as usize);
    let stride = tw * 4;
    let mut data = vec![0u8; stride * th];
    t.download(&mut data, stride);
    let kx = tw as f64 / f64::from(w.width().max(1));
    let ky = th as f64 / f64::from(w.height().max(1));
    let px = ((x * kx) as usize).min(tw.saturating_sub(1));
    let py = ((y * ky) as usize).min(th.saturating_sub(1));
    let i = py * stride + px * 4;
    [data[i + 2], data[i + 1], data[i]]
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
                Ok(()) => say(lines, &format!("shot_{name}"), path.display()),
                Err(e) => say(lines, &format!("shot_{name}_error"), e),
            }
        }
        None => say(lines, &format!("shot_{name}_error"), "no texture"),
    }
}

fn near(a: [u8; 3], b: [u8; 4]) -> bool {
    a.iter()
        .zip(b)
        .all(|(x, y)| (i16::from(*x) - i16::from(y)).abs() <= 6)
}

/// Surface physical pixels to the area's logical pixels.
fn logical(shell: &Rc<Shell>, (x, y): (f64, f64)) -> (f64, f64) {
    let k = shell
        .with_term(|t, _| f64::from(t.geometry().surface.scale.0))
        .unwrap_or(1.0)
        .max(0.01);
    (x / k, y / k)
}

fn mid(r: [u32; 4]) -> (f64, f64) {
    (
        f64::from(r[0]) + f64::from(r[2]) / 2.0,
        f64::from(r[1]) + f64::from(r[3]) / 2.0,
    )
}

/// A left click at a surface point: XTEST on X11, the core's input on
/// Wayland (no input devices under headless cage).
async fn click(shell: &Rc<Shell>, x11: Option<&str>, at: (f64, f64)) {
    match x11 {
        Some(id) => {
            let (sx, sy) = shell
                .window
                .native()
                .map_or((0.0, 0.0), |n| n.surface_transform());
            let p = shell
                .area
                .compute_point(&shell.window, &gtk4::graphene::Point::new(0.0, 0.0))
                .map_or((0.0, 0.0), |p| (f64::from(p.x()), f64::from(p.y())));
            let (lx, ly) = logical(shell, at);
            let x = (sx + p.0 + lx).round().to_string();
            let y = (sy + p.1 + ly).round().to_string();
            let _ = tool("xdotool", &["mousemove", "--window", id, &x, &y]).await;
            sleep(80).await;
            let _ = tool("xdotool", &["click", "1"]).await;
        }
        None => {
            let b = MouseButton::Left;
            for kind in [
                MouseInputKind::Motion,
                MouseInputKind::Press(b),
                MouseInputKind::Release(b),
            ] {
                shell.input(InputEvent::Mouse(MouseInput {
                    kind,
                    x: at.0,
                    y: at.1,
                    mods: Modifiers::NONE,
                    clicks: 1,
                }));
            }
        }
    }
    sleep(200).await;
}

fn refresh(shell: &Rc<Shell>) {
    shell.with_term(|t, h| t.refresh_plugin_status(h, Instant::now()));
}

fn button(w: &plugin_panel::PanelWindow, name: &str) -> Option<gtk4::Button> {
    w.widget(name)
        .and_then(|b| b.downcast::<gtk4::Button>().ok())
}

const CONFIG: &str = "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n\n[tabs]\nshow = \"always\"\n";

fn manifest() -> Option<Manifest> {
    let text = "manifest = 1\nid = \"dev.example.hosts\"\nname = \"Hosts\"\nversion = \"1.2.0\"\n\
                api = \"1.0\"\nkind = \"component\"\npublisher = \"Example Corp\"\n\
                description = \"Lists your SSH hosts.\"\n\
                capabilities = [\"ui.status\", \"ui.panel\", \"scrollback.read\", \
                \"net:https://api.example.com/*\", \"clipboard.read\", \"pty.write:any\"]\n\
                [entry]\ncomponent = \"x.wasm\"\n";
    Manifest::parse(text.as_bytes()).ok()
}

pub(crate) async fn plugins_scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, format!("theme = \"crab-crimson\"\n{CONFIG}"));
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
    // The config written above is reloaded (theme, always-shown strip).
    wait(patient(5), || {
        shell
            .with_term(|t, _| t.strip_layout().height() > 0)
            .unwrap_or(false)
    })
    .await;

    // ---- the fake bridge and admin
    let fake = Fake::default();
    fake.edit(|c| {
        c.plugins = vec![
            summary(HOSTS, "Hosts", true, false),
            summary(AUDIT, "Audit Log", false, false),
            PluginSummary {
                state: PluginState::Unavailable("runs only in session daemons".into()),
                ..summary(AUDIT_PART, "Audit Log", false, false)
            },
        ];
        let stored = PermissionHow::Stored {
            at_ms: Some(1_794_821_400_000),
        };
        c.details = vec![
            detail(
                HOSTS,
                None,
                true,
                &[("scrollback.read", stored), ("ui.status", stored)],
            ),
            detail(
                AUDIT,
                None,
                true,
                &[
                    ("terminal.commands", PermissionHow::Bundled),
                    ("ui.status", PermissionHow::Bundled),
                ],
            ),
            detail(
                AUDIT_PART,
                Some(AUDIT),
                false,
                &[("terminal.commands", PermissionHow::Bundled)],
            ),
        ];
    });
    app.instance
        .borrow()
        .process_state()
        .set_plugin_bridge(Box::new(fake.clone()));
    let mut admin = MemoryAdmin::default();
    if let Ok(id) = PluginId::parse(HOSTS) {
        for (cap, how) in [
            (Capability::ScrollbackRead, GrantHow::Individual),
            (Capability::UiStatus, GrantHow::Install),
        ] {
            admin
                .grants
                .plugin
                .entry(id.clone())
                .or_default()
                .push(Grant {
                    capability: cap,
                    how,
                    at: 1_794_821_400,
                });
        }
    }
    admin.logs.insert(
        HOSTS.into(),
        vec![
            "activated".into(),
            "read 3 hosts\u{202E} from ~/.ssh/config".into(),
        ],
    );
    *app.plugin_admin.borrow_mut() = Box::new(admin);

    // ---- status segments and a click
    fake.edit(|c| {
        c.status = vec![
            segment(
                HOSTS,
                "count",
                "hosts: 3",
                Some("dev.example.hosts.list"),
                Tone::Accent,
            ),
            segment(AUDIT, "rec", "\u{202E}rec\x1b[31m", None, Tone::Warning),
        ];
    });
    refresh(&shell);
    // The window's own name is in the status area too (first, and never
    // hidden): the plugins' segments are the rest.
    let segments = |t: &TerminalWindow| {
        let name = t.window_name().to_owned();
        t.chrome_model()
            .status
            .into_iter()
            .filter(|s| s.text != name)
            .map(|s| s.text)
            .collect::<Vec<_>>()
    };
    let shown = wait(patient(3), || {
        shell
            .with_term(|t, _| segments(t).len() == 2)
            .unwrap_or(false)
    })
    .await;
    let texts = shell
        .with_term(|t, _| segments(t).join("|"))
        .unwrap_or_default();
    say(&lines, "status_shown", format!("{shown} {texts}"));
    // The segment with an action (the plugin id orders the two).
    let seg = shell
        .with_term(|t, _| {
            let model = t.chrome_model();
            t.strip_layout()
                .status
                .iter()
                .find(|(i, _)| *i > 0 && model.status[*i].clickable)
                .map(|(_, r)| *r)
        })
        .flatten();
    if let Some(r) = seg {
        click(&shell, x11.as_deref(), mid(r)).await;
    }
    let ran = wait(patient(3), || fake.has("run dev.example.hosts.list")).await;
    say(&lines, "status_click", ran);

    // A text that is too long for its place is drawn cut in the middle, and
    // the pointer over it still says all of it.
    const LONG: &str = "hosts-with-a-name-far-too-long-for-a-pill: 3";
    fake.edit(|c| c.status[0].text = LONG.into());
    refresh(&shell);
    let drawn = |t: &TerminalWindow| {
        let l = t.strip_layout();
        let model = t.chrome_model();
        let k = l
            .status
            .iter()
            .position(|(i, _)| model.status[*i].text == LONG)?;
        let [x, y, w, h] = l.status[k].1.map(f64::from);
        let tip = t.chrome_tooltip(t.chrome_hit(x + w / 2.0, y + h / 2.0));
        Some((l.status_labels[k].clone(), tip))
    };
    wait(patient(5), || {
        shell.with_term(|t, _| drawn(t).is_some()).unwrap_or(false)
    })
    .await;
    let cut = shell.with_term(|t, _| drawn(t)).flatten();
    say(
        &lines,
        "status_cut",
        match &cut {
            Some((label, tip)) => format!(
                "ellipsis={} start={} tail={} tooltip={}",
                label.contains('\u{2026}'),
                label.starts_with("ho"),
                label.ends_with(" 3"),
                tip.as_deref() == Some(LONG)
            ),
            None => "not shown".to_owned(),
        },
    );
    fake.edit(|c| c.status[0].text = "hosts: 3".into());
    refresh(&shell);
    wait(patient(5), || {
        shell
            .with_term(|t, _| segments(t).iter().any(|s| s == "hosts: 3"))
            .unwrap_or(false)
    })
    .await;

    // ---- the indicator, dark theme
    fake.edit(|c| {
        c.plugins[1].high_risk_active = true;
        c.plugins[1].high_risk_capability = Some("terminal.commands".into());
    });
    refresh(&shell);
    let ind = shell.with_term(|t, _| t.strip_layout().indicator).flatten();
    sleep(400).await;
    let red = ind.is_some_and(|r| {
        texture(shell.area.upcast_ref()).is_some_and(|t| {
            let (x, y) = logical(&shell, (f64::from(r[0]) + 3.0, f64::from(r[1]) + 3.0));
            near(
                pixel(&t, shell.area.upcast_ref(), x, y),
                crabitty_core::chrome::INDICATOR_BACKGROUND,
            )
        })
    });
    say(
        &lines,
        "indicator_strip",
        format!(
            "shown={} red={red} label={:?}",
            ind.is_some(),
            shell.with_term(|t, _| t.plugin_indicator().map(str::to_owned))
        ),
    );
    shot(&shell.area, &plan, &lines, "strip_dark").await;

    // ---- light theme: the segments follow it, the indicator does not
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, format!("theme = \"sand-dollar\"\n{CONFIG}"));
    }
    let light = wait(patient(5), || {
        shell
            .with_term(|t, _| t.config().colors.background.r > 0xe0)
            .unwrap_or(false)
    })
    .await;
    sleep(400).await;
    let ind = shell.with_term(|t, _| t.strip_layout().indicator).flatten();
    let red = ind.is_some_and(|r| {
        texture(shell.area.upcast_ref()).is_some_and(|t| {
            let (x, y) = logical(&shell, (f64::from(r[0]) + 3.0, f64::from(r[1]) + 3.0));
            near(
                pixel(&t, shell.area.upcast_ref(), x, y),
                crabitty_core::chrome::INDICATOR_BACKGROUND,
            )
        })
    });
    say(
        &lines,
        "indicator_light",
        format!("light={light} red={red}"),
    );
    shot(&shell.area, &plan, &lines, "strip_light").await;

    // ---- no strip: the indicator floats (system caption only; a drawn
    // caption always shows the strip)
    if shell.caption_mode() == crabitty_core::chrome::CaptionMode::System {
        if let Some(p) = &plan.config {
            let _ = std::fs::write(
                p,
                "theme = \"crab-crimson\"\n[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n[tabs]\nshow = \"never\"\n",
            );
        }
        let hidden = wait(patient(5), || {
            shell
                .with_term(|t, _| t.strip_layout().height() == 0)
                .unwrap_or(false)
        })
        .await;
        sleep(400).await;
        let red = texture(shell.area.upcast_ref()).is_some_and(|t| {
            let w = f64::from(shell.area.width());
            // 4 px margin, then the label's padding.
            near(
                pixel(&t, shell.area.upcast_ref(), w - 8.0, 8.0),
                crabitty_core::chrome::INDICATOR_BACKGROUND,
            )
        });
        say(
            &lines,
            "indicator_floating",
            format!("hidden={hidden} red={red}"),
        );
        shot(&shell.area, &plan, &lines, "indicator_floating").await;
        if let Some(p) = &plan.config {
            let _ = std::fs::write(p, format!("theme = \"crab-crimson\"\n{CONFIG}"));
        }
        wait(patient(5), || {
            shell
                .with_term(|t, _| t.strip_layout().height() > 0)
                .unwrap_or(false)
        })
        .await;
    } else {
        say(&lines, "indicator_floating", "skipped (drawn caption)");
    }
    fake.edit(|c| c.plugins[1].high_risk_active = false);
    refresh(&shell);
    let gone = shell
        .with_term(|t, _| t.plugin_indicator().is_none())
        .unwrap_or(false);
    say(&lines, "indicator_off", gone);

    // ---- a text panel, through the Host call
    let text = panel(
        "diff",
        "Changes to ~/.ssh/config",
        PanelContent::Text(
            "--- a\n+++ b\n@@ -1 +1 @@\n-Host old\n+Host new\n\tHostName 10.0.0.1".into(),
        ),
        &[
            ("apply", "Apply", Tone::Accent),
            ("discard", "Discard", Tone::Error),
        ],
    );
    shell.with_term(|_, host| host.show_plugin_panel(&text));
    let open = wait(patient(5), || {
        app.panels.borrow().get(HOSTS, "diff").is_some()
    })
    .await;
    let p = app.panels.borrow().get(HOSTS, "diff");
    if let Some(p) = &p {
        wait(patient(3), || p.window.is_mapped()).await;
        sleep(300).await;
        let (caption, warns) = p.caption();
        let background = panel_background(p).await;
        say(
            &lines,
            "panel_text",
            format!(
                "open={open} title={:?} who={:?} caption={caption:?} warns={warns}",
                p.title(),
                p.attribution_text()
            ),
        );
        say(
            &lines,
            "panel_style",
            format!("styled={} background={background}", p.styled()),
        );
        shot(&p.window, &plan, &lines, "panel_text").await;
        if let Some(b) = button(p, "button:apply") {
            b.emit_clicked();
        }
        let got = wait(patient(2), || {
            fake.has("Button { panel: \"diff\", button: \"apply\" }")
        })
        .await;
        say(&lines, "panel_button", got);
    } else {
        say(&lines, "panel_text", format!("open={open}"));
    }

    // ---- a list panel
    let list = panel(
        "hosts",
        "SSH hosts",
        PanelContent::List {
            rows: vec![
                row("web-1", "web-1", Some("prod"), Some("10.0.0.11")),
                row("lab-1", "lab-1", Some("lab"), None),
                row("db-1", "db-1", Some("prod"), Some("10.0.0.21")),
                row("pi", "raspberry pi", None, Some("192.168.1.5")),
            ],
            row_actions: vec![
                ("connect".into(), "Connect".into(), Tone::Accent),
                ("edit".into(), "Edit".into(), Tone::Normal),
            ],
        },
        &[("refresh", "Refresh", Tone::Normal)],
    );
    let p = app.show_plugin_panel(&list);
    wait(patient(3), || p.window.is_mapped()).await;
    sleep(300).await;
    let items = p.list_items().join(",");
    shot(&p.window, &plan, &lines, "panel_list").await;
    if let Some(s) = p
        .widget("panel-search")
        .and_then(|w| w.downcast::<gtk4::SearchEntry>().ok())
    {
        s.set_text("10.0");
        // The search entry reports after its own short delay.
        wait(patient(2), || p.list_items().len() == 3).await;
    }
    let filtered = p.list_items().join(",");
    // Badges are widgets of their own (db-1 has one).
    let pills = p
        .bound_rows()
        .into_iter()
        .find(|(t, _, _)| t == "db-1")
        .map(|(_, pills, _)| pills.join("|"))
        .unwrap_or_default();
    let pos = p.select_row("db-1");
    if let Some(b) = button(&p, "row-action:connect") {
        wait(patient(1), || b.is_sensitive()).await;
        b.emit_clicked();
    }
    if let Some(pos) = pos {
        p.activate(pos);
    }
    let action = wait(patient(2), || {
        fake.has("row: \"db-1\", action: \"connect\"") && fake.has("row: \"db-1\", action: \"\"")
    })
    .await;
    say(
        &lines,
        "panel_list",
        format!("items={items} filtered={filtered} row_events={action}"),
    );
    say(&lines, "panel_pills", pills);
    // A filter that matches nothing says so.
    let mut no_match = None;
    if let Some(s) = p
        .widget("panel-search")
        .and_then(|w| w.downcast::<gtk4::SearchEntry>().ok())
    {
        s.set_text("no such host");
        wait(patient(2), || {
            no_match = p.empty_text();
            no_match.is_some()
        })
        .await;
        s.set_text("");
        wait(patient(2), || p.empty_text().is_none()).await;
    }
    say(&lines, "panel_no_match", format!("{no_match:?}"));

    // ---- dark GTK appearance for the same panel
    if let Some(settings) = gtk4::Settings::default() {
        dark(&settings, true);
        sleep(400).await;
        shot(&p.window, &plan, &lines, "panel_list_dark").await;
        dark(&settings, false);
    }

    // ---- an empty list
    let nothing = panel(
        "nothing",
        "Hosts",
        PanelContent::List {
            rows: Vec::new(),
            row_actions: Vec::new(),
        },
        &[],
    );
    let p = app.show_plugin_panel(&nothing);
    wait(patient(3), || p.window.is_mapped()).await;
    say(
        &lines,
        "panel_empty",
        format!("{:?} title={:?}", p.empty_text(), p.title()),
    );
    p.window.close();

    // ---- a list of mixed rows: tones, badges, groups, long text
    let p = app.show_plugin_panel(&mixed_list());
    // Tall enough for every row in the screenshot.
    p.window.set_size_request(620, 760);
    wait(patient(3), || p.window.is_mapped()).await;
    sleep(400).await;
    let bound = p.bound_rows();
    let most = bound.iter().map(|(_, b, _)| b.len()).max().unwrap_or(0);
    let cut = bound
        .iter()
        .find(|(t, _, _)| t.starts_with("Copied 1,204 files"))
        .and_then(|(_, _, tip)| tip.clone());
    let groups: Vec<&str> = bound
        .iter()
        .filter_map(|(t, _, _)| t.strip_prefix('#'))
        .collect();
    say(
        &lines,
        "panel_mixed",
        format!(
            "styled={} most_badges={most} cut_tooltip={} groups={} rows={}",
            p.styled(),
            cut.is_some_and(|t| t.contains("kept in place") && t.contains('\n')),
            groups.join("|"),
            bound.len(),
        ),
    );
    shot(&p.window, &plan, &lines, "panel_list_mixed").await;
    p.window.close();

    // ---- a form panel
    let form = panel(
        "add",
        "Add host",
        PanelContent::Form(vec![
            field(
                "alias",
                "Alias",
                FieldKind::Text(false),
                "",
                Some("The name you type after ssh"),
            ),
            field("pass", "Key passphrase", FieldKind::Text(true), "", None),
            field("port", "Port", FieldKind::Integer(1, 65535), "22", None),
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
            field("notes", "Notes", FieldKind::Multiline, "", None),
        ]),
        &[("save", "Save", Tone::Accent)],
    );
    let p = app.show_plugin_panel(&form);
    wait(patient(3), || p.window.is_mapped()).await;
    sleep(300).await;
    if let Some(e) = p
        .widget("field:alias")
        .and_then(|w| w.downcast::<gtk4::Entry>().ok())
    {
        e.set_text("bastion");
    }
    if let Some(s) = p
        .widget("field:port")
        .and_then(|w| w.downcast::<gtk4::SpinButton>().ok())
    {
        s.set_value(2222.0);
    }
    shot(&p.window, &plan, &lines, "panel_form").await;
    if let Some(b) = button(&p, "button:save") {
        b.emit_clicked();
    }
    let submitted = wait(patient(2), || {
        fake.has("(\"alias\", \"bastion\"), (\"pass\", \"\"), (\"port\", \"2222\"), (\"env\", \"lab\"), (\"agent\", \"true\"), (\"notes\", \"\")")
    })
    .await;
    say(&lines, "panel_form", submitted);
    // Replacing keeps the window; the user closing it reports PanelClosed.
    let mut again = form.clone();
    again.title = "Add host (2)".into();
    let p2 = app.show_plugin_panel(&again);
    let same = p2.window == p.window;
    p2.window.close();
    let closed = wait(patient(2), || fake.has("PanelClosed(\"add\")")).await;
    let gone = app.panels.borrow().get(HOSTS, "add").is_none();
    say(
        &lines,
        "panel_replace_close",
        format!("same_window={same} closed_event={closed} gone={gone}"),
    );
    // The plugin closing a panel sends nothing back.
    let before = fake.log().len();
    shell.with_term(|_, host| host.close_plugin_panel(HOSTS, "diff"));
    sleep(100).await;
    say(
        &lines,
        "panel_plugin_close",
        format!(
            "gone={} quiet={}",
            app.panels.borrow().get(HOSTS, "diff").is_none(),
            fake.log().len() == before
        ),
    );

    // ---- a hostile list
    let rows: Vec<PanelRow> = (0..60_000)
        .map(|i| PanelRow {
            id: format!("r{i}"),
            title: format!("\u{202E}{}\x1b]8;;evil\x07", "W".repeat(5_000)),
            detail: Some("\u{2066}".repeat(10_000)),
            group: Some(format!("g{}", i % 3)),
            badges: vec!["b".repeat(100); 50],
            tone: Tone::Error,
        })
        .collect();
    let hostile = PanelModel {
        title: format!("Totally legit \u{202E}{}", "T".repeat(100_000)),
        ..panel(
            "hosts",
            "",
            PanelContent::List {
                rows,
                row_actions: Vec::new(),
            },
            &[],
        )
    };
    let start = Instant::now();
    let p = app.show_plugin_panel(&hostile);
    let built = start.elapsed();
    wait(patient(3), || p.window.is_mapped()).await;
    sleep(300).await;
    let responsive = {
        let t0 = Instant::now();
        sleep(50).await;
        t0.elapsed() < Duration::from_secs(2)
    };
    let items = p.list_items();
    let rows_shown = items.iter().filter(|i| !i.starts_with('#')).count();
    let title = p.title();
    let note = p
        .widget("panel-note")
        .and_then(|w| w.downcast::<gtk4::Label>().ok())
        .map(|l| l.text().to_string())
        .unwrap_or_default();
    say(
        &lines,
        "hostile_list",
        format!(
            "rows={rows_shown} title_len={} title_clean={} note={:?} ms={} responsive={responsive}",
            title.chars().count(),
            !title.contains('\u{202E}'),
            note,
            built.as_millis()
        ),
    );
    shot(&p.window, &plan, &lines, "panel_hostile").await;
    p.window.close();
    let hostile_text = panel(
        "diff",
        "x",
        PanelContent::Text("\u{202E}".to_owned() + &"y".repeat(3 << 20)),
        &[],
    );
    let start = Instant::now();
    let p = app.show_plugin_panel(&hostile_text);
    say(
        &lines,
        "hostile_text",
        format!("ms={}", start.elapsed().as_millis()),
    );
    wait(patient(3), || p.window.is_mapped()).await;
    p.window.close();

    // ---- the file chooser, named after the plugin, dismissed
    let before: Vec<gtk4::Window> = toplevels();
    let asked = shell
        .with_term(|_, host| host.choose_plugin_file(HOSTS, 41, false, "Import hosts"))
        .unwrap_or(false);
    let dialog = {
        let mut found = None;
        wait(patient(5), || {
            found = toplevels()
                .into_iter()
                .find(|w| !before.contains(w) && w.is_visible());
            found.is_some()
        })
        .await;
        found
    };
    let title = dialog
        .as_ref()
        .and_then(|d| d.title())
        .map(|t| t.to_string())
        .unwrap_or_default();
    if let Some(d) = &dialog {
        sleep(300).await;
        shot(d, &plan, &lines, "file_dialog").await;
        d.close();
    }
    let cancelled = wait(patient(3), || fake.has("Cancelled(41)")).await;
    say(
        &lines,
        "file_dialog",
        format!(
            "asked={asked} shown={} title={title:?} cancelled={cancelled}",
            dialog.is_some()
        ),
    );

    // ---- consent: early input and plugin-sent keys cannot accept it
    if let Some(m) = manifest() {
        let consent = InstallConsent::new(&m, TrustLevel::Unsigned, true, None);
        let answer: Rc<RefCell<Option<Option<Vec<String>>>>> = Rc::new(RefCell::new(None));
        let a2 = answer.clone();
        let c = plugin_dialogs::install_consent(
            Some(&shell.window),
            &consent,
            Box::new(move |r| {
                *a2.borrow_mut() = Some(r.map(|g| g.iter().map(|(c, _)| c.to_string()).collect()));
            }),
        );
        // A plugin with pty.write types Return and "y": its text goes to
        // the pane, as the core sends `SendText`, never to a window.
        shell.with_term(|t, _| t.pane().write(b"y\r".to_vec()));
        key_event(&shell, Key::Named(NamedKey::Enter), Modifiers::NONE, "\r");
        // Within the arming delay, a click or activation is refused.
        c.accept.emit_clicked();
        let early = c.accept.activate();
        sleep(150).await;
        let refused = !c.answered() && answer.borrow().is_none() && !c.accept.is_sensitive();
        let individual: Vec<String> = c
            .checks
            .iter()
            .map(|b| format!("{}", b.is_active()))
            .collect();
        sleep(300).await;
        shot(&c.window, &plan, &lines, "consent").await;
        let armed = wait(Duration::from_secs(3), || c.accept.is_sensitive()).await;
        if let Some(first) = c.checks.first() {
            first.set_active(true);
        }
        c.accept.emit_clicked();
        let granted = answer
            .borrow()
            .clone()
            .flatten()
            .map(|g| g.join(","))
            .unwrap_or_default();
        say(
            &lines,
            "consent",
            format!(
                "refused={refused} activate={early} unticked={} armed={armed} granted={granted}",
                individual.join(",")
            ),
        );
        // Enter (the default widget) cancels.
        let answer2: Rc<RefCell<Option<bool>>> = Rc::new(RefCell::new(None));
        let a3 = answer2.clone();
        let c2 = plugin_dialogs::install_consent(
            Some(&shell.window),
            &consent,
            Box::new(move |r| *a3.borrow_mut() = Some(r.is_some())),
        );
        wait(patient(2), || c2.window.is_mapped()).await;
        sleep(200).await;
        let default_cancel = c2.window.default_widget().as_ref() == Some(c2.cancel.upcast_ref());
        let focus_cancel =
            gtk4::prelude::GtkWindowExt::focus(&c2.window).as_ref() == Some(c2.cancel.upcast_ref());
        // X11: a real Return through XTEST into the focused dialog.
        // Wayland (no input devices under headless cage): not sent.
        let enter = if x11.is_some() {
            if let Ok(id) = tool("xdotool", &["search", "--name", &consent.title]).await
                && let Some(id) = id.lines().last()
            {
                let _ = tool("xdotool", &["windowfocus", "--sync", id]).await;
                let _ = tool("xdotool", &["key", "Return"]).await;
            }
            wait(patient(2), || answer2.borrow().is_some()).await;
            format!("{:?}", *answer2.borrow())
        } else {
            c2.window.close();
            "not sent".to_owned()
        };
        say(
            &lines,
            "consent_enter",
            format!("default=cancel:{default_cancel} focus=cancel:{focus_cancel} enter={enter}"),
        );
        if let Some(id) = &x11 {
            let _ = tool("xdotool", &["windowfocus", "--sync", id]).await;
        }
        // First use: Deny is the default; the answer is false.
        let q = crabitty_plugin_ui::FirstUse::new(
            "Hosts (unsigned plugin)",
            Some("unsigned".into()),
            &Capability::ClipboardRead,
        );
        let answer3: Rc<RefCell<Option<bool>>> = Rc::new(RefCell::new(None));
        let a4 = answer3.clone();
        let c3 = plugin_dialogs::first_use(
            Some(&shell.window),
            &q,
            Box::new(move |yes| *a4.borrow_mut() = Some(yes)),
        );
        wait(patient(2), || c3.window.is_mapped()).await;
        sleep(300).await;
        shot(&c3.window, &plan, &lines, "first_use").await;
        c3.cancel.emit_clicked();
        say(&lines, "first_use", format!("{:?}", *answer3.borrow()));
    } else {
        say(&lines, "consent", "no manifest");
    }

    // ---- the Plugins page
    // The audit plugin declares two settings.
    fake.edit(|c| {
        c.settings = vec![PluginSettingsPage {
            plugin: AUDIT.into(),
            name: "Audit Log".into(),
            settings: vec![
                PluginSetting {
                    key: "retention".into(),
                    title: "Keep records for".into(),
                    description: "Days.".into(),
                    kind: PluginSettingKind::Integer { min: 1, max: 365 },
                    default: "30".into(),
                },
                PluginSetting {
                    key: "redact".into(),
                    title: "Hide secrets".into(),
                    description: String::new(),
                    kind: PluginSettingKind::Bool,
                    default: "true".into(),
                },
            ],
        }];
    });
    app.open_settings(&shell);
    let opened = wait(patient(5), || app.settings.borrow().is_some()).await;
    let win = app.settings.borrow().as_ref().map(|s| s.window.clone());
    if let (true, Some(w)) = (opened, win) {
        wait(patient(3), || w.is_mapped()).await;
        if let Some(s) = app.settings.borrow().as_ref() {
            s.select_page("plugins");
        }
        sleep(400).await;
        let find = |name: &str| super::super::settings_ui::find_named(w.upcast_ref(), name);
        let listed = find(&format!("plugin:{HOSTS}")).is_some()
            && find(&format!("plugin:{AUDIT}")).is_some();
        let badge = find(&format!("plugin:{HOSTS}"))
            .and_then(|f| super::super::settings_ui::find_named(&f, "plugin-badge"))
            .is_some();
        shot(&w, &plan, &lines, "settings_plugins").await;
        plugin_settings(&app, &w, &plan, &lines, &fake).await;
        let (card_permissions, card_about) = card_sections(&w).await;
        // Revoke is in the card's Permissions section.
        if let Some(x) =
            find(&format!("permissions:{HOSTS}")).and_then(|x| x.downcast::<gtk4::Expander>().ok())
        {
            x.set_expanded(true);
        }
        sleep(200).await;
        let revoke = find(&format!("revoke:{HOSTS}:scrollback.read"))
            .and_then(|b| b.downcast::<gtk4::Button>().ok());
        if let Some(b) = &revoke {
            b.emit_clicked();
        }
        sleep(300).await;
        let revoked = app
            .plugin_admin
            .borrow()
            .grants(HOSTS)
            .iter()
            .all(|g| g.capability != Capability::ScrollbackRead);
        // The host is told the grants changed (it restarts the plugin).
        let reloaded = fake.has("grants_changed");
        if let Some(sw) =
            find(&format!("enable:{AUDIT}")).and_then(|s| s.downcast::<gtk4::Switch>().ok())
        {
            sw.set_active(false);
        }
        let written = wait(patient(3), || {
            plan.config
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .is_some_and(|t| t.contains("disabled") && t.contains(AUDIT))
        })
        .await;
        let told = fake.has(&format!("enabled {AUDIT} false"));
        // The card's switch covers its part: both ids written, both told.
        let both_written = plan
            .config
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| crabitty_config::parse_str(&t, crabitty_config::Layer::User).ok())
            .map(|l| l.config.plugins.disabled)
            .is_some_and(|d| d.iter().any(|x| x == AUDIT) && d.iter().any(|x| x == AUDIT_PART));
        let covers = both_written && told && fake.has(&format!("enabled {AUDIT_PART} false"));
        sleep(300).await;
        say(
            &lines,
            "plugins_page",
            format!(
                "listed={listed} badge={badge} revoke_button={} revoked={revoked} reloaded={reloaded} disabled_written={written} bridge_told={told}",
                revoke.is_some()
            ),
        );
        say(
            &lines,
            "plugins_card",
            format!(
                "card_permissions={card_permissions} card_about={card_about} \
                 card_switch_covers_parts={covers}"
            ),
        );
        w.close();
    } else {
        say(&lines, "plugins_page", "settings did not open");
    }

    // ---- a palette prompt
    let who = shell
        .with_term(|t, _| t.plugin_attribution(HOSTS))
        .unwrap_or_default();
    shell.with_term(|t, h| {
        t.open_plugin_prompt(
            h,
            PluginPrompt::text(HOSTS, 77, who.clone(), "Host alias:", "", false),
        );
    });
    // Typed at once: ignored (the arming delay).
    key_event(&shell, Key::Char('x'), Modifiers::NONE, "x");
    sleep(plugin_ui_delay()).await;
    for ch in "web".chars() {
        key_event(&shell, Key::Char(ch), Modifiers::NONE, &ch.to_string());
    }
    sleep(300).await;
    shot(&shell.area, &plan, &lines, "palette_prompt").await;
    key_event(&shell, Key::Named(NamedKey::Enter), Modifiers::NONE, "\r");
    let answered = wait(patient(2), || fake.has("Text(77, \"web\")")).await;
    say(
        &lines,
        "palette_prompt",
        format!("who={who:?} answered={answered}"),
    );

    // ---- done
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, CONFIG);
    }
    sleep(200).await;
    say(&lines, "exiting", "");
    super::type_line(&shell, &plan, "exit").await;
}

/// The texts of the labels under `w`, leaving out the subtree named
/// `skip`.
fn label_texts(w: &gtk4::Widget, skip: &str, out: &mut Vec<String>) {
    if w.widget_name() == skip {
        return;
    }
    if let Some(l) = w.downcast_ref::<gtk4::Label>() {
        out.push(l.text().to_string());
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        label_texts(&c, skip, out);
        child = c.next_sibling();
    }
}

/// The audit card's Permissions (a bundled plugin's, listed, with no
/// Revoke) and About (the only place its id is shown).
async fn card_sections(w: &gtk4::Window) -> (bool, bool) {
    use super::super::settings_ui::find_named;
    let find = |name: &str| find_named(w.upcast_ref(), name);
    let Some(card) = find(&format!("plugin:{AUDIT}")) else {
        return (false, false);
    };
    for key in ["permissions", "about"] {
        if let Some(x) = find_named(&card, &format!("{key}:{AUDIT}"))
            .and_then(|x| x.downcast::<gtk4::Expander>().ok())
        {
            x.set_expanded(true);
        }
    }
    sleep(200).await;
    let mut texts = Vec::new();
    label_texts(&card, "", &mut texts);
    let comes = format!("Comes with {}", crabitty_brand::PRODUCT_NAME);
    // The two halves both read commands: that permission is listed once,
    // beside the one only the window half holds.
    let commands = crabitty_plugin_ui::wording::describe(&Capability::TerminalCommands);
    let listed = texts.iter().filter(|t| **t == commands).count() == 1
        && texts.iter().filter(|t| **t == comes).count() == 2;
    let no_revoke = [AUDIT, AUDIT_PART].iter().all(|id| {
        ["terminal.commands", "ui.status"]
            .iter()
            .all(|code| find_named(&card, &format!("revoke:{id}:{code}")).is_none())
    });
    let mut outside = Vec::new();
    label_texts(&card, &format!("about:{AUDIT}"), &mut outside);
    let in_about = find_named(&card, &format!("plugin-id:{AUDIT}"))
        .and_then(|l| l.downcast::<gtk4::Label>().ok())
        .is_some_and(|l| l.text() == AUDIT)
        && find_named(&card, &format!("plugin-id:{AUDIT_PART}")).is_some();
    let only_there = !outside.iter().any(|t| t.contains("dev.example."));
    for key in ["permissions", "about"] {
        if let Some(x) = find_named(&card, &format!("{key}:{AUDIT}"))
            .and_then(|x| x.downcast::<gtk4::Expander>().ok())
        {
            x.set_expanded(false);
        }
    }
    (listed && no_revoke, in_about && only_there)
}

/// A plugin's settings on the Plugins page (shown there and nowhere else),
/// search with "Show in Plugins", and a state change reaching the card.
async fn plugin_settings(
    app: &Rc<super::super::app::App>,
    w: &gtk4::Window,
    plan: &Plan,
    lines: &Lines,
    fake: &Fake,
) {
    use super::super::settings_ui::find_named;
    const RETENTION: &str = "plugin.dev.example.audit.retention";
    let find = |name: &str| find_named(w.upcast_ref(), name);
    let page_ids = app
        .settings
        .borrow()
        .as_ref()
        .map(|s| s.page_ids())
        .unwrap_or_default();
    let no_pages = page_ids.iter().any(|p| p == "plugins")
        && !page_ids.iter().any(|p| p.starts_with("plugin:"));
    // Open the card's Settings, change a value through its control.
    let section =
        find(&format!("settings:{AUDIT}")).and_then(|x| x.downcast::<gtk4::Expander>().ok());
    let label = section
        .as_ref()
        .and_then(|x| x.label())
        .map(|l| l.to_string())
        .unwrap_or_default();
    if let Some(x) = &section {
        x.set_expanded(true);
    }
    sleep(200).await;
    let spin = app
        .settings
        .borrow()
        .as_ref()
        .and_then(|s| s.control(RETENTION))
        .and_then(|c| c.downcast::<gtk4::SpinButton>().ok());
    if let Some(b) = &spin {
        b.set_value(45.0);
    }
    let written = wait(patient(3), || {
        plan.config
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| crabitty_config::parse_str(&t, crabitty_config::Layer::User).ok())
            .and_then(|l| {
                l.config
                    .plugin
                    .get(AUDIT)
                    .and_then(|t| t.get("retention"))
                    .map(|v| v.to_toml())
            })
            == Some(crabitty_config::edit::Value::Integer(45))
    })
    .await;
    // The reload rebuilds the rows: the section stays open.
    sleep(600).await;
    let kept_open = find(&format!("settings:{AUDIT}"))
        .and_then(|x| x.downcast::<gtk4::Expander>().ok())
        .is_some_and(|x| x.is_expanded());
    say(
        lines,
        "plugins_settings_inline",
        format!(
            "no_plugin_pages={no_pages} label={label:?} control={} written={written} kept_open={kept_open}",
            spin.is_some()
        ),
    );
    // Close it again; a search finds the row by the plugin's name.
    if let Some(x) =
        find(&format!("settings:{AUDIT}")).and_then(|x| x.downcast::<gtk4::Expander>().ok())
    {
        x.set_expanded(false);
    }
    if let Some(e) = find("settings-search").and_then(|e| e.downcast::<gtk4::SearchEntry>().ok()) {
        e.set_text("Audit Log");
    }
    let hit = wait(patient(2), || {
        app.settings
            .borrow()
            .as_ref()
            .and_then(|s| s.row(RETENTION))
            .is_some()
    })
    .await;
    let row = app
        .settings
        .borrow()
        .as_ref()
        .and_then(|s| s.row(RETENTION));
    let caption = row
        .as_ref()
        .and_then(|r| find_named(r, "plugin-caption"))
        .and_then(|l| l.downcast::<gtk4::Label>().ok())
        .map(|l| l.text().to_string())
        .unwrap_or_default();
    let show = row
        .as_ref()
        .and_then(|r| find_named(r, "show-in-plugins"))
        .and_then(|b| b.downcast::<gtk4::Button>().ok());
    if let Some(b) = &show {
        b.emit_clicked();
    }
    let focused = |s: &super::super::settings_ui::Settings| {
        let Some(control) = s.control(RETENTION) else {
            return false;
        };
        gtk4::prelude::GtkWindowExt::focus(w)
            .is_some_and(|f| f == control || f.is_ancestor(&control))
    };
    let revealed = wait(patient(3), || {
        app.settings.borrow().as_ref().is_some_and(|s| {
            s.search_text().is_empty() && find("plugins-section").is_some() && focused(s)
        })
    })
    .await;
    let opened = find(&format!("settings:{AUDIT}"))
        .and_then(|x| x.downcast::<gtk4::Expander>().ok())
        .is_some_and(|x| x.is_expanded());
    say(
        lines,
        "plugins_settings_search",
        format!(
            "hit={hit} caption={caption:?} show={} revealed={revealed} opened={opened}",
            show.is_some()
        ),
    );
    // A state change from the host reaches the card without a rebuild.
    let card = find(&format!("plugin:{AUDIT}"));
    let why = "stopped after a timeout".to_owned();
    fake.edit(|c| c.plugins[1].state = PluginState::Failed(why.clone()));
    app.on_wake();
    sleep(200).await;
    let want = crabitty_core::plugin_ui::activity_text(
        &PluginSummary {
            state: PluginState::Failed(why),
            ..summary(AUDIT, "Audit Log", false, false)
        },
        &detail(AUDIT, None, true, &[]),
    );
    let state = card
        .as_ref()
        .and_then(|c| find_named(c, "plugin-state"))
        .and_then(|l| l.downcast::<gtk4::Label>().ok())
        .map(|l| l.text().to_string())
        .unwrap_or_default();
    let restart = card
        .as_ref()
        .and_then(|c| find_named(c, &format!("restart:{AUDIT}")))
        .is_some_and(|b| b.is_visible());
    let same_card = card.is_some() && find(&format!("plugin:{AUDIT}")) == card;
    fake.edit(|c| c.plugins[1].state = PluginState::Active);
    app.on_wake();
    sleep(200).await;
    let back = card
        .as_ref()
        .and_then(|c| find_named(c, &format!("restart:{AUDIT}")))
        .is_some_and(|b| !b.is_visible());
    say(
        lines,
        "plugins_follow_state",
        format!(
            "state={} restart={restart} same_card={same_card} back={back}",
            state == want
        ),
    );
}

/// GTK's dark style: `gtk-interface-color-scheme` where it exists (GTK
/// 4.20 deprecated the older switch with a warning), else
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

fn plugin_ui_delay() -> u64 {
    // PROMPT_ARM_DELAY plus a margin.
    600
}

fn toplevels() -> Vec<gtk4::Window> {
    let list = gtk4::Window::toplevels();
    (0..list.n_items())
        .filter_map(|i| list.item(i))
        .filter_map(|o| o.downcast::<gtk4::Window>().ok())
        .collect()
}
