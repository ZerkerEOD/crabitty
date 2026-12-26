//! A window with a plugin host, end to end against a fake bridge
//! (`docs/specs/plugins.md` 4.1, 4.8, 5.4, 6.4 to 6.6, 9.1 to 9.5): the
//! host starts after the first frame, contributions enter and leave the
//! registry, keymap, menus, profiles, status and settings live, key
//! bindings to plugin actions are inert until the index is read, plugin
//! actions and requests flow both ways, and `[plugins]` changes apply
//! without a restart.
//!
//! This binary records `first_frame_presented` for the whole process; the
//! start-up order (nothing before it) is `tests/plugins_startup.rs`.

mod support;

use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_config::{ActionRef, Config, ReloadEvent};
use crabitty_core::action::{Category, Entry};
use crabitty_core::layout::PaneId;
use crabitty_core::plugins::{
    BridgeError, BridgeFactory, BridgeStart, Contributions, CoreEvent, Invocation,
    MenuContribution, MenuPlace, PaneAccess, Permission, PermissionHow, PluginBridge, PluginDetail,
    PluginRequest, PluginSetting, PluginSettingKind, PluginSettingsPage, PluginState,
    PluginSummary, PluginsConfig, ProfileContribution, StartWhen, StartupBand, StatusSegment, Tone,
    UiEvent,
};
use crabitty_core::views::{Hit, Hits, ViewAnswer, ViewRequest, ViewStart};
use crabitty_core::{ConfirmRequest, InputEvent, KeyInput, MenuItem, MouseInput, MouseInputKind};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton, NamedKey};
use support::{Harness, config};

const ID: &str = "com.example.demo";

fn greet() -> ActionRef {
    ActionRef::parse("com.example.demo.greet").unwrap()
}

// ------------------------------------------------------------ fake host

/// What the fake host saw and holds.
#[derive(Default)]
struct Fake {
    created: usize,
    started: usize,
    shut_down: usize,
    waker: Option<Arc<dyn crabitty_core::Waker>>,
    panes: Option<Arc<dyn PaneAccess>>,
    /// The contributions of the plugin while enabled.
    full: Contributions,
    enabled: bool,
    generation: u64,
    current: Arc<Contributions>,
    requests: Vec<PluginRequest>,
    actions: Vec<(ActionRef, Invocation)>,
    set_enabled: Vec<(String, bool)>,
    ui: Vec<(String, UiEvent)>,
    core: Vec<CoreEvent>,
    configured: Vec<PluginsConfig>,
    opened: Vec<(String, u64, Result<PaneId, String>)>,
    views: Vec<(String, String, u64, ViewRequest)>,
}

type Shared = Arc<Mutex<Fake>>;

impl Fake {
    /// The host read its index: publishes the contributions.
    fn publish(&mut self) {
        self.generation += 1;
        let mut c = if self.enabled {
            self.full.clone()
        } else {
            Contributions::default()
        };
        c.generation = self.generation;
        self.current = Arc::new(c);
        self.requests.push(PluginRequest::ContributionsChanged);
        if let Some(w) = &self.waker {
            w.wake();
        }
    }

    fn request(&mut self, r: PluginRequest) {
        self.requests.push(r);
        if let Some(w) = &self.waker {
            w.wake();
        }
    }
}

struct FakeBridge(Shared);

impl PluginBridge for FakeBridge {
    fn start(&mut self, start: BridgeStart) -> Result<(), BridgeError> {
        assert!(crabitty_core::trace::first_frame_presented());
        let mut f = self.0.lock().unwrap();
        f.started += 1;
        f.waker = Some(start.waker);
        f.panes = Some(start.panes);
        Ok(())
    }
    fn contributions(&self) -> Arc<Contributions> {
        self.0.lock().unwrap().current.clone()
    }
    fn run_action(
        &mut self,
        action: &ActionRef,
        context: Invocation,
    ) -> Result<(), crabitty_core::action::ActionError> {
        self.0
            .lock()
            .unwrap()
            .actions
            .push((action.clone(), context));
        Ok(())
    }
    fn ui_event(&mut self, plugin: &str, event: UiEvent) {
        self.0.lock().unwrap().ui.push((plugin.to_owned(), event));
    }
    fn core_event(&mut self, event: CoreEvent) {
        self.0.lock().unwrap().core.push(event);
    }
    fn set_enabled(&mut self, plugin: &str, enabled: bool) {
        let mut f = self.0.lock().unwrap();
        f.set_enabled.push((plugin.to_owned(), enabled));
        if plugin == ID {
            f.enabled = enabled;
            f.publish();
        }
    }
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        std::mem::take(&mut self.0.lock().unwrap().requests)
    }
    fn shutdown(&mut self) {
        self.0.lock().unwrap().shut_down += 1;
    }
    fn configure(&mut self, config: &PluginsConfig) {
        self.0.lock().unwrap().configured.push(config.clone());
    }
    fn pane_opened(
        &mut self,
        plugin: &str,
        token: u64,
        result: Result<PaneId, crabitty_core::plugins::PaneOpenError>,
    ) {
        self.0.lock().unwrap().opened.push((
            plugin.to_owned(),
            token,
            result.map_err(|e| e.to_string()),
        ));
    }
    fn view_request(
        &self,
        plugin: &str,
        view: &str,
        id: u64,
        request: ViewRequest,
    ) -> Option<ViewAnswer> {
        self.0.lock().unwrap().views.push((
            plugin.to_owned(),
            view.to_owned(),
            id,
            request.clone(),
        ));
        // The view `now` is answered at once, the others later.
        (view == "now")
            .then(|| crabitty_core::plugins::view_failure(&request, "no such view"))
            .flatten()
    }
}

