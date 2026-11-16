//! A window's side of the plugin host (`docs/specs/plugins.md` 4.1, 4.8,
//! 5.4, 6.4 to 6.6, 9.1, 9.2): contributions entering and leaving the
//! registry, keymap, menus, profiles and status; plugin actions; the
//! requests the host sends this window; the pane snapshot plugin threads
//! read; and the terminal events plugins subscribe to.
//!
//! Every call into the host returns at once (`PluginBridge`); nothing here
//! waits for a plugin, and no pane lock is held across a host call.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_config::ActionRef;

use super::{BannerKind, Pending, TerminalWindow};
use crate::action::{ActionError, Category, Entry};
use crate::layout::{Axis, PaneId};
use crate::notify::{Decision, NotifyPolicy, Trigger, Visibility};
use crate::pane_access::PaneHandle;
use crate::plugins::{
    Contributions, CoreEvent, Invocation, MenuPlace, PaneSnapshot, PluginRequest, StatusSegment,
    UiEvent,
};
use crate::{ClipboardKind, ConfirmRequest, Host, MenuItem, PromptId};

/// Most text one `SendText` request writes (spec 6.4: 64 KiB).
pub const MAX_PLUGIN_TEXT: usize = 64 * 1024;

/// How long a pane shows that a plugin wrote to it (spec 7.2: high-risk use
/// lights the indicator for 10 seconds).
pub const PLUGIN_WRITE_INDICATOR: Duration = Duration::from_secs(10);

/// Longest prompt label or dialog title a plugin supplies, in characters.
const MAX_LABEL_CHARS: usize = 64;

/// Most rows of a pick prompt.
const MAX_PICK_ITEMS: usize = 1000;

/// The plugin state of one window.
#[derive(Debug, Default)]
pub(super) struct WindowPlugins {
    /// Joined the process's plugin routing.
    registered: bool,
    /// `(host epoch, generation)` of the contributions applied.
    seen: Option<(u64, u64)>,
    /// The contributions applied (empty without a host).
    pub(super) contributions: Arc<Contributions>,
    /// The manifest index was read: plugin key bindings run (else inert).
    pub(super) known: bool,
    /// The pane snapshot last published.
    published: Option<Vec<PaneSnapshot>>,
    /// Plugin default chords skipped because something else binds them.
    pub(super) skipped_chords: Vec<(String, ActionRef)>,
    /// Panes a plugin wrote to, and when (the indicator).
    writes: HashMap<PaneId, Instant>,
}

