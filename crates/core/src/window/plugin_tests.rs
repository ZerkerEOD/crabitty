//! Plugin UI in the window (plugins spec 6.6, 7.2): status segments and
//! their clicks, the indicator in and outside the strip, attributed
//! confirm and palette prompts, with a fake bridge.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use hermitty_config::{ActionRef, Config};
use hermitty_pty::ExitStatus;
use hermitty_render::{ChromeIcon, ChromeItem, Renderer, SurfaceSize};
use hermitty_text::{FontConfig, FontSystem, Hinting, Scale};
use hermitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

use super::TerminalWindow;
use crate::action::ActionError;
use crate::chrome::{CaptionMode, ChromeHit, INDICATOR_BACKGROUND};
use crate::plugin_ui::PluginPrompt;
use crate::plugins::{
    BridgeError, BridgeStart, Contributions, CoreEvent, Invocation, PluginBridge, PluginRequest,
    PluginState, PluginSummary, StatusSegment, Tone, UiEvent,
};
use crate::{
    ClipboardKind, ClipboardToken, ConfirmRequest, Host, InputEvent, KeyInput, MouseInput,
    MouseInputKind, Pane, PointerShape, PromptId, Waker,
};

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// Records what the window asks of its host.
#[derive(Default)]
struct Rec {
    confirms: Vec<(PromptId, ConfirmRequest)>,
    settings: u32,
    wakes: Vec<Instant>,
}

impl Host for Rec {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, at: Instant) {
        self.wakes.push(at);
    }
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _: ClipboardKind, _: String) {}
    fn read_clipboard(&mut self, _: ClipboardKind, _: ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, _: Option<ExitStatus>) {}
    fn confirm(&mut self, id: PromptId, request: &ConfirmRequest) -> bool {
        self.confirms.push((id, request.clone()));
        true
    }
    fn open_settings(&mut self) {
        self.settings += 1;
    }
}

/// A bridge that records calls.
#[derive(Clone, Default)]
struct Fake {
    log: Arc<Mutex<Vec<String>>>,
    contributions: Arc<Mutex<Contributions>>,
}

impl Fake {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl PluginBridge for Fake {
    fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
        Ok(())
    }
    fn contributions(&self) -> Arc<Contributions> {
        Arc::new(self.contributions.lock().unwrap().clone())
    }
    fn run_action(&mut self, action: &ActionRef, context: Invocation) -> Result<(), ActionError> {
        self.log.lock().unwrap().push(format!(
            "run {} window={}",
            action.as_str(),
            context.window.is_some()
        ));
        Ok(())
    }
    fn ui_event(&mut self, plugin: &str, event: UiEvent) {
        self.log
            .lock()
            .unwrap()
            .push(format!("ui {plugin} {event:?}"));
    }
    fn core_event(&mut self, _: CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        Vec::new()
    }
    fn shutdown(&mut self) {}
}

const PLUGIN: &str = "dev.example.audit";

fn summary(active: bool) -> PluginSummary {
    PluginSummary {
        id: PLUGIN.into(),
        name: "Audit Log".into(),
        version: "1.0.0".into(),
        trust: "unsigned",
        untrusted: true,
        state: PluginState::Active,
        high_risk_active: active,
        high_risk_capability: None,
    }
}

fn segment(text: &str, action: Option<&str>) -> StatusSegment {
    StatusSegment {
        plugin: PLUGIN.into(),
        item: "count".into(),
        window: None,
        text: text.into(),
        tooltip: None,
        action: action.map(|a| ActionRef::parse(a).unwrap()),
        tone: Tone::Accent,
        right: true,
        priority: 0,
    }
}

fn window() -> (TerminalWindow, Fake) {
    let config = Config::default();
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&hermitty_text::test_fonts::mono_record()),
    )
    .expect("test font loads");
    let surface = SurfaceSize {
        width: 800,
        height: 400,
        scale: Scale(1.0),
    };
    let size = hermitty_vt_core::Size::new(80, 24);
    let pane = Pane::message(
        "",
        "test",
        crate::apply::engine_config(&config, size),
        Arc::new(NoWake),
    );
    let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
    let mut w = TerminalWindow::new(config, pane, renderer);
    w.disable_discovery();
    let fake = Fake::default();
    w.process_state().set_plugin_bridge(Box::new(fake.clone()));
    (w, fake)
}

fn click(w: &mut TerminalWindow, host: &mut Rec, x: f64, y: f64) {
    for kind in [
        MouseInputKind::Motion,
        MouseInputKind::Press(hermitty_vt_core::input::MouseButton::Left),
        MouseInputKind::Release(hermitty_vt_core::input::MouseButton::Left),
    ] {
        w.handle_input(
            host,
            InputEvent::Mouse(MouseInput {
                kind,
                x,
                y,
                mods: Modifiers::NONE,
                clicks: 1,
            }),
        );
    }
}

