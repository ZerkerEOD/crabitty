//! What the window wires from the Phase 3 service modules
//! (`docs/specs/daily-driver.md`): desktop notifications (section 11),
//! links (14.2), the theme list, `set_theme`, theme import and the system
//! appearance (9), targeted font fallback (14.3), dynamic palette entries
//! (6.4) and moving a tab to another window (4.2).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::model::ThemeSetting;
use crabitty_config::{Config, ReloadEvent};
use crabitty_render::Renderer;
use crabitty_text::Discovery;
use crabitty_vt_core::grid::RowId;
use crabitty_vt_core::input::Modifiers;

use super::actions::local_host_name;
use super::{BannerKind, DiscoveryPlan, PaneState, Pending, TerminalWindow};
use crate::action::{ActionError, Entry};
use crate::layout::{PaneId, TabId};
use crate::links::{self, OpenDecision};
use crate::notify::{Decision, NotificationId, NotifyPolicy, Trigger, Visibility};
use crate::{ConfirmRequest, Host, PromptId, Waker};
use crabitty_session_proto::intent::Intent;

/// How long a fallback request waits before the rate window may admit
/// the rest of its clusters (the text crate allows 64 per second).
const FALLBACK_RETRY: Duration = Duration::from_secs(1);

/// Why a link of another account's session is not opened (after "Link not
/// opened: ").
pub(super) const FOREIGN_LINK: &str = "it comes from another account's session";

/// `new_tab:<profile>` entries for the visible profiles: user profiles,
/// then the offered detected ones (spec 6.4, 8.4).
pub(super) fn profile_entries(
    config: &Config,
    detected: &[crate::profile::Detected],
) -> Vec<Entry> {
    crate::profile::palette_entries(&crate::profile::entries(config, detected))
}

/// A tab taken out of its window with its running panes: by
/// `move_tab_to_new_window`, for [`TerminalWindow::from_detached_tab`], or
/// by `move_tab_to_window` and `move_pane_to_window`, for
/// [`TerminalWindow::adopt_tab`] of another window.
pub struct DetachedTab(Box<Detached>);

struct Detached {
    tab: DetachedLayout,
    panes: Vec<(PaneId, PaneState)>,
    title: String,
    /// The configuration of the window it left.
    config: Config,
    /// What a window that takes it puts in, records and parked panes
    /// included (a move to another open window); `None`: the tab alone,
    /// as [`DetachedLayout`] has it.
    moved: Option<crate::session_layout::MovedSession>,
    /// Where the window that takes it puts it among its tabs (0-based,
    /// clamped to the end): a tab dropped on a place in that window's tab
    /// row. `None`: after its last tab.
    place: Option<usize>,
}

/// What the model knew of a detached tab.
struct DetachedLayout {
    id: TabId,
    name: Option<String>,
    tree: crate::layout::SplitTree,
}

impl std::fmt::Debug for DetachedTab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DetachedTab")
            .field("tab", &self.0.tab.id)
            .field("panes", &self.0.panes.len())
            .finish()
    }
}

impl DetachedTab {
    /// The tab's id (kept in the new window).
    pub fn id(&self) -> TabId {
        self.0.tab.id
    }

    /// The tab's title when it was taken out (for the new window's title).
    pub fn title(&self) -> &str {
        &self.0.title
    }

    /// The configuration of the window the tab left (command-line
    /// overrides, reloads and the runtime theme included): the new window
    /// is created with it, so the tab looks and behaves as before. Each
    /// pane keeps its own profile (title, theme, WSL rule) in its state.
    pub fn config(&self) -> &Config {
        &self.0.config
    }

    /// The panes' size, for sizing the new window like the old one.
    pub fn pane_ids(&self) -> Vec<PaneId> {
        self.0.tab.tree.panes()
    }

    /// A tab (or a whole window's content, its parked panes too) leaving
    /// for another open window: `moved` as the layout gave it, its panes'
    /// states, the title of what moved and the configuration of the window
    /// it left. `None` when `moved` holds no tab.
    pub(super) fn moving(
        moved: crate::session_layout::MovedSession,
        panes: Vec<(PaneId, PaneState)>,
        title: String,
        config: Config,
    ) -> Result<Self, Vec<(PaneId, PaneState)>> {
        let Some(first) = moved.tabs().first() else {
            return Err(panes);
        };
        let tab = DetachedLayout {
            id: first.id(),
            name: first.name().map(str::to_owned),
            tree: first.tree().clone(),
        };
        Ok(Self(Box::new(Detached {
            tab,
            panes,
            title,
            config,
            moved: Some(moved),
            place: None,
        })))
    }