fn clip_chars(s: &str, max: usize) -> String {
    let clean: String = s.chars().filter(|c| !c.is_control()).collect();
    if clean.chars().count() <= max {
        clean
    } else {
        let mut out: String = clean.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

impl TerminalWindow {
    // ---------------------------------------------------------- lifecycle

    /// The shell presented the window's first frame (after it recorded the
    /// `first_frame_presented` trace mark): the plugin host may start now
    /// (spec 4.1). Calling it is optional; the next wake does the same.
    pub fn first_frame_presented(&mut self, host: &mut dyn Host) {
        if self.plugins_wake(host, Instant::now()) {
            host.request_redraw();
        }
    }

    /// Plugin work of one wake. Returns whether a redraw is needed.
    pub(super) fn plugins_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        if !self.plugin.registered {
            self.plugin.registered = true;
            let waker = self.pane().waker().clone();
            self.process.plugin_window_opened(self.id, waker);
        }
        if self.frames > 0
            && let Some(m) = self
                .process
                .start_plugins(&self.config, self.commands.clone())
        {
            self.show_banner(m, BannerKind::Warning);
        }
        let mut redraw = self.plugins_refresh();
        self.publish_panes();
        for r in self.process.plugin_requests(self.id) {
            redraw |= self.plugin_request(host, r, now);
        }
        let before = self.plugin.writes.len();
        self.plugin
            .writes
            .retain(|_, t| now.saturating_duration_since(*t) < PLUGIN_WRITE_INDICATOR);
        if let Some(next) = self.plugin.writes.values().min() {
            host.schedule_wake(*next + PLUGIN_WRITE_INDICATOR);
        }
        redraw | (before != self.plugin.writes.len())
    }

    /// Leaves the process's plugin routing (the window closes).
    pub(super) fn plugins_shutdown(&mut self) {
        if self.plugin.registered {
            self.plugin.registered = false;
            self.process.plugin_window_closed(self.id);
        }
    }

    /// Picks up changed contributions: palette entries, key bindings,
    /// menus, status items, profiles (spec 5.4, 4.8). Returns whether
    /// anything changed.
    pub(super) fn plugins_refresh(&mut self) -> bool {
        let (epoch, contributions) = self.process.plugin_contributions();
        let generation = contributions.as_ref().map_or(0, |c| c.generation);
        let key = (epoch, generation);
        if self.plugin.seen == Some(key) {
            return false;
        }
        self.plugin.seen = Some(key);
        self.plugin.known = contributions.as_ref().is_some_and(|c| c.generation > 0);
        let c = contributions.unwrap_or_default();
        self.registry.set_plugin_entries(c.palette.clone());
        let profiles = c
            .profiles
            .iter()
            .filter_map(crate::profile::from_plugin)
            .collect();
        self.process.set_plugin_profiles(profiles);
        self.plugin.contributions = c;
        self.rebuild_keymap();
        true
    }

    /// The keymap from `[keybinds]`, the built-in defaults and the
    /// enabled plugins' default chords
    /// ([`Keymap::build_with_plugins`](crate::keybind::Keymap::build_with_plugins)).
    pub(super) fn rebuild_keymap(&mut self) {
        let (keymap, warnings, skipped) = crate::keybind::Keymap::build_with_plugins(
            &self.config.keybinds,
            &self.registry,
            &self.plugin.contributions.keybinds,
            self.plugin.known,
        );
        self.keymap = keymap;
        self.plugin.skipped_chords = skipped;
        if let Some(e) = warnings.first() {
            self.show_banner(e.to_string(), BannerKind::Warning);
        }
    }

    // ------------------------------------------------------------ actions

    /// Runs a plugin action through the host (spec 9.1).
    pub(super) fn run_plugin_action(&mut self, action: &ActionRef) -> Result<(), ActionError> {
        let context = Invocation {
            window: Some(self.id),
            pane: Some(self.focused_pane()),
        };
        self.process
            .with_plugin_bridge(|b| b.run_action(action, context))
            .unwrap_or(Err(ActionError::Unavailable("plugins are not running")))
    }

    /// Whether a namespaced binding is inert: no host, or its index not
    /// read yet (spec 4.1 item 4: the chord does nothing).
    pub(super) fn plugin_binding_inert(&self, action: &ActionRef) -> bool {
        action.is_namespaced() && !self.plugin.known
    }

    /// The user answered a plugin's prompt or used its panel (the shell
    /// calls it for panel buttons, rows, forms, closing, and file dialog
    /// answers).
    pub fn plugin_ui_event(&mut self, host: &mut dyn Host, plugin: &str, event: UiEvent) {
        let _ = host;
        self.process
            .with_plugin_bridge(|b| b.ui_event(plugin, event));
    }

    /// Tells the host about something that happened in the terminal.
    pub(super) fn plugin_core_event(&self, event: CoreEvent) {
        self.process.with_plugin_bridge(|b| b.core_event(event));
    }

    // ------------------------------------------------------- what we show

    /// The contributions in force in this window (the plugin page, menus,
    /// tests).
    pub fn plugin_contributions(&self) -> &Arc<Contributions> {
        &self.plugin.contributions
    }

    /// Whether plugin key bindings run (the host read its manifest index).
    pub fn plugins_known(&self) -> bool {
        self.plugin.known
    }

    /// Plugin default chords that were not bound because a built-in, the
    /// user or another plugin binds them (shown on the plugin page).
    pub fn skipped_plugin_chords(&self) -> &[(String, ActionRef)] {
        &self.plugin.skipped_chords
    }

    /// The status segments this window shows (renderer-drawn, daily-driver
    /// spec 20): every window's and this window's, left side first, each
    /// side by priority.
    pub fn plugin_status(&self) -> Vec<StatusSegment> {
        let mut out: Vec<StatusSegment> = self
            .plugin
            .contributions
            .status
            .iter()
            .filter(|s| s.window.is_none_or(|w| w == self.id))
            .cloned()
            .collect();
        out.sort_by_key(|s| (s.right, std::cmp::Reverse(s.priority)));
        out
    }

    /// Names of plugins using a high-risk capability right now (the
    /// indicator the chrome draws; owner spec 5.6).
    pub fn high_risk_plugins(&self) -> Vec<String> {
        self.plugin
            .contributions
            .plugins
            .iter()
            .filter(|p| p.high_risk_active)
            .map(|p| p.name.clone())
            .collect()
    }

    /// Whether a plugin wrote to `pane` in the last
    /// [`PLUGIN_WRITE_INDICATOR`] (the pane's indicator).
    pub fn plugin_wrote_to(&self, pane: PaneId, now: Instant) -> bool {
        self.plugin
            .writes
            .get(&pane)
            .is_some_and(|t| now.saturating_duration_since(*t) < PLUGIN_WRITE_INDICATOR)
    }

    /// A plugin's display name.
    fn plugin_name(&self, id: &str) -> String {
        self.plugin
            .contributions
            .plugins
            .iter()
            .find(|p| p.id == id)
            .map_or_else(|| id.to_owned(), |p| clip_chars(&p.name, MAX_LABEL_CHARS))
    }

    /// Menu entries plugins contribute to `place`, each labelled with its
    /// plugin's name (spec 5.4: grouped under the plugin's name; the native
    /// menus have no submenus, so the name prefixes the label).
    pub(super) fn plugin_menu_items(&self, place: MenuPlace) -> Vec<MenuItem> {
        self.plugin
            .contributions
            .menus
            .iter()
            .filter(|m| m.place == place && self.registry.check(&m.action).is_ok())
            .map(|m| MenuItem::Action {
                label: format!(
                    "{}: {}",
                    self.plugin_name(&m.plugin),
                    clip_chars(&m.label, MAX_LABEL_CHARS)
                ),
                action: m.action.clone(),
                chord: self.keymap.chord_for(&m.action).map(|c| c.to_string()),
                enabled: true,
            })
            .collect()
    }

    // --------------------------------------------------------- pane access

    /// Publishes this window's panes for plugin threads when anything they
    /// see changed, and tells the host what changed (spec 9.2, 6.5).
    fn publish_panes(&mut self) {
        let focused = self.focused_pane();
        let mut snaps = Vec::with_capacity(self.panes.len());
        for tab in &self.tabs {
            for id in tab.tree.panes() {
                let Some(st) = self.panes.get(&id) else {
                    continue;
                };
                let size = st.pane.lock().size();
                snaps.push(PaneSnapshot {
                    pane: id,
                    tab: tab.id,
                    window: self.id,
                    title: if st.title.is_empty() {
                        st.program.clone()
                    } else {
                        st.title.clone()
                    },
                    cwd: st.cwd.as_ref().map(|w| w.path.clone()),
                    foreground: None,
                    profile: st.profile.clone(),
                    rows: size.rows,
                    cols: size.cols,
                    focused: self.focused && id == focused,
                    integrated: st.integrated,
                });
            }
        }
        if self.plugin.published.as_ref() == Some(&snaps) {
            return;
        }
        let old = self.plugin.published.take().unwrap_or_default();
        let handles: Vec<(PaneId, PaneHandle)> = snaps
            .iter()
            .filter_map(|s| {
                let st = self.panes.get(&s.pane)?;
                Some((
                    s.pane,
                    PaneHandle {
                        terminal: st.pane.terminal().clone(),
                        tap: st.pane.tap().clone(),
                        pid: st.pane.process_id(),
                    },
                ))
            })
            .collect();
        self.process
            .plugin_panes()
            .publish(self.id, snaps.clone(), handles);
        // Events for the host (it drops what nobody subscribed to).
        let before: HashMap<PaneId, &PaneSnapshot> = old.iter().map(|s| (s.pane, s)).collect();
        let mut events = Vec::new();
        for s in &snaps {
            match before.get(&s.pane) {
                None => events.push(CoreEvent::PaneOpened {
                    window: s.window,
                    tab: s.tab,
                    pane: s.pane,
                }),
                Some(o) => {
                    if o.title != s.title {
                        events.push(CoreEvent::TitleChanged(s.pane, s.title.clone()));
                    }
                    if o.cwd != s.cwd
                        && let Some(c) = &s.cwd
                    {
                        events.push(CoreEvent::CwdChanged(s.pane, c.clone()));
                    }
                    if s.focused && !o.focused {
                        events.push(CoreEvent::PaneFocused(s.pane));
                    }
                }
            }
            if s.focused && !before.contains_key(&s.pane) {
                events.push(CoreEvent::PaneFocused(s.pane));
            }
        }
        for o in &old {
            if !snaps.iter().any(|s| s.pane == o.pane) {
                events.push(CoreEvent::PaneClosed(o.pane));
            }
        }
        self.plugin.published = Some(snaps);
        if !events.is_empty() {
            self.process.with_plugin_bridge(|b| {
                for e in events {
                    b.core_event(e);
                }
            });
        }
    }

    // ------------------------------------------------------------ requests

    /// Applies one host request (spec 9.1). Returns whether a redraw is
    /// needed.
    fn plugin_request(
        &mut self,
        host: &mut dyn Host,
        request: PluginRequest,
        now: Instant,
    ) -> bool {
        match request {
            PluginRequest::ContributionsChanged => self.plugins_refresh(),
            PluginRequest::Notify {
                plugin,
                title,
                body,
                urgency,
            } => self.plugin_notify(host, &plugin, title, body, urgency, now),
            PluginRequest::Confirm {
                plugin,
                prompt,
                request,
                ..
            } => {
                let id = PromptId(self.next_token);
                self.next_token += 1;
                let name = self.plugin_name(&plugin);
                let request = ConfirmRequest {
                    title: clip_chars(&format!("{name}: {}", request.title), 2 * MAX_LABEL_CHARS),
                    detail: request
                        .detail
                        .chars()
                        .filter(|c| *c == '\n' || !c.is_control())
                        .collect(),
                    accept: clip_chars(&request.accept, 32),
                    destructive: request.destructive,
                };
                if host.confirm(id, &request) {
                    self.closes
                        .insert(id, Pending::PluginConfirm { plugin, prompt });
                } else {
                    self.plugin_ui_event(host, &plugin, UiEvent::Confirmed(prompt, false));
                }
                false
            }
            PluginRequest::TextPrompt {
                plugin,
                prompt,
                label,
                initial,
                secret,
                ..
            } => {
                let label = format!(
                    "{}: {}",
                    self.plugin_name(&plugin),
                    clip_chars(&label, MAX_LABEL_CHARS)
                );
                self.open_plugin_text_prompt(host, &plugin, prompt, label, &initial, secret);
                true
            }
            PluginRequest::Pick {
                plugin,
                prompt,
                items,
                ..
            } => {
                let mut entries = Vec::new();
                let mut ids = Vec::new();
                for (id, title, detail, keywords) in items.into_iter().take(MAX_PICK_ITEMS) {
                    let Ok(action) = ActionRef::parse(&format!("{plugin}.pick:{}", ids.len()))
                    else {
                        continue;
                    };
                    let keywords = match detail {
                        Some(d) => format!("{d} {keywords}"),
                        None => keywords,
                    };
                    entries.push(Entry {
                        keywords: keywords.into(),
                        ..Entry::new(
                            action,
                            clip_chars(&title, 2 * MAX_LABEL_CHARS),
                            Category::Plugin,
                        )
                    });
                    ids.push(id);
                }
                self.open_plugin_pick(host, &plugin, prompt, entries, ids);
                true
            }
            PluginRequest::ClosePrompt { plugin, prompt } => {
                self.close_plugin_prompt(host, &plugin, prompt);
                self.closes.retain(|_, p| {
                    !matches!(p, Pending::PluginConfirm { plugin: pl, prompt: pr } if *pl == plugin && *pr == prompt)
                });
                false
            }
            PluginRequest::ShowPanel(model) => {
                if !host.show_plugin_panel(&model) {
                    let name = self.plugin_name(&model.plugin);
                    self.show_banner(
                        format!(
                            "{name}: this plugin's window is not available on this platform yet"
                        ),
                        BannerKind::Warning,
                    );
                    return true;
                }
                false
            }
            PluginRequest::ClosePanel { plugin, panel } => {
                host.close_plugin_panel(&plugin, &panel);
                false
            }
            PluginRequest::ChooseFile {
                plugin,
                prompt,
                save,
                title,
                ..
            } => {
                let title = format!(
                    "{}: {}",
                    self.plugin_name(&plugin),
                    clip_chars(&title, MAX_LABEL_CHARS)
                );
                if !host.choose_plugin_file(&plugin, prompt, save, &title) {
                    self.plugin_ui_event(host, &plugin, UiEvent::Cancelled(prompt));
                }
                false
            }
            PluginRequest::OpenPane {
                plugin,
                token,
                profile,
                argv,
                cwd,
                placement,
                ..
            } => {
                let result = self.plugin_open_pane(host, profile, argv, cwd, placement);
                self.process
                    .with_plugin_bridge(|b| b.pane_opened(&plugin, token, result));
                true
            }
            PluginRequest::Focus(pane) => {
                if self.panes.contains_key(&pane) {
                    self.notification_activated(host, pane);
                }
                true
            }
            PluginRequest::SendText { pane, text, paste } => {
                self.plugin_send_text(host, pane, text, paste);
                true
            }
            PluginRequest::SetClipboard(text) => {
                host.set_clipboard(ClipboardKind::Clipboard, text);
                false
            }
            PluginRequest::Problem { plugin, message } => {
                let name = self.plugin_name(&plugin);
                self.show_banner(
                    format!("{name} stopped: {}", clip_chars(&message, 160)),
                    BannerKind::Warning,
                );
                true
            }
        }
    }

    /// A plugin notification through the core's policy and limiter (spec
    /// 9.5), attributed to the plugin, about the focused pane.
    fn plugin_notify(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        title: String,
        body: String,
        urgency: u8,
        now: Instant,
    ) -> bool {
        let name = self.plugin_name(plugin);
        let body = if body.trim().is_empty() {
            format!("from {name}")
        } else {
            format!("{body}\nfrom {name}")
        };
        let pane = self.focused_pane();
        let Some(i) = self.tab_index_of_pane(pane) else {
            return false;
        };
        let tab = self.tabs[i].id;
        let title_tab = self.tab_title(tab).unwrap_or_default();
        let visibility = Visibility {
            window_focused: self.focused,
            tab_selected: true,
        };
        // `notifications.osc` gates program notifications only; a plugin's
        // go through every other rule (enabled, when, the limiter).
        let mut config = self.config.notifications.clone();
        config.osc = true;
        let policy = NotifyPolicy { config };
        let trigger = Trigger::Program {
            title: if title.trim().is_empty() { name } else { title },
            body,
            urgency: Some(urgency.min(2)),
        };
        let decision = self.process.with(|u| {
            let d = policy.decide(
                &trigger,
                (self.id, tab, pane),
                &title_tab,
                visibility,
                &mut u.limiter,
                now,
            );
            if let Decision::Show(n) = &d {
                u.activations.record(n);
            }
            d
        });
        if let Decision::Show(n) = decision {
            host.show_notification(&n);
        }
        false
    }

    /// Opens a pane for a plugin: its profile, or its argument vector (the
    /// host checked it against the plugin's `pane.open:` list; it is never
    /// run through a shell).
    fn plugin_open_pane(
        &mut self,
        host: &mut dyn Host,
        profile: Option<String>,
        argv: Option<Vec<String>>,
        cwd: Option<String>,
        placement: u8,
    ) -> Result<PaneId, String> {
        let command: Vec<std::ffi::OsString> = argv
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect();
        let cwd = cwd
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_dir());
        match placement {
            1 | 2 => {
                let axis = if placement == 1 {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                };
                match self.split_with(host, axis, profile, command, cwd) {
                    Ok(Some(p)) => Ok(p),
                    Ok(None) => Err("the pane could not open".into()),
                    Err(e) => Err(e.to_string()),
                }
            }
            3 => {
                host.request_window(crate::instance::WindowRequest {
                    profile,
                    command,
                    working_directory: cwd,
                    ..Default::default()
                });
                Err("opened in a new window, whose pane id is not known yet".into())
            }
            _ => {
                let (profile, config) = self
                    .profile_config(profile.as_deref())
                    .map_err(|e| e.to_string())?;
                let before = self.tabs.len();
                let req = crate::instance::PaneRequest {
                    profile,
                    config,
                    command,
                    working_directory: cwd,
                    size: self.new_tab_size(),
                };
                let tab = self.open_tab(host, req).map_err(|e| e.to_string())?;
                if self.tabs.len() == before {
                    return Err("the pane could not open".into());
                }
                self.tab_panes(tab)
                    .first()
                    .copied()
                    .ok_or_else(|| "the pane could not open".into())
            }
        }
    }

    /// `SendText` (spec 6.4): typed text is written literally; pasted text
    /// goes through the paste path (bracketed when the program asked), and
    /// text with a line break asks first when
    /// `clipboard.confirm_multiline_paste` is on and the program has not
    /// enabled bracketed paste, as a user's paste would.
    fn plugin_send_text(&mut self, host: &mut dyn Host, pane: PaneId, text: String, paste: bool) {
        let Some(st) = self.panes.get(&pane) else {
            return;
        };
        if st.exited.is_some() {
            return;
        }
        let text = crate::plugins::clip_to(&text, MAX_PLUGIN_TEXT);
        if paste && self.config.clipboard.confirm_multiline_paste && text.contains(['\n', '\r']) {
            let bracketed = st.pane.lock().input_modes().bracketed_paste;
            if !bracketed {
                let lines = text.lines().count();
                let id = PromptId(self.next_token);
                self.next_token += 1;
                let request = ConfirmRequest {
                    title: "Paste text from a plugin?".into(),
                    detail: format!(
                        "A plugin wants to paste {lines} lines into this pane. The program runs each line as it arrives."
                    ),
                    accept: "Paste".into(),
                    destructive: false,
                };
                if host.confirm(id, &request) {
                    self.closes.insert(id, Pending::PluginPaste { pane, text });
                }
                return;
            }
        }
        self.plugin_write(host, pane, &text, paste);
    }

    /// Writes a plugin's text to a pane and lights the pane's indicator.
    pub(super) fn plugin_write(
        &mut self,
        host: &mut dyn Host,
        pane: PaneId,
        text: &str,
        paste: bool,
    ) {
        if paste {
            self.paste(host, pane, text);
        } else if let Some(st) = self.panes.get(&pane) {
            st.pane.write(text.as_bytes().to_vec());
        } else {
            return;
        }
        self.plugin.writes.insert(pane, Instant::now());
        host.request_redraw();
    }
}
