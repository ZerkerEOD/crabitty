//! The window's side of plugin UI (`docs/specs/plugins.md` 6.6, 7.2, 9.1):
//! status segments and the high-risk indicator in the strip, status
//! clicks, plugin confirm prompts and palette prompts, each attributed in
//! host-drawn text, and answers sent back through the process's bridge.
//!
//! Draining [`PluginRequest`](crate::plugins::PluginRequest)s is the
//! window's request loop; these are the calls it makes:
//! `ContributionsChanged` → [`TerminalWindow::refresh_plugin_status`],
//! `Confirm` → [`TerminalWindow::plugin_confirm`], `TextPrompt` and `Pick`
//! → [`TerminalWindow::open_plugin_prompt`], `ClosePrompt` →
//! [`TerminalWindow::close_plugin_prompt`].

use std::time::{Duration, Instant};

use crabitty_config::ActionRef;

use super::{BannerKind, PaletteState, Pending, TerminalWindow};
use crate::calm::PillKey;
use crate::chrome::{StatusChrome, StatusWidth, status_icon};
use crate::palette::Palette;
use crate::plugin_ui::{self, PluginPrompt, StatusBoard};
use crate::plugins::{Invocation, PluginSummary, StatusSegment, UiEvent};
use crate::{ConfirmRequest, Host, PromptId};

/// Keys typed into a plugin's palette prompt in its first moments are
/// ignored, so a prompt that opens while the user is typing in the
/// terminal (a password, say) does not capture the rest of the line (our
/// choice; the user sees the prompt before it takes input).
pub const PROMPT_ARM_DELAY: Duration = Duration::from_millis(400);

/// Plugin UI state of one window.
#[derive(Debug, Default)]
pub(super) struct PluginUiState {
    pub(super) board: StatusBoard,
    pub(super) indicator: Option<String>,
    pub(super) summaries: Vec<PluginSummary>,
    /// When the open plugin prompt starts taking keys.
    pub(super) armed_at: Option<Instant>,
}

/// Whether `tip` has every word of `text`; of a word its plugin cut
/// already, both ends.
fn holds(tip: &str, text: &str) -> bool {
    text.split([' ', '\u{2026}']).all(|part| tip.contains(part))
}

impl TerminalWindow {
    /// Re-reads the bridge's contributions: this window's status segments
    /// and the indicator (on `PluginRequest::ContributionsChanged`).
    pub fn refresh_plugin_status(&mut self, host: &mut dyn Host, now: Instant) {
        let c = self.process.with_plugin_bridge(|b| b.contributions());
        let (segments, plugins) = c
            .map(|c| (c.status.clone(), c.plugins.clone()))
            .unwrap_or_default();
        self.set_plugin_status(host, &segments, &plugins, now);
    }

    /// Takes the plugins' status segments and summaries (the indicator
    /// lights while a summary has `high_risk_active`). Updates of one item
    /// are coalesced and settle ([`StatusBoard`]: a change towards warning
    /// or error at once, any other at most once a second); a waiting
    /// update is shown from [`on_wake`](Self::on_wake) at its deadline.
    pub fn set_plugin_status(
        &mut self,
        host: &mut dyn Host,
        segments: &[StatusSegment],
        plugins: &[PluginSummary],
        now: Instant,
    ) {
        let st = &mut self.plugin_ui;
        let before = st.board.generation();
        let next = st.board.update(segments, now);
        st.summaries = plugins.to_vec();
        let indicator = plugin_ui::indicator_label(plugins);
        let changed = indicator != st.indicator || before != st.board.generation();
        st.indicator = indicator;
        if let Some(t) = next {
            host.schedule_wake(t);
        }
        if changed {
            self.chrome_update(host);
        }
    }