struct FakeFactory(Shared);

impl BridgeFactory for FakeFactory {
    fn create(&self, config: &PluginsConfig) -> Box<dyn PluginBridge> {
        let mut f = self.0.lock().unwrap();
        f.created += 1;
        f.enabled = !config.plugins.disabled.iter().any(|d| d == ID);
        Box::new(FakeBridge(self.0.clone()))
    }
}

fn contributions() -> Contributions {
    let mut palette = Entry::new(greet(), "Demo: Greet", Category::Plugin);
    palette.keywords = Cow::Borrowed("Demo");
    Contributions {
        generation: 0,
        palette: vec![palette],
        keybinds: vec![
            ("ctrl+shift+g".into(), greet()),
            // Taken by a built-in default (copy): skipped, never stolen.
            ("ctrl+shift+c".into(), greet()),
        ],
        menus: vec![MenuContribution {
            place: MenuPlace::Context,
            label: "Greet here".into(),
            action: greet(),
            plugin: ID.into(),
        }],
        status: vec![StatusSegment {
            plugin: ID.into(),
            item: "count".into(),
            window: None,
            text: "3 failed".into(),
            tooltip: None,
            action: Some(greet()),
            tone: Tone::Warning,
            right: true,
            priority: 0,
            icon: None,
            short: None,
        }],
        profiles: vec![ProfileContribution {
            id: format!("{ID}/box"),
            title: "Demo: box".into(),
            argv: vec!["/bin/echo".into(), "hi".into()],
            cwd: None,
            env: Vec::new(),
            theme: None,
            keywords: String::new(),
            ssh: None,
        }],
        plugins: vec![PluginSummary {
            id: ID.into(),
            name: "Demo".into(),
            version: "1.0.0".into(),
            trust: "unsigned",
            untrusted: true,
            state: PluginState::Idle,
            high_risk_active: false,
            high_risk_capability: None,
        }],
        details: vec![PluginDetail {
            id: ID.into(),
            part_of: None,
            gui: true,
            daemon: false,
            starts: vec![StartWhen::Command],
            at_startup: StartupBand::NotAtStartup,
            ran_this_session: false,
            startup_pending: false,
            permissions: Vec::new(),
            problems: Vec::new(),
        }],
        settings: vec![PluginSettingsPage {
            plugin: ID.into(),
            name: "Demo".into(),
            settings: vec![PluginSetting {
                key: "label".into(),
                title: "Label".into(),
                description: "Shown in the status item.".into(),
                kind: PluginSettingKind::String,
                default: "\"Failed\"".into(),
            }],
        }],
        uri_schemes: Vec::new(),
    }
}

/// A window with the fake host's factory, first frame presented and the
/// host started (index not read yet).
fn started(cfg: Config) -> (Harness, Shared) {
    let shared: Shared = Arc::new(Mutex::new(Fake {
        full: contributions(),
        ..Fake::default()
    }));
    let mut h = Harness::with_config(40, 6, cfg);
    h.window
        .process_state()
        .set_plugin_factory(Arc::new(FakeFactory(shared.clone())));
    crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "test");
    h.render();
    h.window.first_frame_presented(&mut h.host);
    (h, shared)
}

fn key(h: &mut Harness, k: Key, mods: Modifiers, text: &str) {
    h.send(InputEvent::Key(KeyInput {
        event: KeyEvent {
            key: k,
            mods,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: text.to_owned(),
        },
        physical: None,
    }));
}

fn cs() -> Modifiers {
    Modifiers::CTRL | Modifiers::SHIFT
}

fn reload(h: &mut Harness, cfg: Config) {
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(cfg),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
    h.wake();
}