fn key(w: &mut TerminalWindow, host: &mut Rec, key: Key, text: &str) {
    for kind in [KeyEventKind::Press, KeyEventKind::Release] {
        w.handle_input(
            host,
            InputEvent::Key(KeyInput {
                event: KeyEvent {
                    key,
                    kind,
                    mods: Modifiers::NONE,
                    shifted: None,
                    base_layout: None,
                    text: if kind == KeyEventKind::Press {
                        text.into()
                    } else {
                        String::new()
                    },
                },
                physical: None,
            }),
        );
    }
}

fn mid(r: [u32; 4]) -> (f64, f64) {
    (
        f64::from(r[0]) + f64::from(r[2]) / 2.0,
        f64::from(r[1]) + f64::from(r[3]) / 2.0,
    )
}

#[test]
fn status_segment_shows_and_its_click_runs_the_action() {
    let (mut w, fake) = window();
    let mut host = Rec::default();
    w.set_caption_mode(&mut host, CaptionMode::Drawn);
    fake.contributions.lock().unwrap().status =
        vec![segment("failed: 3", Some("dev.example.audit.reset"))];
    fake.contributions.lock().unwrap().plugins = vec![summary(false)];
    w.refresh_plugin_status(&mut host, Instant::now());
    let model = w.chrome_model();
    assert_eq!(model.status.len(), 1);
    assert_eq!(model.status[0].text, "failed: 3");
    assert!(model.indicator.is_none());
    let strip = w.strip_layout();
    let (_, r) = strip.status[0];
    let (x, y) = mid(r);
    assert_eq!(w.chrome_hit(x, y), ChromeHit::Status(0));
    click(&mut w, &mut host, x, y);
    assert_eq!(fake.log(), ["run dev.example.audit.reset window=true"]);
    // A segment naming another plugin's action does not run it.
    fake.contributions.lock().unwrap().status = vec![segment("x", Some("dev.other.thing.run"))];
    let later = Instant::now() + crate::plugin_ui::STATUS_INTERVAL;
    w.refresh_plugin_status(&mut host, later);
    let (_, r) = w.strip_layout().status[0];
    let (x, y) = mid(r);
    click(&mut w, &mut host, x, y);
    assert_eq!(fake.log().len(), 1, "{:?}", fake.log());
    w.shutdown();
}

#[test]
fn indicator_is_drawn_in_the_strip_or_floating_and_opens_settings() {
    let (mut w, fake) = window();
    let mut host = Rec::default();
    let alpha_rgb = |img: &hermitty_render::Image, (x, y): (u32, u32)| {
        let i = ((y * img.width + x) * 4) as usize;
        [img.pixels[i], img.pixels[i + 1], img.pixels[i + 2]]
    };
    let red = [
        INDICATOR_BACKGROUND[0],
        INDICATOR_BACKGROUND[1],
        INDICATOR_BACKGROUND[2],
    ];
    // No strip (one tab, `tabs.show = auto`): the indicator floats.
    fake.contributions.lock().unwrap().plugins = vec![summary(true)];
    w.refresh_plugin_status(&mut host, Instant::now());
    assert_eq!(w.plugin_indicator(), Some("Audit Log"));
    let overlay = w.overlay_items();
    let n = overlay.len();
    assert!(matches!(
        overlay[n - 2],
        ChromeItem::Icon {
            icon: ChromeIcon::Eye,
            ..
        }
    ));
    let mut backend = hermitty_render::SoftBackend::new();
    let mut img = hermitty_render::Image::new(1, 1);
    w.render(&mut backend, &mut img, Instant::now()).unwrap();
    // The label's left padding, inside the floating box.
    let ChromeItem::Rect { rect, .. } = overlay[n - 3] else {
        panic!("indicator background");
    };
    let at = (rect[0] as u32 + 2, rect[1] as u32 + 2);
    assert_eq!(alpha_rgb(&img, at), red);
    // A drawn caption: the indicator moves into the strip and opens the
    // settings when clicked.
    w.set_caption_mode(&mut host, CaptionMode::Drawn);
    let strip = w.strip_layout();
    let r = strip.indicator.expect("in the strip");
    assert!(w.overlay_items().is_empty(), "no floating copy");
    w.render(&mut backend, &mut img, Instant::now()).unwrap();
    assert_eq!(alpha_rgb(&img, (r[0] + 2, r[1] + 2)), red);
    let (x, y) = mid(r);
    click(&mut w, &mut host, x, y);
    assert_eq!(host.settings, 1);
    // It goes out when the host clears the flag.
    fake.contributions.lock().unwrap().plugins = vec![summary(false)];
    w.refresh_plugin_status(&mut host, Instant::now());
    assert!(w.strip_layout().indicator.is_none());
    w.shutdown();
}