    /// The same tab, to be put at `place` among the tabs of the window
    /// that takes it (`None`: after its last tab).
    #[must_use]
    pub(super) fn at(mut self, place: Option<usize>) -> Self {
        self.0.place = place;
        self
    }

    /// Where the window that takes it puts it among its tabs; `None`:
    /// after its last tab.
    pub(super) fn place(&self) -> Option<usize> {
        self.0.place
    }

    /// What a window that takes it puts into its layout: the tabs and
    /// parked panes as they left, or the tab alone made from its tree.
    pub(super) fn moved_session(&self) -> crate::session_layout::MovedSession {
        match &self.0.moved {
            Some(m) => m.clone(),
            None => crate::session_layout::SessionLayout::from_tab(
                self.0.tab.id,
                self.0.tab.name.clone(),
                self.0.tab.tree.clone(),
            )
            .take_all(),
        }
    }

    /// The panes' states, given back (a move that did not happen) or
    /// taken (a window that adopted the tab).
    pub(super) fn into_panes(self) -> Vec<(PaneId, PaneState)> {
        self.0.panes
    }
}

impl TerminalWindow {
    // ------------------------------------------------------ button tooltips

    /// The tooltip of a button of the strip: the new-tab button, its
    /// profile menu, a tab's close button and the drawn caption's three
    /// buttons, in plain words with the key that does the same where one
    /// is bound ("New tab (Ctrl+Shift+T)"). `None` for every other part.
    pub(super) fn button_tooltip(&self, hit: crate::chrome::ChromeHit) -> Option<String> {
        use crate::chrome::{CaptionButton, ChromeHit};
        let (words, action) = match hit {
            ChromeHit::NewTab => ("New tab", Some("new_tab")),
            ChromeHit::ProfileMenu => ("New tab with a profile", None),
            ChromeHit::TabClose(_) => ("Close tab", Some("close_tab")),
            ChromeHit::Caption(CaptionButton::Minimize) => ("Minimise", None),
            ChromeHit::Caption(CaptionButton::Maximize) if self.maximized => ("Restore", None),
            ChromeHit::Caption(CaptionButton::Maximize) => ("Maximise", None),
            ChromeHit::Caption(CaptionButton::Close) => ("Close window", Some("close_window")),
            _ => return None,
        };
        let key = action
            .and_then(|a| crabitty_config::ActionRef::parse(a).ok())
            .and_then(|a| self.keymap.chord_for(&a))
            .map(|c| c.label(crate::keybind::System::current()));
        Some(match key {
            Some(k) => format!("{words} ({k})"),
            None => words.to_owned(),
        })
    }

    // ------------------------------------------------------ dynamic entries

    /// Profiles and themes into the registry (after the theme list, a
    /// config reload or profile detection).
    pub(super) fn refresh_dynamic(&mut self) {
        let mut entries = profile_entries(&self.config, &self.process.detected());
        if let Some(themes) = self.process.themes() {
            entries.extend(themes.iter().filter_map(|t| {
                let keywords = format!(
                    "{} {}{}",
                    t.title,
                    if t.light { "light" } else { "dark" },
                    if t.user { " user" } else { "" }
                );
                let mut e = Entry::theme(&t.name, &keywords)?;
                e.title = format!("Theme: {}", t.title).into();
                Some(e)
            }));
        }
        self.registry.set_dynamic(entries);
    }

    /// Lists the themes on a thread (after the first frame, and again
    /// after a config reload, which may follow a theme file change).
    pub(super) fn list_themes(&mut self) {
        let sources = self.process.config().sources().unwrap_or_default();
        let waker = self.pane().waker().clone();
        self.process.list_themes(sources, waker);
    }

    /// Picks up a new theme list. Returns whether the registry changed.
    pub(super) fn themes_wake(&mut self) -> bool {
        let g = self.process.themes_generation();
        if g == self.themes_seen {
            return false;
        }
        self.themes_seen = g;
        self.refresh_dynamic();
        true
    }

