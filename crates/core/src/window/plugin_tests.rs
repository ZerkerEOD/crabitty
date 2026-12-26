//! Plugin UI in the window (plugins spec 6.6, 7.2): status segments and
//! their clicks, the indicator in and outside the strip, attributed
//! confirm and palette prompts, with a fake bridge.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_config::{ActionRef, Config};
use crabitty_pty::ExitStatus;
use crabitty_render::{ChromeIcon, ChromeItem, Renderer, SurfaceSize};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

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
    tooltip: Option<String>,
}

impl Host for Rec {
    fn request_redraw(&mut self) {}
    fn set_tooltip(&mut self, text: Option<&str>) {
        self.tooltip = text.map(str::to_owned);
    }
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
    requests: Arc<Mutex<Vec<PluginRequest>>>,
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
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
    fn shutdown(&mut self) {}
    fn view_request(
        &self,
        plugin: &str,
        view: &str,
        _: u64,
        request: crate::views::ViewRequest,
    ) -> Option<crate::views::ViewAnswer> {
        self.log
            .lock()
            .unwrap()
            .push(format!("view {plugin} {view} {request:?}"));
        None
    }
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
        icon: None,
        short: None,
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
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font loads");
    let surface = SurfaceSize {
        width: 800,
        height: 400,
        scale: Scale(1.0),
    };
    let size = crabitty_vt_core::Size::new(80, 24);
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
        MouseInputKind::Press(crabitty_vt_core::input::MouseButton::Left),
        MouseInputKind::Release(crabitty_vt_core::input::MouseButton::Left),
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
    // The window's name comes first in the status area, the segment
    // after it.
    let model = w.chrome_model();
    assert_eq!(model.status.len(), 2);
    assert_eq!(model.status[0].text, w.window_name());
    assert_eq!(model.status[1].text, "failed: 3");
    assert!(model.indicator.is_none());
    let strip = w.strip_layout();
    let (_, r) = *strip.status.iter().find(|(i, _)| *i == 1).unwrap();
    let (x, y) = mid(r);
    assert_eq!(w.chrome_hit(x, y), ChromeHit::Status(1));
    click(&mut w, &mut host, x, y);
    assert_eq!(fake.log(), ["run dev.example.audit.reset window=true"]);
    // A segment naming another plugin's action does not run it.
    fake.contributions.lock().unwrap().status = vec![segment("x", Some("dev.other.thing.run"))];
    // A change of text in the same tone settles for a second.
    let later = Instant::now() + crate::calm::SETTLE;
    w.refresh_plugin_status(&mut host, later);
    let (_, r) = *w
        .strip_layout()
        .status
        .iter()
        .find(|(i, _)| *i == 1)
        .unwrap();
    let (x, y) = mid(r);
    click(&mut w, &mut host, x, y);
    assert_eq!(fake.log().len(), 1, "{:?}", fake.log());
    w.shutdown();
}