fn context_menu(h: &mut Harness) -> Vec<String> {
    let (x, y) = h.cell_center(2, 2);
    h.send(InputEvent::Mouse(MouseInput {
        kind: MouseInputKind::Press(MouseButton::Right),
        x,
        y,
        mods: Modifiers::NONE,
        clicks: 1,
    }));
    h.host
        .menus
        .last()
        .map(|m| {
            m.iter()
                .filter_map(|i| match i {
                    MenuItem::Action { label, .. } => Some(label.clone()),
                    MenuItem::Separator => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn has_plugin_palette_entry(h: &Harness) -> bool {
    h.window
        .registry()
        .plugin_entries()
        .iter()
        .any(|e| e.action == greet())
}

// ---------------------------------------------------------------- tests

#[test]
fn contributions_enter_and_leave_live_and_bindings_wait_for_the_index() {
    let mut cfg = config();
    cfg.keybinds.insert("ctrl+shift+y".into(), greet());
    let (mut h, f) = started(cfg.clone());
    {
        let f = f.lock().unwrap();
        assert_eq!(
            (f.created, f.started),
            (1, 1),
            "started after the first frame"
        );
        assert_eq!(f.configured.len(), 1, "configured at start");
    }
    // Index not read: the user's binding is inert (no warning, nothing to
    // the program, nothing run).
    assert!(!h.window.plugins_known());
    assert_eq!(h.window.banner(), None);
    key(&mut h, Key::Char('y'), cs(), "Y");
    assert!(h.written().is_empty());
    assert!(f.lock().unwrap().actions.is_empty());

    // The host reads its index and publishes.
    f.lock().unwrap().publish();
    h.wake();
    assert!(h.window.plugins_known());
    assert!(has_plugin_palette_entry(&h));
    // The user's binding now runs the action, with the invocation context.
    key(&mut h, Key::Char('y'), cs(), "Y");
    // The plugin's default chord too; a chord a built-in has is skipped.
    key(&mut h, Key::Char('g'), cs(), "G");
    {
        let f = f.lock().unwrap();
        assert_eq!(f.actions.len(), 2, "{:?}", f.actions);
        assert_eq!(f.actions[0].0, greet());
        assert_eq!(f.actions[0].1.window, Some(h.window.id()));
        assert_eq!(f.actions[0].1.pane, Some(h.window.focused_pane()));
    }
    assert!(
        h.window
            .skipped_plugin_chords()
            .iter()
            .any(|(c, _)| c == "ctrl+shift+c")
    );
    assert!(
        h.written().is_empty(),
        "plugin chords never reach the program"
    );
    // Menus, status, profiles, palette.
    assert!(context_menu(&mut h).contains(&"Demo: Greet here".to_owned()));
    assert_eq!(h.window.plugin_status().len(), 1);
    assert!(
        h.window
            .profile_entries()
            .iter()
            .any(|e| e.id == "com.example.demo/box")
    );
    // The palette runs it like any action.
    h.window
        .perform(&mut h.host, &greet())
        .expect("plugin action runs");
    assert_eq!(f.lock().unwrap().actions.len(), 3);

    // Disable live through the config file's `plugins.disabled`.
    let mut off = cfg.clone();
    off.plugins.disabled = vec![ID.into()];
    reload(&mut h, off);
    {
        let f = f.lock().unwrap();
        assert_eq!(f.set_enabled, [(ID.to_owned(), false)]);
        assert_eq!(f.created, 1, "no restart");
        assert_eq!(f.configured.last().unwrap().plugins.disabled, [ID]);
    }
    assert!(!has_plugin_palette_entry(&h));
    // The plugin's status item stays for the settle time (a second), so
    // one that comes and goes does not flicker; then it is gone.
    h.window.on_wake(
        &mut h.host,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    );
    assert!(h.window.plugin_status().is_empty());
    assert!(
        !h.window
            .profile_entries()
            .iter()
            .any(|e| e.id.starts_with(ID))
    );
    assert!(!context_menu(&mut h).iter().any(|l| l.starts_with("Demo")));
    // The index is known, so the user's binding to a disabled plugin is
    // reported, and both chords now go to the program.
    assert!(
        h.window
            .banner()
            .is_some_and(|b| b.contains("ctrl+shift+y")),
        "{:?}",
        h.window.banner()
    );
    let before = f.lock().unwrap().actions.len();
    key(&mut h, Key::Char('g'), cs(), "G");
    assert_eq!(f.lock().unwrap().actions.len(), before);
    assert!(!h.written().is_empty(), "the chord reached the program");
    assert!(h.window.perform(&mut h.host, &greet()).is_err());

    // Enable again.
    reload(&mut h, cfg.clone());
    assert_eq!(
        f.lock().unwrap().set_enabled.last(),
        Some(&(ID.to_owned(), true))
    );
    assert!(has_plugin_palette_entry(&h));
    key(&mut h, Key::Char('g'), cs(), "G");
    assert_eq!(f.lock().unwrap().actions.len(), before + 1);
    assert!(h.written().is_empty());

    // `plugins.enabled = false` stops the host; contributions vanish;
    // `true` starts a new one.
    let mut none = cfg.clone();
    none.plugins.enabled = false;
    reload(&mut h, none);
    assert_eq!(f.lock().unwrap().shut_down, 1);
    assert!(!h.window.process_state().has_plugin_bridge());
    assert!(!has_plugin_palette_entry(&h));
    assert!(!h.window.plugins_known());
    reload(&mut h, cfg);
    assert_eq!(f.lock().unwrap().created, 2);
    f.lock().unwrap().publish();
    h.wake();
    assert!(has_plugin_palette_entry(&h));
}

#[test]
fn plugin_settings_reach_the_host_and_the_settings_model() {
    let mut cfg = config();
    let (mut h, f) = started(cfg.clone());
    f.lock().unwrap().publish();
    h.wake();
    // A changed table reaches the host live.
    cfg = crabitty_config::parse_str(
        "[plugin.\"com.example.demo\"]\nlabel = \"Broken\"\n",
        crabitty_config::Layer::User,
    )
    .unwrap()
    .config;
    let mut with = config();
    with.plugin = cfg.plugin.clone();
    reload(&mut h, with.clone());
    let last = f.lock().unwrap().configured.last().cloned().unwrap();
    assert_eq!(last.tables, with.plugin);
    // The page and its effective value.
    let pages = h.window.plugin_contributions().settings.clone();
    let (values, problems) =
        crabitty_core::plugins::effective_settings(&pages[0], with.plugin.get(ID));
    assert_eq!(
        values,
        [(
            "label".to_owned(),
            crabitty_config::plugin::PluginValue::String("Broken".into())
        )]
    );
    assert!(problems.is_empty());
    let model = crabitty_core::settings::SettingsModel::build_with_plugins(
        &with,
        &Default::default(),
        &pages,
    );
    let row = model
        .row("plugin.com.example.demo.label")
        .expect("plugin row");
    assert_eq!(row.plugin(), Some(ID));
    // Shown in the plugin's card: a plugin name, no page in the list.
    assert_eq!(model.plugin_page_title(row.page), Some("Demo"));
    assert!(!model.pages().iter().any(|p| p.id.starts_with("plugin:")));
}

/// The details the host publishes reach the window unchanged, and the
/// page's sentences come from them: parts, hosts, permissions.
#[test]
fn details_carry_parts_hosts_and_permissions() {
    use crabitty_core::plugin_ui::{activity_text, background_line, permission_caption};
    let (mut h, shared) = started(config());
    {
        let mut f = shared.lock().unwrap();
        let whole = f.full.details[0].clone();
        let mut part = whole.clone();
        part.id = "com.example.demo-daemon".into();
        part.part_of = Some(ID.into());
        part.gui = true;
        part.daemon = true;
        part.starts = vec![StartWhen::Session];
        part.permissions = vec![
            Permission {
                capability: "terminal.info".into(),
                how: PermissionHow::Bundled,
                revocable: false,
            },
            Permission {
                capability: "ui.notify".into(),
                how: PermissionHow::Stored {
                    at_ms: Some(1_794_821_400_000),
                },
                revocable: true,
            },
        ];
        let mut summary = f.full.plugins[0].clone();
        summary.id = part.id.clone();
        summary.trust = "bundled";
        f.full.plugins.push(summary);
        f.full.details = vec![whole, part];
    }
    shared.lock().unwrap().publish();
    h.wake();
    let c = h.window.plugin_contributions();
    assert_eq!(c.details, shared.lock().unwrap().full.details);
    let (summary, part) = (&c.plugins[1], &c.details[1]);
    assert_eq!(part.part_of.as_deref(), Some(ID));
    assert_eq!(
        activity_text(summary, part),
        "Starts when needed: when a session starts or is attached"
    );
    assert_eq!(
        background_line(part).as_deref(),
        Some("Also runs in the session daemon, for your sessions.")
    );
    let captions: Vec<String> = part
        .permissions
        .iter()
        .map(|p| permission_caption(&p.how))
        .collect();
    assert_eq!(
        captions,
        [
            format!("Comes with {}", crabitty_brand::PRODUCT_NAME),
            "Allowed when installed".to_owned()
        ]
    );
    assert!(part.permissions[1].revocable && !part.permissions[0].revocable);
    assert_eq!(background_line(&c.details[0]), None);
}

/// A plugin that runs only in the session daemon has its settings in the
/// model like any other, and says where it runs.
#[test]
fn a_plugin_that_cannot_run_here_still_publishes_its_settings() {
    let cfg = config();
    let (mut h, shared) = started(cfg.clone());
    {
        let mut f = shared.lock().unwrap();
        f.full.plugins[0].state = PluginState::Unavailable("runs only in session daemons".into());
        f.full.details[0].gui = false;
        f.full.details[0].daemon = true;
        // Not usable here: nothing it contributes to the window.
        f.full.palette.clear();
        f.full.keybinds.clear();
        f.full.menus.clear();
        f.full.status.clear();
        f.full.profiles.clear();
    }
    shared.lock().unwrap().publish();
    h.wake();
    let c = h.window.plugin_contributions();
    assert_eq!(
        crabitty_core::plugin_ui::activity_text(&c.plugins[0], &c.details[0]),
        "Runs in the session daemon"
    );
    let pages = c.settings.clone();
    assert_eq!(pages.len(), 1);
    let model = crabitty_core::settings::SettingsModel::build_with_plugins(
        &cfg,
        &Default::default(),
        &pages,
    );
    let row = model
        .row("plugin.com.example.demo.label")
        .expect("the row of a plugin that runs elsewhere");
    assert_eq!(row.plugin(), Some(ID));
    assert!(row.editable);
}

#[test]
fn requests_are_applied_and_answered() {
    let mut cfg = config();
    cfg.notifications.when = crabitty_config::model::NotifyWhen::Always;
    let (mut h, f) = started(cfg);
    f.lock().unwrap().publish();
    h.wake();

    // Notification through the core's policy, attributed.
    f.lock().unwrap().request(PluginRequest::Notify {
        plugin: ID.into(),
        title: "Hello".into(),
        body: "world".into(),
        urgency: 2,
    });
    h.wake();
    let n = h.host.shown.last().expect("shown").clone();
    assert_eq!(n.title, "Hello");
    assert!(n.body.contains("from Demo"), "{}", n.body);
    assert_eq!(n.urgency, Some(2));

    // Confirm: native dialog, answer back to the plugin.
    h.host.confirm_answer = true;
    f.lock().unwrap().request(PluginRequest::Confirm {
        plugin: ID.into(),
        prompt: 7,
        window: None,
        request: ConfirmRequest {
            title: "Delete host?".into(),
            detail: "x".into(),
            accept: "Delete".into(),
            destructive: true,
        },
    });
    h.wake();
    let (id, req) = h.host.confirms.last().unwrap().clone();
    // Host-drawn attribution heading; the plugin's title in the body.
    assert_eq!(req.title, "Demo (unsigned plugin) asks");
    assert!(req.detail.starts_with("Delete host?"), "{}", req.detail);
    h.window.answer_prompt(&mut h.host, id, true);
    assert_eq!(
        f.lock().unwrap().ui.last(),
        Some(&(ID.to_owned(), UiEvent::Confirmed(7, true)))
    );

    // Text prompt in the palette; typed text comes back.
    f.lock().unwrap().request(PluginRequest::TextPrompt {
        plugin: ID.into(),
        prompt: 8,
        window: None,
        label: "Name".into(),
        initial: "a".into(),
        secret: false,
    });
    h.wake();
    assert!(h.window.palette_open());
    h.window.arm_plugin_prompt();
    key(&mut h, Key::Char('b'), Modifiers::NONE, "b");
    key(&mut h, Key::Named(NamedKey::Enter), Modifiers::NONE, "");
    assert_eq!(
        f.lock().unwrap().ui.last(),
        Some(&(ID.to_owned(), UiEvent::Text(8, "ab".into())))
    );
    assert!(!h.window.palette_open());

    // Escape cancels a prompt.
    f.lock().unwrap().request(PluginRequest::TextPrompt {
        plugin: ID.into(),
        prompt: 9,
        window: None,
        label: "Secret".into(),
        initial: "ignored".into(),
        secret: true,
    });
    h.wake();
    assert_eq!(
        h.window.palette().unwrap().query,
        "",
        "no initial text for secrets"
    );
    h.window.arm_plugin_prompt();
    key(&mut h, Key::Named(NamedKey::Escape), Modifiers::NONE, "");
    assert_eq!(
        f.lock().unwrap().ui.last(),
        Some(&(ID.to_owned(), UiEvent::Cancelled(9)))
    );

    // Pick: the item id comes back, never an index or a title.
    f.lock().unwrap().request(PluginRequest::Pick {
        plugin: ID.into(),
        prompt: 10,
        window: None,
        items: vec![
            ("host-a".into(), "Alpha".into(), None, String::new()),
            (
                "host-b".into(),
                "Beta".into(),
                Some("prod".into()),
                String::new(),
            ),
        ],
    });
    h.wake();
    h.window.arm_plugin_prompt();
    for c in "beta".chars() {
        key(&mut h, Key::Char(c), Modifiers::NONE, &c.to_string());
    }
    key(&mut h, Key::Named(NamedKey::Enter), Modifiers::NONE, "");
    assert_eq!(
        f.lock().unwrap().ui.last(),
        Some(&(ID.to_owned(), UiEvent::Picked(10, "host-b".into())))
    );

    // Typed text is written literally.
    let pane = h.window.focused_pane();
    f.lock().unwrap().request(PluginRequest::SendText {
        plugin: ID.into(),
        pane,
        text: "ls\r".into(),
        paste: false,
        reply: None,
    });
    h.wake();
    assert_eq!(h.written(), b"ls\r");
    assert!(h.window.plugin_wrote_to(pane, Instant::now()), "indicator");

    // A multi-line paste without bracketed paste asks first.
    h.host.confirms.clear();
    f.lock().unwrap().request(PluginRequest::SendText {
        plugin: ID.into(),
        pane,
        text: "a\nb".into(),
        paste: true,
        reply: None,
    });
    h.wake();
    assert!(h.written().is_empty(), "nothing before the answer");
    let (id, req) = h.host.confirms.last().unwrap().clone();
    assert!(req.title.contains("Paste"));
    h.window.answer_prompt(&mut h.host, id, true);
    assert_eq!(h.written(), b"a\rb");

    // Clipboard, problems, panels without support, file dialogs.
    f.lock()
        .unwrap()
        .request(PluginRequest::SetClipboard("copied".into()));
    f.lock().unwrap().request(PluginRequest::ChooseFile {
        plugin: ID.into(),
        prompt: 11,
        save: true,
        title: "Export".into(),
        suggested: None,
    });
    f.lock().unwrap().request(PluginRequest::Problem {
        plugin: ID.into(),
        message: "run-action took too long".into(),
    });
    h.wake();
    assert_eq!(h.host.clipboard.last().unwrap().1, "copied");
    assert!(
        f.lock()
            .unwrap()
            .ui
            .contains(&(ID.to_owned(), UiEvent::Cancelled(11))),
        "no file dialog in this host: cancelled"
    );
    assert_eq!(
        h.window.banner(),
        Some("Demo stopped: run-action took too long")
    );
}

#[test]
fn panes_open_for_plugins_and_events_reach_the_host() {
    let (mut h, f) = started(config());
    let spawned = support::record_spawns(&mut h.window, h.waker.clone());
    f.lock().unwrap().publish();
    h.wake();
    {
        let f = f.lock().unwrap();
        assert!(
            f.core
                .iter()
                .any(|e| matches!(e, CoreEvent::PaneOpened { .. })),
            "{:?}",
            f.core
        );
    }
    f.lock().unwrap().request(PluginRequest::OpenPane {
        plugin: ID.into(),
        token: 5,
        profile: None,
        argv: Some(vec!["ssh".into(), "--".into(), "box".into()]),
        cwd: None,
        window: None,
        placement: 0,
        own: false,
    });
    h.wake();
    let opened = f.lock().unwrap().opened.clone();
    let (_, token, result) = opened.last().unwrap().clone();
    assert_eq!(token, 5);
    let pane = result.expect("a tab opened");
    assert_eq!(h.window.focused_pane(), pane);
    assert_eq!(
        spawned.lock().unwrap()[0].request.command,
        ["ssh", "--", "box"].map(std::ffi::OsString::from)
    );
    // The pane registry sees it; the host is told.
    h.wake();
    let access = f.lock().unwrap().panes.clone().unwrap();
    assert!(access.panes().iter().any(|p| p.pane == pane && p.focused));
    // A bell reaches the host.
    spawned.lock().unwrap()[0].input.feed(b"\x07");
    h.wake();
    assert!(f.lock().unwrap().core.contains(&CoreEvent::Bell(pane)));
    // A closed pane is reported.
    h.window
        .perform(&mut h.host, &ActionRef::parse("close_pane").unwrap())
        .unwrap();
    h.wake();
    assert!(
        f.lock()
            .unwrap()
            .core
            .contains(&CoreEvent::PaneClosed(pane))
    );
}

// ------------------------------------------------------------ who and where

/// The capture events of the window's command log since the last call.
fn captured(h: &Harness) -> Vec<crabitty_core::plugins::CaptureEvent> {
    h.window.command_log().drain_capture().events
}

/// The `begin` and `end` of the captured events, in order.
fn begins_and_ends(
    events: &[crabitty_core::plugins::CaptureEvent],
) -> (
    Vec<crabitty_core::plugins::CommandStart>,
    Vec<crabitty_core::events::CommandRecord>,
) {
    use crabitty_core::plugins::CaptureEvent as C;
    let mut b = Vec::new();
    let mut e = Vec::new();
    for x in events {
        match x {
            C::Begin(s) => b.push((**s).clone()),
            C::End(r) => e.push((**r).clone()),
            _ => {}
        }
    }
    (b, e)
}

#[test]
fn command_record_carries_the_host_the_shell_reported() {
    let (mut h, _f) = started(config());
    h.window.command_log().attach();
    h.output(b"\x1b]7;file://web1.example/srv/app\x07");
    h.output(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
    let (b, e) = begins_and_ends(&captured(&h));
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(b[0].facts.host.as_deref(), Some("web1.example"));
    assert_eq!(b[0].cwd.as_deref(), Some("/srv/app"), "the path, as before");
    assert_eq!(b[0].facts.cmd, 1);
    assert!(b[0].facts.capture > 0);
    assert_eq!(
        b[0].facts.user,
        crabitty_core::elevation::local_account(),
        "the account that owns the pane"
    );
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!(e[0].facts, b[0].facts, "the end names the same command");
    assert_eq!(
        e[0].outcome.state,
        crabitty_core::events::EndState::Finished
    );
    assert_eq!(e[0].exit_code, Some(0));
    // The 1.0 log has the record too, with its facts.
    let old = h.window.command_log().drain();
    let host = old.iter().find_map(|x| match x {
        crabitty_core::events::CommandEvent::Finished(r) => r.facts.host.clone(),
        crabitty_core::events::CommandEvent::Gap { .. } => None,
    });
    assert_eq!(host.as_deref(), Some("web1.example"));
    // A second command counts on.
    h.output(b"\x1b]133;A\x07$ \x1b]133;B\x07pwd\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
    let (b, _) = begins_and_ends(&captured(&h));
    assert_eq!(b[0].facts.cmd, 2);
    assert_eq!(b[0].facts.host.as_deref(), Some("web1.example"));
}

#[test]
fn profile_known_for_panes_opened_before_the_plugin() {
    let mut cfg = config();
    cfg.profile.insert(
        "work".into(),
        crabitty_config::model::Profile {
            title: Some("Work".into()),
            program: Some("/bin/sh".into()),
            ..Default::default()
        },
    );
    let shared: Shared = Arc::new(Mutex::new(Fake {
        full: contributions(),
        ..Fake::default()
    }));
    let mut h = Harness::with_config(40, 6, cfg);
    let spawned = support::record_spawns(&mut h.window, h.waker.clone());
    // The pane opens before the plugin host starts.
    h.window
        .perform(&mut h.host, &ActionRef::parse("new_tab:work").unwrap())
        .unwrap();
    let pane = h.window.focused_pane();
    assert_eq!(h.window.pane_profile(pane), Some("work"));
    h.window
        .process_state()
        .set_plugin_factory(Arc::new(FakeFactory(shared.clone())));
    crabitty_core::trace::mark_at(crabitty_core::trace::FIRST_FRAME_MARK, 1, "test");
    h.render();
    h.window.first_frame_presented(&mut h.host);
    assert!(
        shared.lock().unwrap().started > 0,
        "the host started after the pane"
    );
    h.window.command_log().attach();
    spawned.lock().unwrap()[0]
        .input
        .feed(b"\x1b]133;A\x07$ \x1b]133;B\x07id\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
    h.wake();
    let (b, e) = begins_and_ends(&captured(&h));
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(b[0].pane, pane);
    assert_eq!(b[0].facts.profile.as_deref(), Some("work"));
    assert_eq!(e[0].facts.profile.as_deref(), Some("work"));
}

#[test]
fn titles_as_known_at_command_start() {
    let (mut h, _f) = started(config());
    h.window.command_log().attach();
    let tab = h.window.active_tab();
    h.output(b"\x1b]2;deploy box\x07\x1b]133;A\x07$ \x1b]133;B\x07make\r\n");
    let tab_before = h.window.tab_title(tab);
    let window_before = h.host.titles.last().cloned();
    assert!(tab_before.is_some() && window_before.is_some());
    h.output(b"\x1b]133;C\x07");
    // The program renames itself while it runs; the record keeps the
    // titles of its start.
    h.output(b"\x1b]2;something else\x07\x1b]133;D;2\x07");
    let (b, e) = begins_and_ends(&captured(&h));
    assert_eq!(b[0].facts.tab_title, tab_before);
    assert_eq!(b[0].facts.window_title, window_before);
    assert_eq!(e[0].facts.tab_title, tab_before);
    assert_eq!(e[0].exit_code, Some(2));
    assert_ne!(
        h.window.tab_title(tab),
        tab_before,
        "the tab title moved on"
    );
    assert!(b[0].facts.cols > 0 && b[0].facts.rows > 0);
}

#[test]
fn a_superseded_command_and_an_exited_pane_end_their_commands() {
    use crabitty_core::events::EndState;
    let (mut h, _f) = started(config());
    h.window.command_log().attach();
    // A start without an end mark, then the next prompt: superseded.
    h.output(b"\x1b]133;A\x07$ \x1b]133;B\x07sleep 1\r\n\x1b]133;C\x07");
    h.output(b"\x1b]133;A\x07$ ");
    // A start, then another start without a prompt between: superseded
    // too; B alone changes nothing.
    h.output(b"\x1b]133;B\x07vi\r\n\x1b]133;C\x07");
    h.output(b"\x1b]133;B\x07\x1b]133;C\x07");
    let (b, e) = begins_and_ends(&captured(&h));
    assert_eq!(b.len(), 3, "{b:?}");
    assert_eq!(e.len(), 2, "{e:?}");
    assert!(e.iter().all(|r| r.outcome.state == EndState::Superseded));
    assert!(e.iter().all(|r| r.exit_code.is_none()));
    assert_eq!(e[0].facts.capture, b[0].facts.capture);
    assert_eq!(e[1].facts.capture, b[1].facts.capture);
    assert_eq!(e[0].command.as_deref(), Some("sleep 1"));
    // No 1.0 record for them: `command-finished` stays as it was.
    assert!(
        !h.window
            .command_log()
            .drain()
            .iter()
            .any(|x| matches!(x, crabitty_core::events::CommandEvent::Finished(_)))
    );
    // The program of the pane ends while the third command runs.
    h.input.post(crabitty_core::PaneEvent::Exited(None));
    h.wake();
    let (b2, e2) = begins_and_ends(&captured(&h));
    assert!(b2.is_empty());
    assert_eq!(e2.len(), 1, "{e2:?}");
    assert_eq!(e2[0].outcome.state, EndState::PaneExited);
    assert_eq!(e2[0].facts.capture, b[2].facts.capture);
}

#[test]
fn apply_reload_switches_and_configures() {
    let f: Shared = Arc::new(Mutex::new(Fake::default()));
    let mut bridge = FakeBridge(f.clone());
    let mut before = PluginsConfig::default();
    before.plugins.disabled = vec!["b.off".into(), "a.off".into(), "kept.off".into()];
    let mut after = PluginsConfig::default();
    after.plugins.disabled = vec![
        "kept.off".into(),
        "z.new".into(),
        "y.new".into(),
        "y.new".into(),
    ];
    let mut table = crabitty_config::plugin::PluginTable::default();
    table.0.insert(
        "mode".into(),
        crabitty_config::plugin::PluginValue::String("fast".into()),
    );
    after.tables.insert(ID.into(), table);
    crabitty_core::plugins::apply_reload(&mut bridge, &before, &after);
    {
        let f = f.lock().unwrap();
        // Switched on first, then off; each id once, in id order.
        assert_eq!(
            f.set_enabled,
            [
                ("a.off".to_owned(), true),
                ("b.off".to_owned(), true),
                ("y.new".to_owned(), false),
                ("z.new".to_owned(), false),
            ]
        );
        assert_eq!(f.configured, [after.clone()]);
        assert!(f.core.is_empty(), "no event: {:?}", f.core);
    }
    // The same config again: nothing to switch, the settings handed over.
    crabitty_core::plugins::apply_reload(&mut bridge, &after, &after);
    let f = f.lock().unwrap();
    assert_eq!(f.set_enabled.len(), 4);
    assert_eq!(f.configured.len(), 2);
}

/// Every row of the view tab's pane shown, its scrollback included.
fn view_text(h: &Harness) -> String {
    let (pane, _) = h.window.layout().panes[0];
    let t = h
        .window
        .pane_by_id(pane)
        .expect("the view tab's pane")
        .lock();
    let g = t.grid();
    let last = g.active_row_id(t.size().rows - 1).0;
    (g.oldest_row_id().0..=last)
        .filter_map(|r| {
            g.row_by_id(crabitty_vt_core::grid::RowId(r))
                .map(|r| r.text())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_view_request_round_trips_through_the_bridge() {
    let (mut h, f) = started(config());
    f.lock().unwrap().publish();
    h.wake();
    h.host.view_tabs = true;
    let open = |view: &str| PluginRequest::OpenView {
        plugin: ID.into(),
        view: view.into(),
        title: "Command History".into(),
        window: None,
        start: ViewStart::Search(String::new()),
    };
    f.lock().unwrap().request(open("history"));
    h.wake();
    // The tab opened and asked its first search.
    assert!(
        h.window
            .chrome_model()
            .tabs
            .iter()
            .any(|t| t.view && t.title == "Command History")
    );
    let (id, asked) = {
        let f = f.lock().unwrap();
        let (plugin, view, id, request) = f.views.last().cloned().expect("asked");
        assert_eq!((plugin.as_str(), view.as_str()), (ID, "history"));
        (id, request)
    };
    assert_eq!(
        asked,
        ViewRequest::Search {
            query: String::new(),
            next: None,
            max: 200,
        }
    );

    // The host's answer reaches the tab that asked, once.
    let hits = |title: &str| Hits {
        hits: vec![Hit {
            source: "s1".into(),
            title: title.into(),
            ..Hit::default()
        }],
        ..Hits::default()
    };
    let answer = |title: &str| PluginRequest::ViewAnswer {
        plugin: ID.into(),
        view: "history".into(),
        id,
        answer: ViewAnswer::Hits(Ok(hits(title))),
    };
    f.lock().unwrap().request(answer("make test"));
    h.wake();
    assert!(view_text(&h).contains("make test"), "{}", view_text(&h));
    f.lock().unwrap().request(answer("cargo build"));
    h.wake();
    let shown = view_text(&h);
    assert!(
        shown.contains("make test") && !shown.contains("cargo build"),
        "an answer nobody waits for is dropped: {shown}"
    );

    // An answer given at once reaches its tab at once; every request has
    // its own id, a notification too.
    f.lock().unwrap().request(open("now"));
    h.wake();
    h.window
        .perform(&mut h.host, &ActionRef::parse("close_tab").unwrap())
        .unwrap();
    let f = f.lock().unwrap();
    let ids: Vec<u64> = f.views.iter().map(|v| v.2).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "{ids:?}");
    let (_, view, _, last) = f.views.last().unwrap();
    assert_eq!((view.as_str(), last), ("now", &ViewRequest::Closed));
}

// ------------------------------------------------------------ captured output

struct NoReady;
impl crabitty_core::plugins::CaptureSink for NoReady {}

/// Capture switched on for the window's pane, with `head` and `tail`.
fn capture_on(h: &mut Harness, head: u32, tail: u32) -> Arc<crabitty_core::capture::PaneCapture> {
    use crabitty_core::capture::{CaptureHub, CaptureOptions};
    h.wake();
    let hub = CaptureHub::new(
        CaptureOptions {
            head_bytes: head,
            tail_bytes: tail,
            keep_fullscreen: false,
            unmarked: false,
        },
        Arc::new(NoReady),
    );
    let reg = h.window.process_state().plugin_panes();
    reg.capture_output(h.window.focused_pane(), Some(&hub))
        .expect("a window's own pane is captured")
}

/// Everything the pane's capture has, every command counted as begun.
fn take_all(c: &crabitty_core::capture::PaneCapture) -> crabitty_core::capture::Taken {
    let mut b = crabitty_core::capture::Budget {
        bytes: usize::MAX,
        events: 100_000,
    };
    c.take(&mut b, &|_| true, &mut || 1)
}

#[test]
fn a_commands_output_arrives_between_begin_and_end() {
    use crabitty_core::plugins::CaptureEvent as C;
    let (mut h, _f) = started(config());
    h.window.command_log().attach();
    let c = capture_on(&mut h, 64 * 1024, 4096);
    h.output(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07");
    h.output(b"a.txt\r\n\x1b[1mb.txt\x1b[m\r\n");
    let (b, _) = begins_and_ends(&captured(&h));
    let id = b[0].facts.capture;
    // While it runs its output is there, bound to its command.
    let t = take_all(&c);
    let data: Vec<u8> = t
        .events
        .iter()
        .filter_map(|e| match e {
            C::Data { capture, bytes, .. } if *capture == id => Some(bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(data, b"a.txt\r\n\x1b[1mb.txt\x1b[m\r\n");
    // The end mark: the end comes, with every byte counted.
    h.output(b"\x1b]133;D;0\x07\x1b]133;A\x07$ ");
    let (_, e) = begins_and_ends(&captured(&h));
    assert_eq!(e[0].facts.capture, id);
    let t = take_all(&c);
    assert_eq!(t.finished, vec![(id, 21)]);
    // The next prompt is not kept.
    assert!(t.events.iter().all(|e| !matches!(e, C::Data { .. })));
}

#[test]
fn total_bytes_counts_what_was_not_kept() {
    use crabitty_core::plugins::CaptureEvent as C;
    let (mut h, _f) = started(config());
    h.window.command_log().attach();
    let c = capture_on(&mut h, 4096, 4096);
    let mut out = Vec::new();
    for i in 0..5000 {
        out.extend_from_slice(format!("build step {i:05}\r\n").as_bytes());
    }
    h.output(b"\x1b]133;A\x07$ \x1b]133;B\x07make\r\n\x1b]133;C\x07");
    for chunk in out.chunks(4000) {
        h.output(chunk);
    }
    h.output(b"\x1b]133;D;0\x07");
    let (b, _) = begins_and_ends(&captured(&h));
    let id = b[0].facts.capture;
    let t = take_all(&c);
    let kept: usize = t
        .events
        .iter()
        .map(|e| match e {
            C::Data { bytes, .. } => bytes.len(),
            _ => 0,
        })
        .sum();
    let skipped: u64 = t
        .events
        .iter()
        .map(|e| match e {
            C::Cut { skipped, .. } => *skipped,
            _ => 0,
        })
        .sum();
    assert!(kept <= 8192, "{kept}");
    assert_eq!(kept as u64 + skipped, out.len() as u64);
    assert_eq!(t.finished, vec![(id, out.len() as u64)]);
}