    /// Picks up new detected profiles (cache or detection; both sets of
    /// dynamic entries are rebuilt). Returns whether the registry changed.
    pub(super) fn profiles_wake(&mut self) -> bool {
        let g = self.process.detected_generation();
        if g == self.profiles_seen {
            return false;
        }
        self.profiles_seen = g;
        self.refresh_dynamic();
        true
    }

    /// The new-tab drop-down and the palette's profiles mode: user
    /// profiles, then the offered detected ones, hidden ones left out.
    pub fn profile_entries(&self) -> Vec<crate::profile::ProfileEntry> {
        crate::profile::entries(&self.config, &self.process.detected())
            .into_iter()
            .filter(|e| !e.hidden)
            .collect()
    }

    /// `install_terminfo` (spec 14.1): compiles our entry into
    /// `~/.terminfo` with `tic`, on the user's request only; the result is
    /// a banner.
    pub(super) fn install_terminfo(&mut self, host: &mut dyn Host) {
        let text = match crate::env::install_terminfo() {
            Ok(dir) => format!(
                "Installed the {} terminfo entry in {}; new panes use TERM={}",
                crabitty_brand::TERM_NAME,
                dir.display(),
                crabitty_brand::TERM_NAME
            ),
            Err(e) => format!("Installing the terminfo entry failed: {e}"),
        };
        self.show_banner(text, BannerKind::Warning);
        host.request_redraw();
    }

    // ------------------------------------------------------- notifications

    /// Decides one trigger of pane `id` (spec 11.2, 11.3): shown through
    /// the host, or dropped; a dropped program or bell trigger in a tab
    /// that is not selected still sets its bell marker. Returns whether
    /// the strip changed.
    pub(super) fn notify_trigger(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        trigger: Trigger,
        now: Instant,
    ) -> bool {
        // A parked pane counts as seen while the window is focused (the
        // tray shows it; background-tasks spec 4.3).
        let (i, tab, title, tab_selected) = match self.tab_index_of_pane(id) {
            Some(i) => {
                let tab = self.model.tabs()[i].id();
                (
                    Some(i),
                    tab,
                    self.tab_title(tab).unwrap_or_default(),
                    i == self.model.active(),
                )
            }
            None => match self.tray.get(id) {
                Some(t) => (None, t.from_tab, format!("parked: {}", t.title), true),
                None => return false,
            },
        };
        let visibility = Visibility {
            window_focused: self.focused,
            tab_selected,
        };
        let policy = NotifyPolicy {
            config: self.config.notifications.clone(),
        };
        let source = (self.id, tab, id);
        let decision = self.process.with(|u| {
            let d = policy.decide(&trigger, source, &title, visibility, &mut u.limiter, now);
            if let Decision::Show(n) = &d {
                u.activations.record(n);
            }
            d
        });
        match decision {
            Decision::Show(n) => {
                host.show_notification(&n);
                false
            }
            Decision::Drop => {
                let Some(i) = i else {
                    return false;
                };
                let marks = !matches!(
                    trigger,
                    Trigger::CommandFinished { .. } | Trigger::Background { .. }
                );
                // The tab's bell marker (`model`: hidden tabs only).
                if marks && i != self.model.active() && self.model.note_bell(id) {
                    return self.strip_height_now() > 0;
                }
                false
            }
        }
    }

    /// The user clicked desktop notification `id`: when it is about a pane
    /// of this window, its tab is selected and the pane focused (spec
    /// 11.4; the shell raises the window). Returns whether it was ours.
    pub fn notification_clicked(&mut self, host: &mut dyn Host, id: NotificationId) -> bool {
        match self.process.resolve_notification(id) {
            Some((w, _, pane)) if w == self.id && self.panes.contains_key(&pane) => {
                self.notification_activated(host, pane);
                true
            }
            _ => false,
        }
    }

    /// A pane closed: the limiter and the activation map forget it.
    pub(super) fn forget_pane(&mut self, id: PaneId) {
        self.process.with(|u| {
            u.limiter.forget(id);
            u.activations.forget_pane(id);
        });
        self.local_pane_gone(id);
        if self.link.pane == Some(id) {
            self.link = super::LinkState::default();
        }
    }

    // --------------------------------------------------------------- links