    /// Shows coalesced status updates whose time has come.
    pub(super) fn plugin_status_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let (changed, next) = self.plugin_ui.board.tick(now);
        if let Some(t) = next {
            host.schedule_wake(t);
        }
        changed
    }

    /// The indicator's label while a plugin uses a high-risk capability.
    pub fn plugin_indicator(&self) -> Option<&str> {
        self.plugin_ui.indicator.as_deref()
    }

    /// The segments shown in this window, in strip order, with their
    /// actions.
    pub fn plugin_status(&self) -> Vec<StatusSegment> {
        self.plugin_ui.board.visible(self.id)
    }

    /// The plugin segment at `index` of the strip's status list (which
    /// starts with a session window's chip).
    pub(super) fn plugin_segment_at(&self, index: usize) -> Option<StatusSegment> {
        let index = index.checked_sub(self.session_status().len())?;
        self.plugin_status().into_iter().nth(index)
    }

    /// The tooltip of the status item at `index` of the strip's status
    /// list: for the first, the window's label, everything it may not
    /// have room to show; otherwise the text its plugin sent (sanitised
    /// and cut by the board), and when it sent none, the item's whole text
    /// where its icon stands in for it or the strip had to cut it. A cut
    /// text that the plugin's own tooltip does not hold goes before it:
    /// what the strip leaves out can always be read here. `None` otherwise.
    pub(super) fn status_tooltip(&self, index: usize) -> Option<String> {
        if index == 0 {
            return Some(self.chip_tooltip());
        }
        if let Some(t) = self.sharing_tooltip(index) {
            return Some(t);
        }
        if let Some(t) = self.controls_tooltip(index) {
            return Some(t);
        }
        let s = self.plugin_segment_at(index)?;
        let short = self.icons() && s.icon.is_some();
        let cut = self.status_is_cut(index);
        match s.tooltip {
            Some(tip) if cut => {
                let drawn = match (&s.short, short) {
                    (Some(t), true) => t,
                    _ => &s.text,
                };
                Some(if holds(&tip, drawn) {
                    tip
                } else {
                    format!("{}\n{tip}", s.text)
                })
            }
            Some(tip) => Some(tip),
            None => ((short || cut) && !s.text.is_empty()).then_some(s.text),
        }
    }

    /// Whether the strip draws only a part of the text of the status item at
    /// `index` of the whole status list.
    fn status_is_cut(&self, index: usize) -> bool {
        let model = self.chrome_model();
        let layout = self.strip_layout();
        layout
            .status
            .iter()
            .zip(&layout.status_labels)
            .find(|((i, _), _)| self.status_index_of_strip(*i) == index)
            .is_some_and(|((i, _), drawn)| model.status.get(*i).is_some_and(|s| s.text != *drawn))
    }

    /// The indicator's tooltip: each plugin it is lit for and what it is
    /// doing.
    pub(super) fn indicator_tooltip(&self) -> Option<String> {
        plugin_ui::indicator_tooltip(&self.plugin_ui.summaries)
    }

    /// The plugins' items as pills: an item whose plugin named an icon
    /// shows the icon, and with `tabs.status_pills = "icons"` its short
    /// text (or the icon alone) in place of its text; an item without an
    /// icon shows its text.
    pub(super) fn status_chrome(&self) -> Vec<StatusChrome> {
        let icons = self.icons();
        self.plugin_status()
            .into_iter()
            .map(|s| {
                let icon = s.icon.map(status_icon);
                let text = match (&icon, icons) {
                    (Some(_), true) => s.short.clone().unwrap_or_default(),
                    _ => s.text.clone(),
                };
                StatusChrome {
                    text,
                    tone: s.tone,
                    icon,
                    right: s.right,
                    priority: s.priority,
                    clickable: s.action.is_some(),
                    width: StatusWidth::Plugin,
                    key: Some(PillKey::Plugin {
                        plugin: s.plugin,
                        item: s.item,
                    }),
                    min_width: 0,
                }
            })
            .collect()
    }

    /// What the process knows about `plugin` (name, trust).
    pub fn plugin_summary(&self, plugin: &str) -> Option<PluginSummary> {
        if let Some(s) = self.plugin_ui.summaries.iter().find(|s| s.id == plugin) {
            return Some(s.clone());
        }
        self.process
            .with_plugin_bridge(|b| b.contributions())
            .and_then(|c| c.plugins.iter().find(|s| s.id == plugin).cloned())
    }

    /// How `plugin` is named on its prompts.
    pub fn plugin_attribution(&self, plugin: &str) -> String {
        plugin_ui::attribution(self.plugin_summary(plugin).as_ref(), plugin)
    }

    /// A status segment was clicked: its action runs through the bridge
    /// (activating the plugin; `onCommand`). Only an action of the
    /// segment's own plugin runs.
    pub(super) fn status_clicked(&mut self, host: &mut dyn Host, index: usize) {
        let Some(seg) = self.plugin_segment_at(index) else {
            return;
        };
        let Some(action) = seg.action else {
            return;
        };
        self.run_status_action(host, &seg.plugin, &action);
    }

    /// Runs `action` of `plugin` through the bridge.
    fn run_status_action(&mut self, host: &mut dyn Host, plugin: &str, action: &ActionRef) {
        let owner = action.id().rsplit_once('.').map(|(p, _)| p);
        if owner != Some(plugin) {
            self.show_banner(
                format!("{plugin}: not one of its actions: {}", action.as_str()),
                BannerKind::Warning,
            );
            host.request_redraw();
            return;
        }
        self.views.person_asked();
        let invocation = Invocation {
            window: Some(self.id),
            pane: Some(self.focused_pane()),
        };
        match self
            .process
            .with_plugin_bridge(|b| b.run_action(action, invocation))
        {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                self.show_banner(format!("{}: {e}", action.as_str()), BannerKind::Warning);
                host.request_redraw();
            }
            None => {
                self.show_banner("Plugins are not running".into(), BannerKind::Warning);
                host.request_redraw();
            }
        }
    }

    /// Sends what the user did in a plugin's UI to the bridge.
    pub fn plugin_ui_event(&mut self, plugin: &str, event: UiEvent) {
        self.process
            .with_plugin_bridge(|b| b.ui_event(plugin, event));
    }

    /// A plugin's yes/no question (`PluginRequest::Confirm`): asked
    /// through [`Host::confirm`] with the plugin named in the heading
    /// ([`plugin_ui::attributed_confirm`]); the answer goes back as
    /// `UiEvent::Confirmed`, or `Cancelled` when the shell cannot ask.
    pub fn plugin_confirm(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        prompt: u64,
        request: &ConfirmRequest,
    ) {
        let who = self.plugin_attribution(plugin);
        let req = plugin_ui::attributed_confirm(&who, request);
        let id = PromptId(self.next_token);
        self.next_token += 1;
        if host.confirm(id, &req) {
            self.closes.insert(
                id,
                Pending::PluginConfirm {
                    plugin: plugin.to_owned(),
                    prompt,
                },
            );
        } else {
            self.plugin_ui_event(plugin, UiEvent::Cancelled(prompt));
        }
    }

    /// Opens a plugin's text or pick prompt in the palette (replacing
    /// whatever the palette showed; a plugin prompt it showed is
    /// cancelled). Keys are ignored for [`PROMPT_ARM_DELAY`].
    pub fn open_plugin_prompt(&mut self, host: &mut dyn Host, prompt: PluginPrompt) {
        self.close_palette(host, false);
        self.palette = Some(PaletteState {
            palette: Palette::plugin_prompt(&prompt),
            previewing: false,
        });
        self.plugin_ui.armed_at = Some(Instant::now() + PROMPT_ARM_DELAY);
        self.preedit = None;
        host.request_redraw();
    }

    /// Closes a plugin's prompt if it is the one open (the plugin closed
    /// it: `Cancelled` is delivered, as the WIT says).
    pub fn close_plugin_prompt(&mut self, host: &mut dyn Host, plugin: &str, prompt: u64) {
        let open = self
            .palette
            .as_ref()
            .and_then(|p| p.palette.plugin_prompt_id())
            .is_some_and(|(p, id)| p == plugin && id == prompt);
        if open {
            self.close_palette(host, false);
        }
    }

    /// Whether the open plugin prompt ignores keys still.
    pub(super) fn plugin_prompt_disarmed(&self, now: Instant) -> bool {
        let plugin = self
            .palette
            .as_ref()
            .is_some_and(|p| p.palette.plugin_prompt_id().is_some());
        plugin && self.plugin_ui.armed_at.is_some_and(|t| now < t)
    }

    /// Lets the open plugin prompt take keys at once (tests).
    pub fn arm_plugin_prompt(&mut self) {
        self.plugin_ui.armed_at = None;
    }

    /// The answer to a [`Host::confirm`] asked for a plugin.
    pub(super) fn answer_plugin_confirm(&mut self, plugin: &str, prompt: u64, yes: bool) {
        self.plugin_ui_event(plugin, UiEvent::Confirmed(prompt, yes));
    }
}