#[test]
fn plugin_confirm_names_the_plugin_and_answers_through_the_bridge() {
    let (mut w, fake) = window();
    let mut host = Rec::default();
    fake.contributions.lock().unwrap().plugins = vec![summary(false)];
    let req = ConfirmRequest {
        title: "Delete host?".into(),
        detail: "prod-db".into(),
        accept: "Delete".into(),
        destructive: true,
    };
    w.plugin_confirm(&mut host, PLUGIN, 9, &req);
    let (id, asked) = host.confirms[0].clone();
    assert_eq!(asked.title, "Audit Log (unsigned plugin) asks");
    assert_eq!(asked.detail, "Delete host?\n\nprod-db");
    w.answer_prompt(&mut host, id, true);
    assert_eq!(fake.log(), [format!("ui {PLUGIN} Confirmed(9, true)")]);
    // A question still open when the window closes is answered Cancelled.
    w.plugin_confirm(&mut host, PLUGIN, 10, &req);
    w.shutdown();
    assert_eq!(
        fake.log().last().cloned(),
        Some(format!("ui {PLUGIN} Cancelled(10)"))
    );
}

#[test]
fn plugin_prompts_in_the_palette_are_attributed_armed_and_answered() {
    let (mut w, fake) = window();
    let mut host = Rec::default();
    fake.contributions.lock().unwrap().plugins = vec![summary(false)];
    let who = w.plugin_attribution(PLUGIN);
    // Text, secret: keys typed at once are ignored (the user may have been
    // typing into the terminal).
    w.open_plugin_prompt(
        &mut host,
        PluginPrompt::text(PLUGIN, 4, who.clone(), "Passphrase:", "", true),
    );
    key(&mut w, &mut host, Key::Char('x'), "x");
    assert_eq!(w.palette().unwrap().query, "");
    w.arm_plugin_prompt();
    for c in "pw".chars() {
        key(&mut w, &mut host, Key::Char(c), &c.to_string());
    }
    let overlay = w.overlay_items();
    let texts: Vec<String> = overlay
        .iter()
        .filter_map(|i| match i {
            ChromeItem::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        [
            "Audit Log (unsigned plugin)",
            "Passphrase:",
            "\u{2022}\u{2022}"
        ],
        "who asks, the label, the masked value"
    );
    key(&mut w, &mut host, Key::Named(NamedKey::Enter), "\r");
    assert!(!w.palette_open());
    // Pick: Escape cancels.
    let items: Vec<(String, String, Option<String>, String)> = (0..3)
        .map(|i| (format!("h{i}"), format!("host {i}"), None, String::new()))
        .collect();
    w.open_plugin_prompt(
        &mut host,
        PluginPrompt::pick(PLUGIN, 5, who.clone(), &items),
    );
    w.arm_plugin_prompt();
    key(&mut w, &mut host, Key::Named(NamedKey::Escape), "");
    // Pick: filter and choose.
    w.open_plugin_prompt(
        &mut host,
        PluginPrompt::pick(PLUGIN, 6, who.clone(), &items),
    );
    w.arm_plugin_prompt();
    key(&mut w, &mut host, Key::Char('2'), "2");
    key(&mut w, &mut host, Key::Named(NamedKey::Enter), "\r");
    // A plugin closing its own prompt cancels it; another plugin cannot.
    w.open_plugin_prompt(&mut host, PluginPrompt::pick(PLUGIN, 7, who, &items));
    w.close_plugin_prompt(&mut host, "dev.other.plugin", 7);
    assert!(w.palette_open());
    w.close_plugin_prompt(&mut host, PLUGIN, 7);
    assert!(!w.palette_open());
    assert_eq!(
        fake.log(),
        [
            format!("ui {PLUGIN} Text(4, \"pw\")"),
            format!("ui {PLUGIN} Cancelled(5)"),
            format!("ui {PLUGIN} Picked(6, \"h2\")"),
            format!("ui {PLUGIN} Cancelled(7)"),
        ]
    );
    w.shutdown();
}

#[test]
fn status_updates_wait_for_their_interval() {
    let (mut w, _fake) = window();
    let mut host = Rec::default();
    w.set_caption_mode(&mut host, CaptionMode::Drawn);
    // The first wake applies the bridge's (empty) contributions.
    w.on_wake(&mut host, Instant::now());
    let t0 = Instant::now();
    w.set_plugin_status(&mut host, &[segment("1", None)], &[], t0);
    w.set_plugin_status(&mut host, &[segment("2", None)], &[], t0);
    assert_eq!(w.plugin_status()[0].text, "1");
    let due = t0 + crate::plugin_ui::STATUS_INTERVAL;
    assert_eq!(host.wakes.last(), Some(&due));
    w.on_wake(&mut host, due);
    assert_eq!(w.plugin_status()[0].text, "2");
    w.shutdown();
}