#[test]
fn indicator_is_drawn_in_the_strip_or_floating_and_opens_settings() {
    let (mut w, fake) = window();
    let mut host = Rec::default();
    let alpha_rgb = |img: &crabitty_render::Image, (x, y): (u32, u32)| {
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
    assert_eq!(
        w.plugin_indicator(),
        Some("Audit Log is using a risky permission")
    );
    let overlay = w.overlay_items();
    let n = overlay.len();
    assert!(matches!(
        overlay[n - 2],
        ChromeItem::Icon {
            icon: ChromeIcon::Eye,
            ..
        }
    ));
    let mut backend = crabitty_render::SoftBackend::new();
    let mut img = crabitty_render::Image::new(1, 1);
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

fn hover(w: &mut TerminalWindow, host: &mut Rec, (x, y): (f64, f64)) {
    w.handle_input(
        host,
        InputEvent::Mouse(MouseInput {
            kind: MouseInputKind::Motion,
            x,
            y,
            mods: Modifiers::NONE,
            clicks: 0,
        }),
    );
}

/// Broken, the name a narrowed item had to leave out would be nowhere,
/// or a press on the narrowed item would not run its action.
#[test]
fn a_cut_item_says_all_of_it_under_the_pointer_and_still_runs() {
    let (mut w, fake) = window();
    let mut host = Rec::default();
    w.set_caption_mode(&mut host, CaptionMode::Drawn);
    const LONG: &str = "a-branch-with-a-name-far-too-long-for-it ~12";
    let mut now = Instant::now();
    for (tooltip, want) in [
        (None, LONG.to_owned()),
        // The plugin's own words hold every word of it: they stay.
        (
            Some(format!("On {LONG}, clean")),
            format!("On {LONG}, clean"),
        ),
        // They do not: the item's text goes first.
        (Some("One branch".into()), format!("{LONG}\nOne branch")),
    ] {
        let mut s = segment(LONG, Some("dev.example.audit.reset"));
        s.tooltip = tooltip;
        fake.contributions.lock().unwrap().status = vec![s];
        w.refresh_plugin_status(&mut host, now);
        now += crate::calm::SETTLE;
        let strip = w.strip_layout();
        let k = strip
            .status
            .iter()
            .position(|(i, _)| *i == 1)
            .expect("shown");
        let drawn = &strip.status_labels[k];
        assert!(drawn.contains('\u{2026}'), "{drawn}");
        let (x, y) = mid(strip.status[k].1);
        assert_eq!(w.chrome_tooltip(w.chrome_hit(x, y)), Some(want));
        click(&mut w, &mut host, x, y);
    }
    assert_eq!(fake.log().len(), 3, "{:?}", fake.log());
    w.shutdown();
}

/// The pointer over a status item shows the tooltip its plugin sent
/// (one line, cut), nothing when it sent none; over the indicator, the
/// plugin and what it is doing.
#[test]
fn status_items_and_the_indicator_have_tooltips() {
    let (mut w, fake) = window();
    let mut host = Rec::default();
    w.set_caption_mode(&mut host, CaptionMode::Drawn);
    // Wide enough for the window's label, both items and the indicator:
    // in a narrow strip the plugins' items give way to the label.
    w.surface_changed(
        &mut host,
        SurfaceSize {
            width: 1400,
            height: 400,
            scale: Scale(1.0),
        },
    );
    let mut with = segment("SSH 3", Some("dev.example.audit.open"));
    with.item = "hosts".into();
    with.tooltip = Some(format!("Three hosts\u{202E}\nsaved{}", "x".repeat(400)));
    let without = segment("Audit: on", None);
    fake.contributions.lock().unwrap().status = vec![with, without];
    fake.contributions.lock().unwrap().plugins = vec![PluginSummary {
        high_risk_capability: Some("terminal.commands".into()),
        ..summary(true)
    }];
    w.refresh_plugin_status(&mut host, Instant::now());
    let strip = w.strip_layout();
    let texts: Vec<String> = w
        .chrome_model()
        .status
        .into_iter()
        .map(|s| s.text)
        .collect();
    let at = |text: &str| {
        let i = texts.iter().position(|t| t == text).unwrap();
        strip.status.iter().find(|(j, _)| *j == i).unwrap().1
    };
    hover(&mut w, &mut host, mid(at("SSH 3")));
    let tip = host.tooltip.clone().expect("a tooltip");
    assert!(tip.starts_with("Three hosts saved"), "{tip}");
    assert!(!tip.contains('\u{202E}'), "{tip}");
    assert_eq!(tip.chars().count(), crate::plugin_ui::limits::TOOLTIP);
    hover(&mut w, &mut host, mid(at("Audit: on")));
    assert_eq!(host.tooltip, None, "the plugin sent none");
    hover(&mut w, &mut host, mid(strip.indicator.expect("lit")));
    assert_eq!(
        host.tooltip.as_deref(),
        Some("Audit Log is reading commands.")
    );
    assert_eq!(w.plugin_indicator(), Some("Audit Log is reading commands"));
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
    // The same tone: a second after the first showed (`calm::SETTLE`).
    let due = t0 + crate::calm::SETTLE;
    assert_eq!(host.wakes.last(), Some(&due));
    w.on_wake(&mut host, due);
    assert_eq!(w.plugin_status()[0].text, "2");
    w.shutdown();
}

// ------------------------------------------------------------ session windows
//
// Remote-sessions spec 10.1, 6.12, 16.5. A session window's panes are
// mirrors: `Pane::from_source` over the link's remote source (input to the
// link, `EngineRole::Mirror`, no geometry of its own), fed by the link's
// thread exactly as `session_client::mirror::Mirror` feeds a pane:
// `PaneInput::feed` for `Data` records, an engine resize and
// `PaneInput::engine_changed` for `Resized`. These tests build that pane
// by hand (the core cannot link `session-client`, which links the core) and
// drive the window with a scripted `SessionLink`.

mod session {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use crabitty_config::{ActionRef, Config};
    use crabitty_render::{Renderer, SurfaceSize};
    use crabitty_session_proto::msg::{Role, ViewMode};
    use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
    use crabitty_vt_core::config::EngineRole;

    use super::{NoWake, Rec};
    use crate::action::ActionError;
    use crate::layout::PaneId;
    use crate::plugins::{
        BoundedOutput, BridgeError, BridgeStart, ChannelEnd, ChannelOpen, Contributions, CoreEvent,
        Invocation, PaneAccess, PluginBridge, PluginRequest, RecordSink, RemoteRequest, UiEvent,
    };
    use crate::session::{
        ChannelCloseCause, ChannelId, ClientAnswer, ConnectionState, IntentId, Presence,
        SessionInfoView, SessionLink, SessionUpdate,
    };
    use crate::window::TerminalWindow;
    use crate::window::plugins::{MAX_CHANNEL_MESSAGE, PluginSession};
    use crate::{Pane, PaneInput, PaneSource};

    const AGENTS: &str = "dev.example.agents";
    const UI: &str = "dev.example.agents-ui";

    /// The link's remote source as `session_client::RemoteSource` behaves:
    /// input goes to the link (here: recorded), dropped on a read-only
    /// attachment; the daemon answers queries and decides sizes.
    struct RemoteSource {
        sent: Arc<Mutex<Vec<u8>>>,
        read_only: bool,
    }

    impl PaneSource for RemoteSource {
        fn write(&self, bytes: Vec<u8>) {
            if !self.read_only {
                self.sent.lock().unwrap().extend(bytes);
            }
        }
        fn resize(&self, _: crabitty_pty::WinSize) {}
        fn terminate(&self) {}
        fn engine_role(&self) -> EngineRole {
            EngineRole::Mirror
        }
        fn owns_geometry(&self) -> bool {
            false
        }
    }

    /// The plugin host: requests and remote requests to hand out, and every
    /// channel and pane call it gets.
    #[derive(Clone, Default)]
    struct Host {
        requests: Arc<Mutex<Vec<PluginRequest>>>,
        remote: Arc<Mutex<Vec<RemoteRequest>>>,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Host {
        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
        fn clear(&self) {
            self.log.lock().unwrap().clear();
        }
        fn remote(&self, r: RemoteRequest) {
            self.remote.lock().unwrap().push(r);
        }
        fn request(&self, r: PluginRequest) {
            self.requests.lock().unwrap().push(r);
        }
    }

    impl PluginBridge for Host {
        fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
            Ok(())
        }
        fn contributions(&self) -> Arc<Contributions> {
            Arc::new(Contributions::default())
        }
        fn run_action(&mut self, _: &ActionRef, _: Invocation) -> Result<(), ActionError> {
            Ok(())
        }
        fn ui_event(&mut self, _: &str, _: UiEvent) {}
        fn core_event(&mut self, _: CoreEvent) {}
        fn set_enabled(&mut self, _: &str, _: bool) {}
        fn take_requests(&mut self) -> Vec<PluginRequest> {
            std::mem::take(&mut *self.requests.lock().unwrap())
        }
        fn shutdown(&mut self) {}
        fn pane_opened(
            &mut self,
            plugin: &str,
            token: u64,
            result: Result<PaneId, crate::plugins::PaneOpenError>,
        ) {
            self.log
                .lock()
                .unwrap()
                .push(format!("pane_opened {plugin} {token} {}", result.is_ok()));
        }
        fn channel_open(&mut self, open: ChannelOpen) -> Result<(), String> {
            self.log.lock().unwrap().push(format!(
                "open {} {}/{} read_only={} client={}",
                open.chan, open.plugin, open.name, open.read_only, open.client
            ));
            Ok(())
        }
        fn channel_data(&mut self, chan: u64, bytes: Vec<u8>) {
            self.log
                .lock()
                .unwrap()
                .push(format!("data {chan} {}", String::from_utf8_lossy(&bytes)));
        }
        fn channel_close(&mut self, chan: u64) {
            self.log.lock().unwrap().push(format!("close {chan}"));
        }
        fn channel_ended(&mut self, chan: u64, reason: ChannelEnd) {
            self.log
                .lock()
                .unwrap()
                .push(format!("close {chan} {reason:?}"));
        }
        fn take_remote_requests(&mut self) -> Vec<RemoteRequest> {
            std::mem::take(&mut *self.remote.lock().unwrap())
        }
    }

    /// A scripted session link: what the window asked of it.
    #[derive(Default)]
    struct Link {
        role: Role,
        opened: Mutex<Vec<(String, String)>>,
        sent: Mutex<Vec<(u32, Vec<u8>)>>,
        refuse_opens: bool,
        next: Mutex<u32>,
        updates: Mutex<VecDeque<SessionUpdate>>,
    }

    impl SessionLink for Link {
        fn info(&self) -> SessionInfoView {
            SessionInfoView {
                name: "work".into(),
                host: "build-box".into(),
                alias: Some("me@build-box".into()),
                role: self.role,
                view: ViewMode::Follow,
                state: ConnectionState::Connected { screen_mode: false },
                tmux: false,
            }
        }
        fn send_intent(&self, _: crabitty_session_proto::intent::Intent) -> IntentId {
            IntentId(0)
        }
        fn take_updates(&self) -> Vec<SessionUpdate> {
            self.updates.lock().unwrap().drain(..).collect()
        }
        fn report_area(&self, _: u16, _: u16, _: (u16, u16)) {}
        fn presence(&self, _: Presence) {}
        fn answer(&self, _: ClientAnswer) {}
        fn set_view(&self, _: ViewMode) {}
        fn open_channel(&self, plugin: &str, name: &str) -> Result<ChannelId, String> {
            if self.refuse_opens {
                return Err("too many plugin channels".into());
            }
            self.opened
                .lock()
                .unwrap()
                .push((plugin.to_owned(), name.to_owned()));
            let mut n = self.next.lock().unwrap();
            *n += 1;
            Ok(ChannelId(*n))
        }
        fn channel_send(&self, c: ChannelId, bytes: Vec<u8>) {
            self.sent.lock().unwrap().push((c.0, bytes));
        }
        fn detach(&self) {}
    }

    struct Fixture {
        w: TerminalWindow,
        host: Host,
        input: PaneInput,
        typed: Arc<Mutex<Vec<u8>>>,
        pane: PaneId,
        rec: Rec,
    }

    impl Fixture {
        /// A window over one mirrored pane, attached `role`.
        fn new(role: Role) -> Self {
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
                Some(&crabitty_text::test_fonts::mono_record()),
            )
            .expect("test font loads");
            let surface = SurfaceSize {
                width: 800,
                height: 400,
                scale: Scale(1.0),
            };
            let size = crabitty_vt_core::Size::new(80, 24);
            let mut engine = crate::apply::engine_config(&config, size);
            engine.role = EngineRole::Mirror;
            let typed = Arc::new(Mutex::new(Vec::new()));
            let source = Arc::new(RemoteSource {
                sent: typed.clone(),
                read_only: role == Role::ReadOnly,
            });
            let (pane, input) = Pane::from_source(
                crabitty_vt_core::Terminal::new(engine),
                source,
                Arc::new(NoWake),
            );
            let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
            let mut w = TerminalWindow::new(config, pane, renderer);
            w.disable_discovery();
            let host = Host::default();
            w.process_state().set_plugin_bridge(Box::new(host.clone()));
            let pane = w.focused_pane();
            let link = Link {
                role,
                ..Link::default()
            };
            w.set_plugin_session(Some(PluginSession::from_info(&link.info())));
            let mut f = Self {
                w,
                host,
                input,
                typed,
                pane,
                rec: Rec::default(),
            };
            f.wake();
            f
        }

        fn wake(&mut self) {
            self.w.on_wake(&mut self.rec, Instant::now());
        }

        fn access(&self) -> Arc<crate::pane_access::PaneRegistry> {
            self.w.process_state().plugin_panes()
        }

        fn session(&self) -> u64 {
            self.w.id.0
        }

        fn open_remote(&self, chan: u64, session: u64) {
            self.host.remote(RemoteRequest::OpenRemoteChannel {
                chan,
                opener: UI.into(),
                session,
                plugin: AGENTS.into(),
                name: "agents".into(),
            });
        }

        fn data(&self, chan: u64, bytes: &[u8]) {
            self.host.remote(RemoteRequest::ChannelData {
                chan,
                bytes: bytes.to_vec(),
            });
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.w.shutdown();
        }
    }

    /// A recording sink that keeps what it got, in order.
    #[derive(Default)]
    struct Recording(Mutex<Vec<String>>);

    impl RecordSink for Recording {
        fn bytes(&self, _: PaneId, offset: u64, data: &[u8]) {
            self.0
                .lock()
                .unwrap()
                .push(format!("{offset}:{}", String::from_utf8_lossy(data)));
        }
        fn ended(&self, _: PaneId, total: u64) {
            self.0.lock().unwrap().push(format!("end {total}"));
        }
        fn resized(&self, _: PaneId, rows: u16, cols: u16) {
            self.0.lock().unwrap().push(format!("size {cols}x{rows}"));
        }
    }

    #[test]
    fn session_panes_are_listed_with_their_session_and_host() {
        let mut f = Fixture::new(Role::ReadWrite);
        let access = f.access();
        let sessions = access.sessions();
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(
            (s.id, s.name.as_str(), s.host.as_str(), s.panes.as_slice()),
            (f.session(), "work", "build-box", [f.pane].as_slice())
        );
        // The pane is listed like a local one, in its window.
        let panes = access.panes();
        assert_eq!(panes.len(), 1);
        assert_eq!((panes[0].pane, panes[0].window), (f.pane, f.w.id));
        assert!(access.is_session_pane(f.pane));
        // pane-info2 as the plugin host derives it: the session holding the
        // pane, and its host; no process id for a remote program.
        let owner = sessions.iter().find(|s| s.panes.contains(&f.pane)).unwrap();
        assert_eq!(owner.host, "build-box");
        assert_eq!(access.pane_pid(f.pane), None);
        // The daemon's instance records it: no capture hooks here.
        assert!(!f.w.plugin_capture_hooks());
        // Detached: no session, and the pane counts as local again.
        f.w.set_plugin_session(None);
        f.wake();
        assert!(access.sessions().is_empty());
        assert!(!access.is_session_pane(f.pane));
        assert!(f.w.plugin_capture_hooks());
    }

    /// The ids a link would give: session 40, the window's pane as 41,
    /// this computer's own service.
    struct Ids(PaneId);

    impl crate::plugins::ServicePlace for Ids {
        fn place(&self, pane: PaneId) -> Option<(crate::plugins::ServiceLink, u64, u64)> {
            (pane == self.0).then_some((crate::plugins::ServiceLink::ThisService, 40, 41))
        }
    }

    /// `sessions3.pane-place` as the registry answers it: a session window's
    /// pane is in the service's ids its link gives, with the window's role
    /// and the session's tmux mark; without ids it is not known (never
    /// guessed); detached, the pane runs here.
    #[test]
    fn a_session_panes_place_is_the_services_ids_with_the_role() {
        use crate::plugins::{PanePlace, ServiceLink, ServicePane};
        let mut f = Fixture::new(Role::ReadOnly);
        let access = f.access();
        assert_eq!(access.pane_place(f.pane), Some(PanePlace::Unknown));
        access.publish_place(
            f.w.id,
            Some(crate::pane_access::WindowPlace {
                ids: Some(Arc::new(Ids(f.pane))),
                tmux: true,
            }),
        );
        assert_eq!(
            access.pane_place(f.pane),
            Some(PanePlace::Session(ServicePane {
                session: 40,
                pane: 41,
                link: ServiceLink::ThisService,
                read_only: true,
                tmux: true,
            }))
        );
        // A link that cannot tell.
        access.publish_place(
            f.w.id,
            Some(crate::pane_access::WindowPlace {
                ids: None,
                tmux: false,
            }),
        );
        assert_eq!(access.pane_place(f.pane), Some(PanePlace::Unknown));
        // A pane nobody has: ids are counted up for the whole process, so
        // a fixed small number can be this very pane's (a run showed 9999
        // given to it); the last number never is.
        assert_eq!(access.pane_place(PaneId(u64::MAX)), None);
        f.w.set_plugin_session(None);
        f.wake();
        assert_eq!(access.pane_place(f.pane), Some(PanePlace::Here));
    }

    #[test]
    fn the_session_falls_back_to_the_alias_and_follows_the_role() {
        let link = Link {
            role: Role::ReadOnly,
            ..Link::default()
        };
        let mut info = link.info();
        info.host.clear();
        let s = PluginSession::from_info(&info);
        assert_eq!(s.host, "me@build-box");
        assert!(s.read_only);
        info.role = Role::ReadWrite;
        assert!(!PluginSession::from_info(&info).read_only);
    }

    /// Both line subscribers of a pane (the plugin host's and the core's
    /// triggers', `Pane::set_trigger_lines`) receive every line once, and
    /// both move to the new engine when the mirror replaces it
    /// (`Tap::take_over`); the old engine delivers nothing after.
    #[test]
    fn both_line_subscribers_follow_an_engine_replacement() {
        let mut f = Fixture::new(Role::ReadWrite);
        let access = f.access();
        let plugin = Arc::new(BoundedOutput::new());
        let core = Arc::new(BoundedOutput::new());
        assert!(access.subscribe_output(f.pane, Some(plugin.clone())));
        f.w.pane().set_trigger_lines(f.pane, Some(core.clone()));
        f.input.feed(b"one\r\ntwo\r\n");
        let texts = |o: &BoundedOutput| -> Vec<String> {
            o.drain(16).0.into_iter().map(|(_, l)| l).collect()
        };
        assert_eq!(texts(&plugin), ["one", "two"]);
        assert_eq!(texts(&core), ["one", "two"]);
        // The link delivers a new mirror for the pane.
        let mut engine =
            crate::apply::engine_config(&Config::default(), crabitty_vt_core::Size::new(80, 24));
        engine.role = EngineRole::Mirror;
        let (pane, mut input) = Pane::from_source(
            crabitty_vt_core::Terminal::new(engine),
            Arc::new(RemoteSource {
                sent: Arc::new(Mutex::new(Vec::new())),
                read_only: false,
            }),
            Arc::new(NoWake),
        );
        f.w.session_pane_added(f.pane, pane);
        f.wake();
        input.feed(b"three\r\n");
        assert_eq!(texts(&plugin), ["three"], "the plugin's lines moved");
        assert_eq!(texts(&core), ["three"], "the triggers' lines moved");
        f.input.feed(b"stale\r\n");
        assert!(texts(&plugin).is_empty() && texts(&core).is_empty());
    }

    #[test]
    fn plugins_read_follow_and_record_a_mirrored_pane() {
        let mut f = Fixture::new(Role::ReadWrite);
        let access = f.access();
        // Output the link applied before anyone listened is read from the
        // mirror's engine.
        f.input.feed(b"first\r\nsecond\r\n");
        // (The three rows ending 21 above the 24-row screen's last: its top.)
        let rows = access.read_rows(f.pane, 21, 3, 1 << 20).unwrap();
        assert_eq!(rows, ["first", "second", ""]);
        // Completed lines and raw bytes from the link's feed.
        let lines = Arc::new(BoundedOutput::new());
        assert!(access.subscribe_output(f.pane, Some(lines.clone())));
        let rec = Arc::new(Recording::default());
        assert!(access.record_output(f.pane, Some(rec.clone())));
        f.input.feed(b"third\r\n");
        let (got, lost) = lines.drain(10);
        assert_eq!(got, [(f.pane, "third".to_owned())]);
        assert_eq!(lost, 0);
        // A `Resized` record as the mirror applies it: the engine resized
        // under its lock, then `engine_changed`. The recording reports the
        // new size before the first bytes parsed at it.
        {
            let mut t = f.w.pane().lock();
            t.resize(crabitty_vt_core::Size::new(100, 30));
        }
        f.input.engine_changed();
        f.input.feed(b"wide");
        assert!(access.record_output(f.pane, None));
        assert_eq!(
            *rec.0.lock().unwrap(),
            ["0:third\r\n", "size 100x30", "7:wide", "end 11"]
        );
        // A pane that is gone cannot be read or tapped.
        assert!(!access.record_output(PaneId(u64::MAX), Some(rec.clone())));
    }

    #[test]
    fn plugin_text_goes_to_the_link_and_is_refused_on_a_read_only_attachment() {
        let mut f = Fixture::new(Role::ReadWrite);
        f.host.request(PluginRequest::SendText {
            plugin: "dev.example.p".into(),
            pane: f.pane,
            text: "make\r".into(),
            paste: false,
            reply: None,
        });
        f.wake();
        assert_eq!(*f.typed.lock().unwrap(), b"make\r");
        assert!(f.w.plugin_wrote_to(f.pane, Instant::now()));
        assert_eq!(f.w.plugin_writes_refused(), 0);

        let mut f = Fixture::new(Role::ReadOnly);
        for paste in [false, true] {
            f.host.request(PluginRequest::SendText {
                plugin: "dev.example.p".into(),
                pane: f.pane,
                text: "rm -rf ~\r".into(),
                paste,
                reply: None,
            });
        }
        f.host.request(PluginRequest::OpenPane {
            plugin: UI.into(),
            token: 4,
            profile: None,
            argv: Some(vec!["sh".into()]),
            cwd: None,
            window: Some(f.w.id),
            placement: 1,
            own: false,
        });
        f.wake();
        assert!(
            f.typed.lock().unwrap().is_empty(),
            "nothing reached the link"
        );
        assert!(!f.w.plugin_wrote_to(f.pane, Instant::now()));
        assert_eq!(f.w.plugin_writes_refused(), 2);
        assert!(f.rec.confirms.is_empty(), "no paste question either");
        assert_eq!(f.host.log(), [format!("pane_opened {UI} 4 false")]);
        // A confirmed paste that arrives after the attachment became
        // read-only is refused too.
        f.w.plugin_write(&mut f.rec, f.pane, "late", true);
        assert_eq!(f.w.plugin_writes_refused(), 3);
        assert!(f.typed.lock().unwrap().is_empty());
    }

    #[test]
    fn gui_plugin_channels_go_through_the_session_link() {
        let mut f = Fixture::new(Role::ReadWrite);
        let link = Link::default();
        let access = f.access();
        // Opened by a GUI plugin: filed for this window by its wake, opened
        // through its link; a message before the daemon accepted it is
        // dropped.
        f.open_remote(7, f.session());
        f.wake();
        f.data(7, b"early");
        let rest = f.w.plugin_session_wake(&link, Vec::new());
        assert!(rest.is_empty());
        assert_eq!(
            *link.opened.lock().unwrap(),
            [(AGENTS.to_owned(), "agents".to_owned())]
        );
        assert!(link.sent.lock().unwrap().is_empty());
        assert_eq!(access.channel_messages_dropped(), 1);
        // The daemon accepts; its data reaches the host; other updates are
        // the window's.
        let rest = f.w.plugin_session_wake(
            &link,
            vec![
                SessionUpdate::ChannelOpened(ChannelId(1)),
                SessionUpdate::ChannelData {
                    chan: ChannelId(1),
                    bytes: b"status".to_vec(),
                },
                SessionUpdate::Event("{}".into()),
            ],
        );
        assert!(matches!(rest.as_slice(), [SessionUpdate::Event(e)] if e == "{}"));
        assert_eq!(
            f.host.log(),
            [
                format!("open 7 {AGENTS}/agents read_only=false client=0"),
                "data 7 status".to_owned()
            ]
        );
        // The plugin's messages go out on the link's channel, within the
        // message cap.
        f.data(7, b"ping");
        f.data(7, &vec![b'x'; MAX_CHANNEL_MESSAGE + 1]);
        f.w.plugin_session_wake(&link, Vec::new());
        assert_eq!(*link.sent.lock().unwrap(), [(1, b"ping".to_vec())]);
        assert_eq!(access.channel_messages_dropped(), 2);
        // The daemon's data for channels nobody opened is dropped.
        f.host.clear();
        f.w.plugin_session_wake(
            &link,
            vec![
                SessionUpdate::ChannelData {
                    chan: ChannelId(9),
                    bytes: b"forged".to_vec(),
                },
                SessionUpdate::ChannelOpened(ChannelId(9)),
                SessionUpdate::ChannelData {
                    chan: ChannelId(1),
                    bytes: vec![b'y'; MAX_CHANNEL_MESSAGE + 1],
                },
            ],
        );
        assert!(f.host.log().is_empty());
        assert_eq!(access.channel_messages_dropped(), 5);
        // The daemon closes it: the host is told, later data is dropped.
        f.w.plugin_session_wake(
            &link,
            vec![
                SessionUpdate::ChannelClosed {
                    chan: ChannelId(1),
                    cause: ChannelCloseCause::PluginGone,
                    reason: "the plugin stopped".into(),
                },
                SessionUpdate::ChannelData {
                    chan: ChannelId(1),
                    bytes: b"after".to_vec(),
                },
            ],
        );
        assert_eq!(f.host.log(), ["close 7 PluginGone"]);
        assert_eq!(access.channel_messages_dropped(), 6);
    }

    /// The daemon's reason for closing a channel reaches the GUI plugin
    /// (its `closed` handler) from the link's typed cause; the text is for
    /// display only (a wording that names another cause changes nothing).
    #[test]
    fn the_daemons_close_reason_reaches_the_plugin() {
        use ChannelCloseCause as C;
        let f = Fixture::new(Role::ReadWrite);
        let link = Link::default();
        let cases = [
            (C::PluginGone, true, "PluginGone"),
            (C::Limit, true, "Limit"),
            (C::Detached, true, "Detached"),
            (C::LinkEnded, true, "Detached"),
            (C::LinkEnded, false, "Detached"),
            (C::Normal, true, "Normal"),
            (C::Refused, false, "Refused"),
            (C::Error, false, "Refused"),
            (C::Error, true, "Normal"),
        ];
        for (i, (cause, accept, want)) in cases.into_iter().enumerate() {
            // Misleading text: the cause alone decides.
            let reason = "the plugin stopped: a channel limit was exceeded";
            let chan = 20 + i as u64;
            let link_chan = ChannelId(i as u32 + 1);
            f.open_remote(chan, f.session());
            f.w.plugin_session_wake(&link, Vec::new());
            if accept {
                f.w.plugin_session_wake(&link, vec![SessionUpdate::ChannelOpened(link_chan)]);
            }
            f.host.clear();
            f.w.plugin_session_wake(
                &link,
                vec![SessionUpdate::ChannelClosed {
                    chan: link_chan,
                    cause,
                    reason: reason.into(),
                }],
            );
            assert_eq!(f.host.log(), [format!("close {chan} {want}")], "{cause:?}");
        }
    }

    #[test]
    fn channels_naming_no_session_or_refused_by_the_link_close_at_once() {
        let mut f = Fixture::new(Role::ReadWrite);
        // A session id that is no session window is refused when drained.
        f.open_remote(3, f.session() + 1000);
        f.wake();
        assert_eq!(f.host.log(), ["close 3"]);
        // The link refuses (its channel limit): closed too.
        let link = Link {
            refuse_opens: true,
            ..Link::default()
        };
        f.host.clear();
        f.open_remote(4, f.session());
        f.w.plugin_session_wake(&link, Vec::new());
        assert_eq!(f.host.log(), ["close 4"]);
        // A plugin's message for the refused channel goes nowhere.
        f.data(4, b"x");
        f.w.plugin_session_wake(&link, Vec::new());
        assert!(link.sent.lock().unwrap().is_empty());
        // A window that shows no session opens nothing.
        f.w.set_plugin_session(None);
        f.host.clear();
        f.open_remote(5, f.session());
        let ok = Link::default();
        f.w.plugin_session_wake(&ok, Vec::new());
        assert!(ok.opened.lock().unwrap().is_empty());
        assert_eq!(f.host.log(), ["close 5"]);
    }

    #[test]
    fn a_read_only_attachment_observes_channels_but_never_writes_to_them() {
        let f = Fixture::new(Role::ReadOnly);
        let link = Link {
            role: Role::ReadOnly,
            ..Link::default()
        };
        // Opening is the daemon's decision (`readonly = "observe"`).
        f.open_remote(7, f.session());
        f.w.plugin_session_wake(&link, Vec::new());
        assert_eq!(link.opened.lock().unwrap().len(), 1);
        f.w.plugin_session_wake(
            &link,
            vec![
                SessionUpdate::ChannelOpened(ChannelId(1)),
                SessionUpdate::ChannelData {
                    chan: ChannelId(1),
                    bytes: b"status".to_vec(),
                },
            ],
        );
        assert_eq!(
            f.host.log(),
            [
                format!("open 7 {AGENTS}/agents read_only=true client=0"),
                "data 7 status".to_owned()
            ]
        );
        // The plugin's messages are dropped here, before the link.
        f.data(7, b"allow");
        f.w.plugin_session_wake(&link, Vec::new());
        assert!(link.sent.lock().unwrap().is_empty());
        assert_eq!(f.access().channel_messages_dropped(), 1);
    }

    #[test]
    fn channels_end_with_the_session_and_the_window() {
        let mut f = Fixture::new(Role::ReadWrite);
        let link = Link::default();
        f.open_remote(7, f.session());
        f.w.plugin_session_wake(&link, vec![]);
        f.w.plugin_session_wake(&link, vec![SessionUpdate::ChannelOpened(ChannelId(1))]);
        f.host.clear();
        // Detached: the host hears the channel closed; the plugin's closing
        // it afterwards is a no-op, and late daemon data is dropped.
        f.w.set_plugin_session(None);
        assert_eq!(f.host.log(), ["close 7 Detached"]);
        f.host.remote(RemoteRequest::ChannelClosed {
            chan: 7,
            reason: ChannelEnd::Normal,
        });
        f.w.plugin_session_wake(
            &link,
            vec![SessionUpdate::ChannelData {
                chan: ChannelId(1),
                bytes: b"late".to_vec(),
            }],
        );
        assert_eq!(f.host.log(), ["close 7 Detached"]);
        // Attached again; the window closes with a channel open.
        f.w.set_plugin_session(Some(PluginSession::from_info(&link.info())));
        f.open_remote(8, f.session());
        f.w.plugin_session_wake(&link, vec![]);
        f.host.clear();
        f.w.shutdown();
        assert_eq!(f.host.log(), ["close 8 Detached"]);
        assert!(f.access().sessions().is_empty());
    }

    #[test]
    fn a_plugin_closing_its_channel_stops_its_traffic() {
        let f = Fixture::new(Role::ReadWrite);
        let link = Link::default();
        f.open_remote(7, f.session());
        f.w.plugin_session_wake(&link, vec![]);
        f.w.plugin_session_wake(&link, vec![SessionUpdate::ChannelOpened(ChannelId(1))]);
        f.host.clear();
        f.host.remote(RemoteRequest::ChannelClosed {
            chan: 7,
            reason: ChannelEnd::Normal,
        });
        f.data(7, b"after close");
        f.w.plugin_session_wake(
            &link,
            vec![SessionUpdate::ChannelData {
                chan: ChannelId(1),
                bytes: b"from daemon".to_vec(),
            }],
        );
        assert!(link.sent.lock().unwrap().is_empty());
        assert!(f.host.log().is_empty());
    }
}

// ------------------------------------------------------------------- views

#[test]
fn a_shell_without_view_tabs_refuses_a_view_with_a_banner() {
    use crate::views::ViewStart;
    let (mut w, fake) = window();
    let mut host = Rec::default();
    assert!(!host.view_tabs(), "a shell without view tabs (Windows)");
    fake.contributions.lock().unwrap().plugins = vec![summary(false)];
    fake.requests.lock().unwrap().push(PluginRequest::OpenView {
        plugin: PLUGIN.into(),
        view: "history".into(),
        title: "Command History".into(),
        window: None,
        start: ViewStart::Search(String::new()),
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(
        w.banner(),
        Some("Audit Log: this view is not available on this platform yet")
    );
    // Not shown, so the host is told it closed (and does not keep the
    // plugin loaded for it); no tab opened.
    assert_eq!(fake.log(), ["view dev.example.audit history Closed"]);
    assert!(w.view_tabs().is_empty());
    // The rest finds no tab: nothing happens.
    {
        let mut r = fake.requests.lock().unwrap();
        r.push(PluginRequest::InvalidateView {
            plugin: PLUGIN.into(),
            view: "history".into(),
            source: None,
        });
        r.push(PluginRequest::CloseView {
            plugin: PLUGIN.into(),
            view: "history".into(),
        });
    }
    w.on_wake(&mut host, Instant::now());
    assert!(w.view_tabs().is_empty());
    assert_eq!(fake.log().len(), 1, "{:?}", fake.log());
    assert_eq!(w.chrome_model().tabs.len(), 1);
    w.shutdown();
}

#[test]
fn the_palette_lists_declared_views() {
    let (mut w, fake) = window();
    let mut host = Rec::default();
    let entry =
        crate::plugins::view_palette_entry(PLUGIN, "Audit Log", "history", "Command History")
            .expect("an entry");
    assert_eq!(
        entry.action.as_str(),
        "plugin_view.open:dev.example.audit/history"
    );
    assert_eq!(
        crate::plugins::view_action_target(&entry.action),
        Some((PLUGIN, "history"))
    );
    {
        let mut c = fake.contributions.lock().unwrap();
        c.plugins = vec![summary(false)];
        c.palette = vec![entry.clone()];
        c.generation = 1;
    }
    w.on_wake(&mut host, Instant::now());
    let listed = w.registry().plugin_entries();
    assert!(
        listed
            .iter()
            .any(|e| e.title == "Command History" && e.keywords == "Audit Log"),
        "{listed:?}"
    );
    // Choosing it asks the host to open the view in this window.
    w.perform(&mut host, &entry.action).unwrap();
    assert_eq!(
        fake.log(),
        ["run plugin_view.open:dev.example.audit/history window=true"]
    );
    // No plugin action can be mistaken for it.
    for other in ["dev.example.audit.history", "plugin_view.open", "copy"] {
        let a = ActionRef::parse(other).unwrap();
        assert_eq!(crate::plugins::view_action_target(&a), None, "{other}");
    }
    w.shutdown();
}

/// A plugin's `OpenPane` with a folder: the folder is used, or nothing
/// starts and the plugin is told why; a session window's open waits for
/// its daemon.
mod open_folder {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crabitty_config::{ActionRef, Config};
    use crabitty_pty::ExitStatus;
    use crabitty_render::{Renderer, SurfaceSize};
    use crabitty_session_proto::intent::{Intent, IntentOutcome, Launch};
    use crabitty_session_proto::msg::{Role, ViewMode};
    use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

    use super::NoWake;
    use crate::action::ActionError;
    use crate::layout::{PaneId, WindowId};
    use crate::plugins::{
        BridgeError, BridgeStart, Contributions, CoreEvent, Invocation, PANE_FOLDER_RULE,
        PaneOpenError, PluginBridge, PluginRequest, UiEvent,
    };
    use crate::session::{ConnectionState, IntentId, SessionUpdate};
    use crate::session_layout::{Effect, IntentCtx, SessionLayout};
    use crate::window::TerminalWindow;
    use crate::window::session_tests::{
        FakeLink, TestHost, info, layout_update, split_layout, window_with,
    };
    use crate::{
        ClipboardKind, ClipboardToken, ConfirmRequest, CoreError, Host, Pane, PointerShape,
        PromptId,
    };

    const PLUGIN: &str = "dev.example.agents-ui";
    const GONE: &str = "/nonexistent-folder-for-this-test/gone";
    const OWN: &str = "/opt/plugins/dev.example.screen/bin/screen";

    type Opened = Vec<(u64, Result<PaneId, PaneOpenError>)>;

    /// The plugin host: requests to hand out, and the answers to opens.
    #[derive(Clone, Default)]
    struct Bridge {
        requests: Arc<Mutex<Vec<PluginRequest>>>,
        opened: Arc<Mutex<Opened>>,
    }

    impl Bridge {
        fn open(&self, token: u64, cwd: Option<&str>, placement: u8, window: WindowId) {
            self.requests.lock().unwrap().push(PluginRequest::OpenPane {
                plugin: PLUGIN.into(),
                token,
                profile: None,
                argv: Some(vec!["claude".into(), "--resume".into(), "abc".into()]),
                cwd: cwd.map(str::to_owned),
                window: Some(window),
                placement,
                own: false,
            });
        }

        /// The plugin's own program, as `own-program.open` asks for it.
        fn open_own(&self, token: u64, placement: u8, window: WindowId) {
            self.requests.lock().unwrap().push(PluginRequest::OpenPane {
                plugin: PLUGIN.into(),
                token,
                profile: None,
                argv: Some(vec![OWN.into(), "screen".into()]),
                cwd: None,
                window: Some(window),
                placement,
                own: true,
            });
        }
        fn opened(&self) -> Opened {
            std::mem::take(&mut *self.opened.lock().unwrap())
        }
    }

    impl PluginBridge for Bridge {
        fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
            Ok(())
        }
        fn contributions(&self) -> Arc<Contributions> {
            Arc::new(Contributions::default())
        }
        fn run_action(&mut self, _: &ActionRef, _: Invocation) -> Result<(), ActionError> {
            Ok(())
        }
        fn ui_event(&mut self, _: &str, _: UiEvent) {}
        fn core_event(&mut self, _: CoreEvent) {}
        fn set_enabled(&mut self, _: &str, _: bool) {}
        fn take_requests(&mut self) -> Vec<PluginRequest> {
            std::mem::take(&mut *self.requests.lock().unwrap())
        }
        fn shutdown(&mut self) {}
        fn pane_opened(&mut self, plugin: &str, token: u64, result: Result<PaneId, PaneOpenError>) {
            assert_eq!(plugin, PLUGIN);
            self.opened.lock().unwrap().push((token, result));
        }
    }

    /// A shell that keeps the new windows asked for; `takes` says whether
    /// it opens a plugin's window itself (and answers later).
    #[derive(Default)]
    struct Shell {
        takes: bool,
        window_calls: u32,
        windows: Vec<crate::instance::WindowRequest>,
    }

    impl Host for Shell {
        fn request_redraw(&mut self) {}
        fn set_tooltip(&mut self, _: Option<&str>) {}
        fn schedule_wake(&mut self, _: Instant) {}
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
        fn confirm(&mut self, _: PromptId, _: &ConfirmRequest) -> bool {
            false
        }
        fn open_settings(&mut self) {}
        fn plugin_window_call(
            &mut self,
            _: &str,
            _: u64,
            _: crate::plugins::windows::WindowCall,
        ) -> bool {
            self.window_calls += 1;
            self.takes
        }
        fn request_window(&mut self, r: crate::instance::WindowRequest) {
            self.windows.push(r);
        }
    }

    /// What the window asked its spawner for: the folder of each pane.
    type Spawned = Arc<Mutex<Vec<Option<PathBuf>>>>;

    /// An ordinary window whose spawner records each pane's folder, and
    /// fails while `fail` is set.
    fn local() -> (TerminalWindow, Bridge, Spawned, Arc<Mutex<bool>>) {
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
            Some(&crabitty_text::test_fonts::mono_record()),
        )
        .expect("test font loads");
        let surface = SurfaceSize {
            width: 800,
            height: 400,
            scale: Scale(1.0),
        };
        let size = crabitty_vt_core::Size::new(80, 24);
        let first = Pane::message(
            "",
            "test",
            crate::apply::engine_config(&config, size),
            Arc::new(NoWake),
        );
        let pane_config = config.clone();
        let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
        let mut w = TerminalWindow::new(config, first, renderer);
        w.disable_discovery();
        let spawned: Spawned = Arc::default();
        let fail = Arc::new(Mutex::new(false));
        let (seen, failing) = (spawned.clone(), fail.clone());
        w.set_pane_spawner(Box::new(move |req| {
            if *failing.lock().unwrap() {
                return Err(CoreError::Pty(crabitty_pty::PtyError::Spawn {
                    program: "claude".into(),
                    source: std::io::Error::other("no such program"),
                }));
            }
            seen.lock().unwrap().push(req.working_directory.clone());
            Ok(Pane::message(
                "",
                "test",
                crate::apply::engine_config(&pane_config, size),
                Arc::new(NoWake),
            ))
        }));
        let bridge = Bridge::default();
        w.process_state()
            .set_plugin_bridge(Box::new(bridge.clone()));
        (w, bridge, spawned, fail)
    }

    fn panes(w: &TerminalWindow) -> usize {
        w.tabs().into_iter().map(|t| w.tab_panes(t).len()).sum()
    }

    fn refused_for_the_folder(r: &Result<PaneId, PaneOpenError>, folder: &str) {
        match r {
            Err(PaneOpenError::Invalid(m)) => {
                assert!(m.starts_with(PANE_FOLDER_RULE), "{m}");
                assert!(m.ends_with(folder), "the folder is named: {m}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// Broken, a resumed agent would start in the window's default folder
    /// when its own is gone (the old behaviour), in a tab, a split or a
    /// new window, and the plugin could not tell.
    #[test]
    fn a_folder_that_does_not_exist_starts_nothing_anywhere() {
        let (mut w, bridge, spawned, _) = local();
        let mut shell = Shell {
            takes: true,
            ..Shell::default()
        };
        let now = Instant::now();
        w.on_wake(&mut shell, now);
        let before = panes(&w);
        for (token, placement) in [(1, 0), (2, 1), (3, 2), (4, 3)] {
            bridge.open(token, Some(GONE), placement, w.id);
        }
        bridge.open(5, Some("relative/folder"), 0, w.id);
        w.on_wake(&mut shell, now);
        let opened = bridge.opened();
        assert_eq!(
            opened.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );
        for (token, r) in &opened[..4] {
            refused_for_the_folder(r, GONE);
            assert!(*token <= 4);
        }
        refused_for_the_folder(&opened[4].1, "relative/folder");
        assert_eq!(panes(&w), before, "no pane opened");
        assert!(spawned.lock().unwrap().is_empty(), "nothing was started");
        assert_eq!(shell.window_calls, 0, "no new window was asked for");
        assert!(shell.windows.is_empty());
    }

    /// Broken, a folder that exists would be dropped (the pane starting
    /// elsewhere), or the plugin would not learn which pane opened; with
    /// no folder the window would no longer open as before.
    #[test]
    fn a_folder_that_exists_is_used_and_none_is_as_before() {
        let (mut w, bridge, spawned, _) = local();
        let mut shell = Shell::default();
        let now = Instant::now();
        w.on_wake(&mut shell, now);
        let dir = std::env::temp_dir();
        let folder = dir.to_string_lossy().into_owned();
        bridge.open(1, Some(&folder), 0, w.id);
        w.on_wake(&mut shell, now);
        let opened = bridge.opened();
        let tab_pane = opened[0].1.clone().expect("a tab opened");
        assert_eq!(w.focused_pane(), tab_pane);
        assert_eq!(*spawned.lock().unwrap(), [Some(dir.clone())]);

        bridge.open(2, Some(&folder), 1, w.id);
        w.on_wake(&mut shell, now);
        let split = bridge.opened()[0].1.clone().expect("a split opened");
        assert_ne!(split, tab_pane);
        assert_eq!(spawned.lock().unwrap()[1], Some(dir.clone()));

        // No folder: a tab opens where a new tab opens (the window's
        // setting decides), as it always did.
        let before = panes(&w);
        bridge.open(3, None, 0, w.id);
        w.on_wake(&mut shell, now);
        assert!(bridge.opened()[0].1.is_ok());
        assert_eq!(panes(&w), before + 1);
        assert_eq!(spawned.lock().unwrap().len(), 3);

        // A new window that the shell does not open itself gets the folder.
        bridge.open(4, Some(&folder), 3, w.id);
        w.on_wake(&mut shell, now);
        assert!(matches!(bridge.opened()[0].1, Err(PaneOpenError::Other(_))));
        assert_eq!(shell.windows.len(), 1);
        assert_eq!(shell.windows[0].working_directory, Some(dir));
    }

    /// Broken, a plugin would hear "the pane could not open" when the
    /// window knows why (the program could not start).
    #[test]
    fn another_failure_reaches_the_plugin_with_the_windows_reason() {
        let (mut w, bridge, _, fail) = local();
        let mut shell = Shell::default();
        let now = Instant::now();
        w.on_wake(&mut shell, now);
        *fail.lock().unwrap() = true;
        let before = panes(&w);
        bridge.open(7, None, 0, w.id);
        w.on_wake(&mut shell, now);
        match &bridge.opened()[0] {
            (7, Err(PaneOpenError::Other(m))) => {
                assert!(m.starts_with("Cannot open a tab"), "{m}");
                assert!(m.contains("no such program"), "{m}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(panes(&w), before);
    }

    // ------------------------------------------------- session windows

    fn connected(alias: Option<&str>, tmux: bool) -> FakeLink {
        let link = FakeLink::default();
        let mut i = info(
            Role::ReadWrite,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        );
        i.alias = alias.map(str::to_owned);
        i.tmux = tmux;
        link.with(|s| s.info = Some(i));
        link
    }

    /// A session window over the split session (two panes), with a bridge.
    fn session(link: &FakeLink) -> (TerminalWindow, TestHost, Bridge, SessionLayout) {
        let (mut w, mut host) = window_with(Config::default(), link);
        let (l, _, _) = split_layout();
        link.push(layout_update(l.clone(), 1));
        let bridge = Bridge::default();
        w.process_state()
            .set_plugin_bridge(Box::new(bridge.clone()));
        w.on_wake(&mut host, Instant::now());
        (w, host, bridge, l)
    }

    /// `l` with one more tab, and its pane.
    fn with_new_tab(mut l: SessionLayout) -> (SessionLayout, PaneId) {
        let running = |_: PaneId| None;
        let jobs = |_: PaneId| None;
        let ctx = IntentCtx {
            cols: 80,
            rows: 24,
            now_ms: 0,
            program_running: &running,
            jobs: &jobs,
        };
        let fx = l
            .apply(&Intent::NewTab(Launch::default()), &ctx)
            .expect("a tab applies");
        let pane = fx
            .iter()
            .find_map(|e| match e {
                Effect::Spawn { pane, .. } => Some(*pane),
                _ => None,
            })
            .expect("a new pane");
        (l, pane)
    }

    fn last_intent(link: &FakeLink) -> IntentId {
        IntentId(link.intents().len() as u64)
    }

    /// Broken, a session of this computer would hand a folder that is
    /// gone to its daemon (which shows a pane that failed to start and
    /// tells nothing to the plugin).
    #[test]
    fn a_session_of_this_computer_checks_the_folder_here() {
        let link = connected(None, false);
        let (mut w, mut host, bridge, _) = session(&link);
        let before = panes(&w);
        let sent = link.intents().len();
        for (token, placement) in [(1, 0), (2, 1)] {
            bridge.open(token, Some(GONE), placement, w.id);
        }
        w.on_wake(&mut host, Instant::now());
        let opened = bridge.opened();
        assert_eq!(opened.len(), 2);
        for (_, r) in &opened {
            refused_for_the_folder(r, GONE);
        }
        assert_eq!(link.intents().len(), sent, "nothing went to the daemon");
        assert_eq!(panes(&w), before);
    }

    /// Broken, a plugin's open in a session window (every window, by
    /// default) would be answered "not opened" while the daemon opens it,
    /// a folder of another computer would be refused or dropped here, and
    /// a refusal of the daemon would not reach the plugin.
    #[test]
    fn a_session_on_another_computer_gets_the_folder_and_the_answer_waits_for_the_pane() {
        let link = connected(Some("me@build-box"), false);
        let (mut w, mut host, bridge, l) = session(&link);
        let far = "/home/far/project";
        bridge.open(1, Some(far), 0, w.id);
        let now = Instant::now();
        w.on_wake(&mut host, now);
        assert!(
            bridge.opened().is_empty(),
            "the answer waits for the daemon"
        );
        match link.intents().last() {
            Some(Intent::NewTab(launch)) => {
                assert_eq!(launch.cwd.as_deref(), Some(far));
                assert_eq!(
                    launch.argv.as_deref(),
                    Some(["claude", "--resume", "abc"].map(str::to_owned).as_slice())
                );
            }
            other => panic!("{other:?}"),
        }
        let id = last_intent(&link);
        let (l2, new) = with_new_tab(l);
        link.push(SessionUpdate::IntentResult {
            id,
            outcome: IntentOutcome::Applied { rev: 2 },
        });
        w.on_wake(&mut host, now);
        assert!(bridge.opened().is_empty(), "the layout is not in yet");
        link.push(layout_update(l2, 2));
        w.on_wake(&mut host, now);
        assert_eq!(bridge.opened(), [(1, Ok(new))]);

        // The daemon refuses: its reason reaches the plugin.
        bridge.open(2, Some(far), 1, w.id);
        w.on_wake(&mut host, now);
        assert!(matches!(link.intents().last(), Some(Intent::Split { .. })));
        link.push(SessionUpdate::IntentResult {
            id: last_intent(&link),
            outcome: IntentOutcome::Failed("the session has too many panes\u{1b}[2J".into()),
        });
        w.on_wake(&mut host, now);
        match bridge.opened().as_slice() {
            [(2, Err(PaneOpenError::Other(m)))] => {
                assert_eq!(m, "the session has too many panes[2J");
            }
            other => panic!("{other:?}"),
        }

        // No answer: the plugin hears so before its call gives up.
        bridge.open(3, None, 0, w.id);
        w.on_wake(&mut host, now);
        w.on_wake(&mut host, now + Duration::from_secs(5));
        assert!(matches!(
            bridge.opened().as_slice(),
            [(3, Err(PaneOpenError::Other(_)))]
        ));

        // What is no absolute path on any system is refused here.
        bridge.open(4, Some("relative"), 0, w.id);
        let sent = link.intents().len();
        w.on_wake(&mut host, now);
        refused_for_the_folder(&bridge.opened()[0].1, "relative");
        assert_eq!(link.intents().len(), sent);
    }

    /// Broken, a tmux session would start its own shell where tmux likes
    /// while the plugin believes its program runs in its folder.
    #[test]
    fn a_tmux_session_opens_nothing_for_a_plugin() {
        let link = connected(None, true);
        let (mut w, mut host, bridge, _) = session(&link);
        let sent = link.intents().len();
        bridge.open(1, Some("/tmp"), 0, w.id);
        w.on_wake(&mut host, Instant::now());
        assert!(matches!(
            bridge.opened().as_slice(),
            [(1, Err(PaneOpenError::Other(_)))]
        ));
        assert_eq!(link.intents().len(), sent);
    }

    /// Broken, a plugin's own program (a path of this computer) would be
    /// sent to a session on another computer, or refused in a tmux
    /// session's window, instead of opening in a new window here; or in a
    /// session of this computer it would leave the window it was asked for.
    #[test]
    fn a_plugins_own_program_never_goes_to_another_computer() {
        for (alias, tmux) in [(Some("me@build-box"), false), (None, true)] {
            let link = connected(alias, tmux);
            let (mut w, _, bridge, _) = session(&link);
            let sent = link.intents().len();
            let mut shell = Shell::default();
            for (token, placement) in [(1, 0), (2, 1), (3, 2), (4, 3)] {
                bridge.open_own(token, placement, w.id);
            }
            w.on_wake(&mut shell, Instant::now());
            assert_eq!(link.intents().len(), sent, "{alias:?}: nothing was sent");
            assert_eq!(shell.windows.len(), 4, "{alias:?}: a new window each");
            for r in &shell.windows {
                assert_eq!(r.command, [OWN, "screen"].map(std::ffi::OsString::from));
            }
            // A shell that opens the window itself answers later.
            bridge.opened();
            shell.takes = true;
            bridge.open_own(5, 0, w.id);
            w.on_wake(&mut shell, Instant::now());
            assert!(bridge.opened().is_empty());
            assert_eq!(shell.windows.len(), 4);
        }
        // This computer's own daemon: a tab of the same window.
        let link = connected(None, false);
        let (mut w, mut host, bridge, _) = session(&link);
        bridge.open_own(1, 0, w.id);
        w.on_wake(&mut host, Instant::now());
        match link.intents().last() {
            Some(Intent::NewTab(l)) => assert_eq!(
                l.argv.as_deref(),
                Some([OWN, "screen"].map(str::to_owned).as_slice())
            ),
            other => panic!("{other:?}"),
        }
    }

    /// The report of a pane's folder a shell writes, for `folder`.
    fn report(host: &str, folder: &std::path::Path) -> Vec<u8> {
        let mut p = folder.to_string_lossy().replace('\\', "/");
        if !p.starts_with('/') {
            p.insert(0, '/');
        }
        format!("\x1b]7;file://{host}{p}\x07").into_bytes()
    }

    /// Broken, a pane whose `ssh` session reports a folder of the other
    /// computer would look like one of the same path here, and git would
    /// be run in it; or a folder that is here would not be found.
    #[test]
    fn a_panes_folder_counts_only_when_its_report_names_this_computer() {
        use crate::plugins::{PaneAccess as _, PaneFolder};
        let (mut w, _bridge, _, _) = local();
        let mut shell = Shell::default();
        w.on_wake(&mut shell, Instant::now());
        let access = w.process_state().plugin_panes();
        let pane = w.focused_pane();
        assert_eq!(access.pane_folder(pane), Some(PaneFolder::Unknown));
        assert_eq!(access.pane_folder(PaneId(u64::MAX)), None);
        let dir = std::env::temp_dir();
        let feed = |w: &TerminalWindow, host: &str, folder: &std::path::Path| {
            w.pane().lock().advance(&report(host, folder));
        };
        for host in ["", "localhost"] {
            feed(&w, host, &dir);
            match access.pane_folder(pane) {
                Some(PaneFolder::Here(p)) => assert!(p.is_dir(), "{}", p.display()),
                other => panic!("{host:?}: {other:?}"),
            }
        }
        feed(&w, "another-computer.example", &dir);
        assert_eq!(access.pane_folder(pane), Some(PaneFolder::Elsewhere));
        feed(&w, "", &dir.join("no-such-folder-for-this-test"));
        assert_eq!(access.pane_folder(pane), Some(PaneFolder::Elsewhere));
    }

    /// Broken, a pane of a session on another computer whose shell names
    /// no host in its report would be taken for one of this computer.
    #[test]
    fn a_session_panes_folder_is_not_taken_for_one_of_this_computer() {
        use crate::plugins::{PaneAccess as _, PaneFolder};
        let link = connected(Some("me@build-box"), false);
        let (w, _host, _bridge, _) = session(&link);
        let access = w.process_state().plugin_panes();
        let pane = w.focused_pane();
        w.pane().lock().advance(&report("", &std::env::temp_dir()));
        assert!(
            !matches!(access.pane_folder(pane), Some(PaneFolder::Here(_))),
            "{:?}",
            access.pane_folder(pane)
        );
    }
}