    /// Pointer at viewport cell (`col`, `row`) of pane `id` with `mods`:
    /// finds the link there (spec 14.2). Returns whether the underline
    /// changed (redraw).
    pub(super) fn hover_link(&mut self, id: PaneId, col: u16, row: u16, mods: Modifiers) -> bool {
        let Some(st) = self.panes.get(&id).or_else(|| self.views.state(id)) else {
            return false;
        };
        let held_before = self.link.held && self.link.hover.link().is_some();
        let (reporting, link) = {
            let t = st.pane.lock();
            let reporting =
                t.input_modes().mouse_tracking != crabitty_vt_core::input::MouseTracking::Off;
            let same = self.link.pane == Some(id) && self.link.cell == Some((col, row));
            let link = if same {
                self.link.hover.link().cloned()
            } else {
                let top = st.viewport_top(&t).0;
                let rows: Vec<_> = (0..t.size().rows)
                    .map_while(|r| t.grid().row_by_id(RowId(top + u64::from(r))))
                    .collect();
                links::link_at(
                    &t,
                    &rows,
                    usize::from(row),
                    col,
                    self.config.links.detect_urls,
                )
            };
            (reporting, link)
        };
        self.link.pane = Some(id);
        self.link.cell = Some((col, row));
        self.link.held = links::modifier_held(self.config.links.modifier, mods, reporting);
        let changed = self.link.hover.set(link);
        let held_after = self.link.held && self.link.hover.link().is_some();
        changed && held_after || held_before != held_after
    }

    /// The pointer left the panes: no link is hovered.
    pub(super) fn clear_link(&mut self) -> bool {
        let shown = self.link.held && self.link.hover.link().is_some();
        self.link = super::LinkState::default();
        shown
    }

    /// Whether a press at the hovered cell opens a link.
    pub(super) fn link_armed(&self, id: PaneId) -> bool {
        self.link.held && self.link.pane == Some(id) && self.link.hover.link().is_some()
    }

    /// A click on the hovered link with the modifier held: open, reveal,
    /// ask or refuse (spec 14.2).
    pub(super) fn open_hovered_link(&mut self, host: &mut dyn Host) {
        let Some(l) = self.link.hover.link().cloned() else {
            return;
        };
        // Another account's session: refused before anything is asked.
        if self.is_guest() {
            self.act_on_link(host, OpenDecision::Refuse(FOREIGN_LINK));
            return;
        }
        let local = local_host_name();
        match links::decide_on(
            &l.target,
            &l.visible_text,
            self.config.links.confirm,
            local.as_deref(),
        ) {
            OpenDecision::Ask(text) => {
                let id = PromptId(self.next_token);
                self.next_token += 1;
                let request = ConfirmRequest {
                    title: "Open this link?".into(),
                    detail: text,
                    accept: "Open".into(),
                    destructive: false,
                };
                if host.confirm(id, &request) {
                    self.closes.insert(id, Pending::Link(l.target));
                }
            }
            other => self.act_on_link(host, other),
        }
    }

    pub(super) fn act_on_link(&mut self, host: &mut dyn Host, decision: OpenDecision) {
        // A link of another account's session would open as this account:
        // every one is refused, whatever the policy decided.
        let decision = if self.is_guest() && !matches!(decision, OpenDecision::Refuse(_)) {
            OpenDecision::Refuse(FOREIGN_LINK)
        } else {
            decision
        };
        match decision {
            // A session link (remote-sessions spec 10.1): the session
            // picker for its host, never the desktop or a plugin.
            OpenDecision::Open(uri) if links::is_session_link(&uri) => {
                self.open_session_link(host, &uri);
            }
            // A scheme a plugin registered goes to that plugin, never to
            // the desktop (plugins spec 4.2, `onUri`).
            OpenDecision::Open(uri) if links::is_plugin_scheme(&uri) => {
                let sent = self
                    .process
                    .with_plugin_bridge(|b| b.core_event(crate::plugins::CoreEvent::UriOpened(uri)))
                    .is_some();
                if !sent {
                    self.show_banner(
                        "Link not opened: the plugin for it is not running".to_owned(),
                        BannerKind::Warning,
                    );
                    host.request_redraw();
                }
            }
            OpenDecision::Open(uri) => host.open_uri(&uri),
            OpenDecision::Reveal(path) => host.reveal_path(&path),
            OpenDecision::Refuse(why) => {
                self.show_banner(format!("Link not opened: {why}"), BannerKind::Warning);
                host.request_redraw();
            }
            // `resolve` never asks.
            OpenDecision::Ask(_) => {}
        }
    }

    /// The answer to a link question.
    pub(super) fn answer_link(&mut self, host: &mut dyn Host, target: &str, yes: bool) {
        if yes {
            let local = local_host_name();
            let d = links::resolve(target, local.as_deref());
            self.act_on_link(host, d);
        }
    }

    // ---------------------------------------------------- targeted fallback

    /// Font fallback for clusters no loaded face covers (spec 14.3), from
    /// the first wake after the first frame: takes the result of the job
    /// in flight (a search, or the remembered faces) and re-shapes rows
    /// when it changed what they draw, then starts the next request. While
    /// a search for them runs such clusters draw blank; a job that fails
    /// or is overdue turns them into the replacement box. Returns whether
    /// to redraw.
    pub(super) fn fallback_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let bg = &mut self.background;
        if !bg.started || bg.plan == DiscoveryPlan::Off {
            return false;
        }
        let mut redraw = false;
        if let Some(d) = bg.fallback.as_mut() {
            let overdue = bg
                .fallback_since
                .is_some_and(|t| now.saturating_duration_since(t) >= super::DISCOVERY_OVERDUE);
            let changed = match d.try_take() {
                None if !overdue => {
                    host.schedule_wake(now + super::DISCOVERY_POLL);
                    return false;
                }
                // Given up on: dropping the job lets its thread finish
                // unheard.
                None => self.renderer.fonts_mut().fallback_failed(),
                Some(Ok(r)) => self.renderer.fonts_mut().install_discovery(r),
                Some(Err(_)) => self.renderer.fonts_mut().fallback_failed(),
            };
            self.background.fallback = None;
            self.background.fallback_since = None;
            if changed {
                crate::trace::mark_once("font_fallback_installed");
                self.renderer.invalidate_rows();
                redraw = true;
            }
            self.remember_fallbacks();
        }
        let Some(req) = self.renderer.fonts_mut().request_fallback(now) else {
            if self.renderer.fonts().fallback_ready(now + FALLBACK_RETRY) {
                // The rest of the queue, when the rate window admits it.
                host.schedule_wake(now + FALLBACK_RETRY);
            }
            return redraw;
        };
        let mut job = match &self.background.plan {
            DiscoveryPlan::Files(files) => Discovery::spawn_fallback_from_files(req, files.clone()),
            _ => Discovery::spawn_fallback(req),
        };
        let waker = self.pane().waker().clone();
        job.notify_when_done(move || waker.wake());
        self.background.fallback = Some(job);
        self.background.fallback_since = Some(now);
        host.schedule_wake(now + super::DISCOVERY_POLL);
        redraw
    }

    /// Writes the code points fallback faces drew for waiting clusters to
    /// the remembered-fallback cache, on a thread of its own (spec 14.3).
    pub(super) fn remember_fallbacks(&mut self) {
        let Some(learned) = self.renderer.fonts_mut().take_learned_fallbacks() else {
            return;
        };
        if self.background.plan != DiscoveryPlan::Off
            && let Some(path) = self.background.fallback_cache.clone()
        {
            learned.store_in_background(path);
        }
    }

    // -------------------------------------------------------------- themes

    /// `set_theme:NAME` (spec 6.1, 9.2): for the whole process until it
    /// ends, above the files' `theme` (explicit `[colors]` keys still
    /// win), surviving reloads of the files. Never written to the config
    /// file: the spec persists a theme only through the settings screen's
    /// theme picker (12.3, `Instance::apply_setting`), not from the
    /// palette (6.4).
    pub(super) fn set_theme(&mut self, host: &mut dyn Host, name: &str) -> Result<(), ActionError> {
        if !crabitty_theme::is_valid_name(name) {
            return Err(ActionError::BadArgument(format!(
                "set_theme: {name:?} is not a theme name"
            )));
        }
        if self.process.config().set_theme(Some(name.to_owned())) {
            // The watcher reloads; the reload event applies it.
            return Ok(());
        }
        // No watcher (before the first frame, or it could not start).
        let event = match self.process.config().sources() {
            Some(sources) => match crabitty_config::load(&sources) {
                Ok(l) => ReloadEvent::Applied {
                    config: Box::new(l.config),
                    changes: Vec::new(),
                    warnings: l.warnings,
                },
                Err(r) => ReloadEvent::Rejected {
                    diagnostics: r.diagnostics,
                },
            },
            None => {
                let theme = ThemeSetting::Name(name.to_owned());
                let colors = crabitty_config::theme_colors(None, &theme)
                    .map_err(|_| ActionError::BadArgument(format!("set_theme: {name:?}")))?;
                let mut c = self.config.clone();
                c.theme = theme;
                c.colors = colors;
                ReloadEvent::Applied {
                    config: Box::new(c),
                    changes: Vec::new(),
                    warnings: Vec::new(),
                }
            }
        };
        self.config_reloaded(host, event);
        Ok(())
    }

    /// The system appearance became known or changed (daily-driver spec
    /// 9.5): a `theme = { dark, light }` choice follows it on the next
    /// reload, and the startup cache records it. Shells call this after
    /// the first frame and on every change (GTK: the settings portal's
    /// `color-scheme`; Windows: `AppsUseLightTheme` and
    /// `WM_SETTINGCHANGE`). In a process with an
    /// [`Instance`](crate::instance::Instance), calling it on one window
    /// (or on the instance) is enough.
    pub fn set_prefers_dark(&mut self, prefers_dark: Option<bool>) {
        self.process.config().set_prefers_dark(prefers_dark);
        // Plugins subscribed to `appearance` (spec 6.5).
        if let Some(dark) = prefers_dark {
            self.plugin_core_event(crate::plugins::CoreEvent::Appearance(dark));
        }
    }

    /// `import_theme`'s answer: converts the chosen file (iTerm2, Base16 /
    /// Base24, Ghostty, Windows Terminal, kitty, Alacritty; spec 9.4) into
    /// theme files in the user theme directory, never overwriting one.
    pub(super) fn import_theme_file(&mut self, host: &mut dyn Host, path: &Path) {
        let text = match self.import_theme_at(path) {
            Ok(names) => {
                self.list_themes();
                format!(
                    "Imported {}; choose it with Change Theme",
                    names
                        .iter()
                        .map(|n| format!("\"{n}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
            Err(e) => format!("Theme import failed: {e}"),
        };
        self.show_banner(text, BannerKind::Warning);
        host.request_redraw();
    }

    fn import_theme_at(&self, path: &Path) -> Result<Vec<String>, String> {
        use crabitty_theme::import;
        let sources = self
            .process
            .config()
            .sources()
            .ok_or("the config directory is not known")?;
        let bytes = import::read_file(path).map_err(|e| e.to_string())?;
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let format = import::detect(&file_name)
            .or_else(|| import::sniff(&bytes))
            .ok_or("unknown colour scheme format")?;
        let stem = path
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let fallback = crabitty_theme::slug(&stem).unwrap_or_else(|| "imported".into());
        let imported =
            import::import_report(&bytes, format, &fallback).map_err(|e| e.to_string())?;
        let mut names = Vec::new();
        for i in imported {
            let name = i.theme.name.clone();
            sources.write_theme(&name, &i.to_toml(), false)?;
            names.push(name);
        }
        if names.is_empty() {
            return Err("the file holds no colour scheme".into());
        }
        Ok(names)
    }

    /// `open_config_file`: the user file in the system's handler, made
    /// from the reference config file of this system when it does not
    /// exist yet, and filled in from it when it does
    /// ([`prepare_config_file`](crate::settings::reference::prepare_config_file):
    /// every setting and default key the file does not mention is added as
    /// a comment, and no line of it is changed). A file that could not be
    /// brought up to date is opened as it is, and the banner says why.
    pub(super) fn open_config_file(&mut self, host: &mut dyn Host) -> Result<(), ActionError> {
        let path: PathBuf = self.process.config().sources().and_then(|s| s.user).ok_or(
            ActionError::Unavailable("the config file location is not known"),
        )?;
        let why = crate::settings::reference::prepare_config_file(&path)
            .err()
            .map(|e| e.to_string());
        let opened = host.open_file(&path);
        let banner = match (opened, why) {
            (true, None) => None,
            (true, Some(why)) => Some(why),
            (false, None) => Some(format!("Config file: {}", path.display())),
            (false, Some(why)) => Some(format!("Config file: {}. {why}", path.display())),
        };
        if let Some(text) = banner {
            self.show_banner(text, BannerKind::Warning);
            host.request_redraw();
        }
        Ok(())
    }

    /// `reload_config`: reads the files now. Returns whether they loaded
    /// and were applied without a problem (no error, no warning, nothing
    /// the window had to report in its banner).
    pub(super) fn reload_now(&mut self, host: &mut dyn Host) -> Result<bool, ActionError> {
        let sources = self
            .process
            .config()
            .sources()
            .ok_or(ActionError::Unavailable("the config files are not known"))?;
        let event = match crabitty_config::load(&sources) {
            Ok(l) => {
                let changes = crabitty_config::diff(&self.config, &l.config);
                ReloadEvent::Applied {
                    config: Box::new(l.config),
                    changes,
                    warnings: l.warnings,
                }
            }
            Err(r) => ReloadEvent::Rejected {
                diagnostics: r.diagnostics,
            },
        };
        let applied = matches!(event, ReloadEvent::Applied { .. });
        self.config_reloaded(host, event);
        Ok(applied && self.banner.is_none())
    }

    // ------------------------------------------------------------ windows

    /// `move_tab_to_new_window`: the selected tab leaves this window for a
    /// new one the shell creates around it.
    pub(super) fn move_tab_out(&mut self, host: &mut dyn Host) -> Result<(), ActionError> {
        if self.model.len() < 2 {
            return Err(ActionError::Unavailable("the window has one tab"));
        }
        let id = self.active_tab();
        let title = self.tab_title(id).unwrap_or_default();
        let t = self.model.active_tab();
        let tab = DetachedLayout {
            id,
            name: t.name().map(str::to_owned),
            tree: t.tree().clone(),
        };
        // The tab leaves the model like a closed one (its panes are moved,
        // not ended); the tab to the right is selected, its markers clear.
        let saved = self.model.clone();
        let close = Intent::CloseTab {
            tab: super::model::wt(id),
            confirmed: true,
        };
        if self.apply_intent(&close, Instant::now()).is_err() {
            return Err(ActionError::Unavailable("the tab cannot move"));
        }
        let panes = tab
            .tree
            .panes()
            .into_iter()
            .filter_map(|p| self.panes.remove(&p).map(|st| (p, st)))
            .collect();
        let detached = DetachedTab(Box::new(Detached {
            tab,
            panes,
            title,
            config: self.file_config.clone(),
            moved: None,
            place: None,
        }));
        self.mouse.selecting = None;
        self.link = super::LinkState::default();
        match host.move_tab_to_new_window(detached) {
            Ok(()) => {
                let t = self.active_tab();
                self.model.set_hidden(t, None);
                let p = self.focused_pane();
                if self.focused {
                    self.send_focus(p, true);
                }
                self.chrome_update(host);
                Ok(())
            }
            Err(back) => {
                // Put it back where it was.
                let back = *back.0;
                for (p, st) in back.panes {
                    self.panes.insert(p, st);
                }
                self.model.restore(saved);
                self.chrome_update(host);
                Err(ActionError::Unavailable(
                    "this shell cannot move a tab to a new window",
                ))
            }
        }
    }

    /// A window around a tab moved out of another one: its panes keep
    /// running and wake `waker` from now on.
    pub fn from_detached_tab(
        config: Config,
        tab: DetachedTab,
        renderer: Renderer,
        waker: Arc<dyn Waker>,
    ) -> Self {
        let Detached { tab, panes, .. } = *tab.0;
        // The tab's tree, name and focus come along; its markers start
        // clear. A tree the model refuses (beyond the protocol's limits,
        // which a local window does not reach) keeps its focused pane.
        let model = super::model::Model::from_tab(tab.id, tab.name, &tab.tree)
            .unwrap_or_else(|| super::model::Model::new(tab.tree.focused(), tab.id));
        let mut map = std::collections::HashMap::new();
        for (id, mut st) in panes {
            if !model.layout().contains_pane(id) {
                st.pane.terminate();
                continue;
            }
            st.pane.set_waker(waker.clone());
            st.last_drawn = None;
            map.insert(id, st);
        }
        let profiles: Vec<(PaneId, Option<String>)> = map
            .iter()
            .map(|(id, st)| (*id, st.profile.clone()))
            .collect();
        let mut w = Self::assemble(config, model, map, renderer);
        for (id, profile) in profiles {
            w.model.set_profile(id, profile);
        }
        w
    }
}

#[cfg(test)]
mod config_file_tests {
    use crate::settings::reference::{
        PrepareError, Prepared, first_line, prepare_config_file, reference_text,
    };

    /// A folder of this test's own under the system's temporary folder.
    fn scratch(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("cfgfile-{name}-{}-{nanos}", std::process::id()))
    }

    // Broken, this shows a new config file holding something else than
    // every setting and default key written out as comments, setting
    // something, or a missing folder that is never made.
    #[test]
    fn a_missing_file_is_made_from_the_reference() {
        let dir = scratch("missing");
        let path = dir.join("nested").join("config.toml");
        assert_eq!(prepare_config_file(&path), Ok(Prepared::Created));
        let text = std::fs::read_to_string(&path).expect("read");
        assert_eq!(text, reference_text(crate::keybind::System::current()));
        assert!(text.starts_with(&first_line()));
        let loaded = crabitty_config::parse_str(&text, crabitty_config::Layer::User)
            .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics));
        assert_eq!(loaded.config, crabitty_config::Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Broken, this shows the person's own file overwritten or a line of it
    // changed when "open config file" runs, or the missing settings not
    // added to it.
    #[test]
    fn a_file_that_exists_keeps_its_lines_and_gets_the_rest() {
        let dir = scratch("exists");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[cursor]\nblink = false\n").expect("write");
        assert_eq!(prepare_config_file(&path), Ok(Prepared::FilledIn));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("\n[cursor]\nblink = false\n"), "{text}");
        assert!(text.contains("\n[keybinds]\n"), "{text}");
        assert!(!text.contains("\n# blink = true\n"), "{text}");
        assert_eq!(prepare_config_file(&path), Ok(Prepared::AsItWas));
        assert_eq!(std::fs::read_to_string(&path).expect("read"), text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Broken, this shows a file over the size cap rewritten, or no word
    // for the person about why it was left as it is.
    #[test]
    fn a_file_left_alone_says_why() {
        let dir = scratch("large");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("config.toml");
        let big = "#".repeat((crabitty_config::edit::MAX_CONFIG_BYTES + 1) as usize);
        std::fs::write(&path, &big).expect("write");
        let e = prepare_config_file(&path).expect_err("too large");
        assert_eq!(e, PrepareError::TooLarge);
        assert!(e.to_string().contains("1 MiB"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), big);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod button_tooltip_tests {
    use std::sync::Arc;

    use crabitty_config::Config;
    use crabitty_render::{Renderer, SurfaceSize};
    use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

    use super::TerminalWindow;
    use crate::chrome::{CaptionButton, ChromeHit};
    use crate::keybind::System;
    use crate::{Pane, Waker};

    struct NoWake;

    impl Waker for NoWake {
        fn wake(&self) {}
    }

    fn window(config: Config) -> TerminalWindow {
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
            height: 600,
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
        w
    }

    // Broken, this shows the strip's buttons without a tooltip, or the
    // new-tab button's tooltip without the key that opens a tab.
    #[test]
    fn the_strip_buttons_say_what_they_do() {
        let w = window(Config::default());
        let key = w
            .keymap
            .chord_for(&crabitty_config::ActionRef::parse("new_tab").expect("id"))
            .map(|c| c.label(System::current()));
        let tip = w.chrome_tooltip(ChromeHit::NewTab).expect("new tab");
        match key {
            Some(k) => assert_eq!(tip, format!("New tab ({k})")),
            None => assert_eq!(tip, "New tab"),
        }
        assert_eq!(
            w.chrome_tooltip(ChromeHit::Caption(CaptionButton::Minimize))
                .as_deref(),
            Some("Minimise")
        );
        assert_eq!(
            w.chrome_tooltip(ChromeHit::Caption(CaptionButton::Maximize))
                .as_deref(),
            Some("Maximise")
        );
        assert!(
            w.chrome_tooltip(ChromeHit::Caption(CaptionButton::Close))
                .is_some_and(|t| t.starts_with("Close window"))
        );
        assert!(w.chrome_tooltip(ChromeHit::ProfileMenu).is_some());
        assert_eq!(w.chrome_tooltip(ChromeHit::Drag), None);
        assert_eq!(w.chrome_tooltip(ChromeHit::Client), None);
    }
}
