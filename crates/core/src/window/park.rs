//! Parked panes and the shell jobs list in the window
//! (`docs/specs/background-tasks.md`): parking, restoring, dismissing,
//! the tray band (size, drawing, pointer), parked panes' events and
//! notices, the Ctrl+Z park, the job reports, the jobs indicator and the
//! `fg`/`bg` actions.

use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_config::model::ConfirmClose;
use crabitty_pty::{ExitStatus, WinSize};
use crabitty_render::{ChromeItem, ChromeText, RectKind, TextAlign};
use crabitty_session_proto::intent::{
    Intent, ParkReason, RestoreHow, TaskSelector as WireSelector,
};
use crabitty_vt_core::Screen;
use crabitty_vt_core::grid::PromptKind;
use crabitty_vt_core::input::{Key, KeyEvent, Modifiers, MouseButton, MouseTracking};

use super::actions::intent_text;
use super::model::{spawned, wp};
use super::{BannerKind, CloseTarget, Pending, TerminalWindow};
use crate::action::{ActionError, Category, Entry};
use crate::chrome::{ChromeColors, px};
use crate::input::{MouseInput, MouseInputKind};
use crate::instance::PaneRequest;
use crate::jobs::{JobState, TypingFacts};
use crate::layout::{Axis, LayoutError, PaneId, Rect, TabId};
use crate::notify::Trigger;
use crate::palette::PaletteMode;
use crate::park::{
    CTRL_Z_DOUBLE, CtrlZ, CtrlZFacts, PREVIEW_INTERVAL, ParkedTask, TITLE_MAX_CHARS, TaskSelector,
    TaskState, TrayError, ctrl_z_decision, preview_lines,
};
use crate::profile::is_wsl;
use crate::tray::{TaskView, TrayHit, TrayLayout, TrayView, band_height, tray_items};
use crate::{ConfirmRequest, Host, MenuItem, PointerShape, PromptId};

/// Where a restored pane goes (spec 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RestoreTarget {
    /// Into the focused pane's place.
    Here,
    /// As a split right of the focused pane.
    Split,
    /// As a new tab.
    Tab,
}

/// Rows the panes keep at least before the expanded band collapses, and
/// before the collapsed band hides (spec 4.1).
const ROOM_EXPANDED: u32 = 4;
const ROOM_COLLAPSED: u32 = 2;

/// Running parked tasks named in a close confirmation.
const NAMED_IN_CONFIRM: usize = 3;

/// The elapsed time on running cards is redrawn this often.
const TICK: Duration = Duration::from_secs(1);

/// Tray state of the window that is not the model (pointer, timers).
#[derive(Clone, Debug, Default)]
pub(super) struct TrayUi {
    /// What the pointer is over.
    pub hover: Option<TrayHit>,
    /// What a left press started on.
    pub pressed: Option<TrayHit>,
    /// The last Ctrl+Z that parked: when, the parked pane, its
    /// replacement (spec 8, double press).
    pub ctrl_z: Option<(Instant, PaneId, PaneId)>,
    /// When the elapsed times are redrawn next.
    pub tick: Option<Instant>,
}

fn menu_item(label: &str, action: String) -> MenuItem {
    MenuItem::Action {
        label: label.into(),
        action: ActionRef::parse(&action).unwrap_or_else(|_| ActionRef::none()),
        chord: None,
        enabled: true,
    }
}

impl TerminalWindow {
    // ------------------------------------------------------- accessors

    /// The parked tasks of this window (tray order: oldest first).
    pub fn tray(&self) -> &crate::park::Tray {
        &self.tray
    }

    /// The parked panes, in tray order.
    pub fn parked_panes(&self) -> Vec<PaneId> {
        self.tray.panes()
    }

    /// A pane's shell jobs state (spec 7).
    pub fn pane_jobs(&self, id: PaneId) -> Option<&crate::jobs::PaneJobs> {
        self.panes.get(&id).map(|s| &s.jobs)
    }

    /// The band's layout, when it shows.
    pub fn tray_layout(&self) -> Option<TrayLayout> {
        let h = self.tray_height_now();
        if h == 0 {
            return None;
        }
        let g = self.renderer.geometry();
        let band = [0, g.surface.height.saturating_sub(h), g.surface.width, h];
        Some(TrayLayout::compute(
            &self.tray_view(Instant::now()),
            band,
            g.surface.scale.0,
        ))
    }

    /// Whether the band shows previews now (expanded and room for them).
    pub fn tray_expanded_now(&self) -> bool {
        let h = self.tray_height_now();
        h > 0 && h == self.tray_band(true)
    }

    fn tray_band(&self, expanded: bool) -> u32 {
        let g = self.renderer.geometry();
        band_height(
            expanded,
            self.preview_rows(),
            u32::from(g.cell_height),
            g.surface.scale.0,
        )
    }

    fn preview_rows(&self) -> u16 {
        let (lo, hi) = crate::park::PREVIEW_ROWS_RANGE;
        self.config.parking.preview_rows.clamp(lo, hi)
    }

    /// The band's height with `tasks` parked tasks (spec 4.1: collapses,
    /// then hides, when the panes would keep too few rows).
    pub(super) fn tray_height_for(&self, tasks: usize) -> u32 {
        if tasks == 0 {
            return 0;
        }
        let g = self.renderer.geometry();
        let cell = u32::from(g.cell_height).max(1);
        let total = g.surface.height.saturating_sub(self.strip_height_now());
        if self.tray.expanded && self.config.parking.preview {
            let h = self.tray_band(true);
            if total >= h + ROOM_EXPANDED * cell {
                return h;
            }
        }
        let h = self.tray_band(false);
        if total >= h + ROOM_COLLAPSED * cell {
            h
        } else {
            0
        }
    }

    pub(super) fn tray_height_now(&self) -> u32 {
        self.tray_height_for(self.tray.len())
    }

    // --------------------------------------------------------- drawing

    fn tray_view(&self, now: Instant) -> TrayView {
        TrayView {
            tasks: self
                .tray
                .tasks()
                .iter()
                .map(|t| TaskView {
                    id: t.pane,
                    title: t.title.clone(),
                    status: t.status(now),
                    bell: t.bell,
                    activity: t.activity && t.state.is_running(),
                    unseen: t.unseen,
                    failed: matches!(
                        t.state,
                        TaskState::Done { exit: Some(c) } if c != 0
                    ) || matches!(
                        t.state,
                        TaskState::Ended {
                            signal: Some(_),
                            ..
                        }
                    ),
                    preview: t.preview.clone(),
                })
                .collect(),
            expanded: self.tray_expanded_now(),
            preview_rows: self.preview_rows(),
            focused: self.focused,
        }
    }

    /// The band's chrome items (empty when it does not show).
    pub(super) fn tray_chrome(&self, now: Instant) -> Vec<ChromeItem> {
        let Some(layout) = self.tray_layout() else {
            return Vec::new();
        };
        let g = self.renderer.geometry();
        let colors = self.chrome_colors();
        tray_items(
            &self.tray_view(now),
            &layout,
            &colors,
            self.tray_ui.hover.unwrap_or(TrayHit::None),
            g.surface.scale.0,
            u32::from(g.cell_height),
            &|s| self.renderer.chrome_text_width(s),
        )
    }

    // ------------------------------------------------------------ model

    /// The tray as shown follows the model's tray (`model`): membership,
    /// order, state, markers and titles come from it; previews, times and
    /// the expanded flag are the window's. A card new to the window starts
    /// its times at `now`.
    pub(super) fn sync_tray(&mut self, now: Instant) {
        let mut old: Vec<ParkedTask> = self
            .tray
            .panes()
            .into_iter()
            .filter_map(|p| self.tray.remove(p))
            .collect();
        for c in self.model.tray() {
            let mut t = match old.iter().position(|t| t.pane == c.pane()) {
                Some(i) => old.swap_remove(i),
                None => ParkedTask::new(c.pane(), c.from_tab(), now, c.task_state()),
            };
            t.from_tab = c.from_tab();
            t.state = c.task_state();
            t.bell = c.bell();
            t.activity = c.activity();
            t.unseen = c.unseen();
            c.title().clone_into(&mut t.title);
            // The model holds at most as many tasks as the tray.
            let _ = self.tray.push(t);
        }
    }

    /// Gives the model's card of a newly parked pane the window's facts
    /// (state, title: background-tasks 4.1, 4.3) and the shown task its
    /// start time.
    fn adopt_task(&mut self, task: &ParkedTask, now: Instant) {
        let id = task.pane;
        self.model
            .set_task_state(id, task.state, Some(task.started));
        self.model.set_task_title(id, &task.title);
        self.sync_tray(now);
        if let Some(t) = self.tray.get_mut(id) {
            t.started = task.started;
        }
    }

    /// The user looked at the tray: every card's markers clear.
    fn mark_tray_seen(&mut self) {
        let _ = self.apply_intent(&Intent::ToggleTraySeen, Instant::now());
    }

    // -------------------------------------------------------- parking

    /// A parked task's title (spec 4.1): the running command line, else
    /// the pane's title, profile title or program name.
    fn task_title(&self, id: PaneId) -> String {
        let Some(st) = self.panes.get(&id) else {
            return String::new();
        };
        let candidates = [
            st.prompt.command.as_deref(),
            Some(st.title.as_str()),
            st.profile_title.as_deref(),
            Some(st.program.as_str()),
        ];
        candidates
            .into_iter()
            .flatten()
            .map(|s| crate::notify::sanitize(s, TITLE_MAX_CHARS))
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| "pane".into())
    }

    /// A new task for `id`, parked now from `tab`.
    fn new_task(&self, id: PaneId, tab: TabId, now: Instant) -> ParkedTask {
        let st = &self.panes[&id];
        let state = match st.exited {
            Some(status) => ended(status),
            None if st.prompt.output.is_some() || !st.integrated => TaskState::Running,
            None => TaskState::Idle,
        };
        let mut task = ParkedTask::new(id, tab, now, state);
        task.started = st
            .prompt
            .output
            .filter(|_| state.is_running())
            .unwrap_or(now);
        task.title = self.task_title(id);
        task
    }

    /// `park_pane` (spec 3): the focused pane goes into the tray and a new
    /// shell of its profile takes its place. Returns the replacement, or
    /// `None` when parking was refused (the banner says why).
    pub(super) fn park_focused(
        &mut self,
        host: &mut dyn Host,
    ) -> Result<Option<PaneId>, ActionError> {
        self.park_with(host, ParkReason::User)
    }

    /// [`park_focused`](Self::park_focused) for `reason`.
    fn park_with(
        &mut self,
        host: &mut dyn Host,
        reason: ParkReason,
    ) -> Result<Option<PaneId>, ActionError> {
        let id = self.focused_pane();
        if self.is_session() {
            // The daemon parks and starts the replacement (remote-sessions
            // 5.7); the tray follows its next document.
            let park = Intent::Park {
                pane: wp(id),
                reason,
            };
            self.session_intent(park, Instant::now());
            if self.can_park() {
                self.first_park_hint();
            }
            return Ok(None);
        }
        if self.tray.is_full() {
            self.show_banner(TrayError::Full.to_string(), BannerKind::Warning);
            host.request_redraw();
            return Ok(None);
        }
        if self.state(id).exited.is_some() {
            self.show_banner(
                "The program in this pane has ended. Close the pane instead.".into(),
                BannerKind::Warning,
            );
            host.request_redraw();
            return Ok(None);
        }
        if !self.model.active_tab().tree().is_single() {
            return Ok(self.park_closing_slot(host, id, reason));
        }
        let profile = self.state(id).profile.clone();
        let (profile, config) = self.profile_config(profile.as_deref())?;
        // The replacement's size: the parked pane's rectangle once the
        // band shows.
        let g = self.renderer.geometry();
        let strip = self.strip_height_now();
        let band = self.tray_height_for(self.tray.len() + 1);
        let bounds = [
            0,
            strip,
            g.surface.width,
            g.surface.height.saturating_sub(strip + band),
        ];
        let rect = self
            .model
            .active_tab()
            .tree()
            .layout(bounds, &self.layout_params())
            .rect_of(id)
            .unwrap_or(bounds);
        let grid = self.geometry_in(rect);
        let wsl = is_wsl(profile.as_deref(), &config);
        let req = PaneRequest {
            working_directory: self.inherited_cwd(self.config.splits.working_directory, wsl),
            profile,
            config,
            command: Vec::new(),
            size: WinSize {
                cols: grid.grid.cols,
                rows: grid.grid.rows,
                pixel_width: grid.grid.cols.saturating_mul(grid.cell_width),
                pixel_height: grid.grid.rows.saturating_mul(grid.cell_height),
            },
            notes: Vec::new(),
            restored_text: Vec::new(),
        };
        let pane = match self.spawn(&req) {
            Ok(p) => p,
            Err(e) => {
                self.show_banner(format!("Cannot park the pane: {e}"), BannerKind::Warning);
                host.request_redraw();
                return Ok(None);
            }
        };
        let now = Instant::now();
        let tab = self.active_tab();
        let task = self.new_task(id, tab, now);
        // The replacement takes the parked pane's leaf (`model`).
        let park = Intent::Park {
            pane: wp(id),
            reason,
        };
        let new = match self.apply_intent(&park, now) {
            Ok(fx) => spawned(&fx),
            Err(e) => {
                pane.terminate();
                self.show_banner(intent_text(&e), BannerKind::Warning);
                host.request_redraw();
                return Ok(None);
            }
        };
        let Some(new) = new else {
            return Err(ActionError::Unavailable(
                "the focused pane cannot be parked",
            ));
        };
        self.insert_pane(new, pane, &req);
        self.adopt_task(&task, now);
        self.leave_view(id);
        if self.focused {
            self.send_focus(id, false);
            self.send_focus(new, true);
        }
        self.reset_blink(host);
        self.first_park_hint();
        self.chrome_update(host);
        Ok(Some(new))
    }

    /// Parks `id`, a pane of a tab of several: the layout closes its slot
    /// and starts nothing; the pane focused before it takes the focus.
    /// Returns that pane, or `None` when the layout refused (the banner
    /// says why).
    fn park_closing_slot(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        reason: ParkReason,
    ) -> Option<PaneId> {
        let now = Instant::now();
        let tab = self.active_tab();
        let task = self.new_task(id, tab, now);
        let park = Intent::Park {
            pane: wp(id),
            reason,
        };
        if let Err(e) = self.apply_intent(&park, now) {
            self.show_banner(intent_text(&e), BannerKind::Warning);
            host.request_redraw();
            return None;
        }
        let next = self.focused_pane();
        self.adopt_task(&task, now);
        self.leave_view(id);
        if self.focused {
            self.send_focus(id, false);
            self.send_focus(next, true);
        }
        self.reset_blink(host);
        self.first_park_hint();
        self.chrome_update(host);
        Some(next)
    }

    /// Whether `park_pane` can work in this window now: the tray has room,
    /// and in a session window the attachment may change the layout and
    /// the session is not an adopted tmux session (tmux has no tray).
    pub(super) fn can_park(&self) -> bool {
        if self.tray.is_full() {
            return false;
        }
        self.session_info()
            .is_none_or(|i| !i.tmux && i.role != crate::session::Role::ReadOnly)
    }

    /// Whether a parked pane can be restored: one is parked and the window
    /// may change the layout.
    pub(super) fn can_restore(&self) -> bool {
        !self.tray.is_empty()
            && self
                .session_info()
                .is_none_or(|i| i.role != crate::session::Role::ReadOnly)
    }

    /// How a parked pane comes back, as the end of a banner: the chord
    /// bound to `restore_parked`, or a click on its card when none is
    /// bound.
    fn restore_how(&self) -> String {
        ActionRef::parse("restore_parked")
            .ok()
            .and_then(|a| self.keymap.chord_for(&a))
            .map_or_else(
                || "Click its card in the tray to bring it back.".to_owned(),
                |c| format!("Press {c} or click its card to bring it back."),
            )
    }

    /// The first park since the application started says how to bring the
    /// pane back, once (nothing on disk remembers it).
    fn first_park_hint(&mut self) {
        if self
            .process
            .with(|u| std::mem::replace(&mut u.park_hinted, true))
        {
            return;
        }
        let how = self.restore_how();
        self.show_banner(format!("Pane parked. {how}"), BannerKind::Warning);
    }

    /// Pointer and link state that named a pane leaving the layout.
    fn leave_view(&mut self, id: PaneId) {
        if self.mouse.selecting == Some(id) {
            self.mouse.selecting = None;
        }
        if self.link.pane == Some(id) {
            self.link = super::LinkState::default();
        }
        self.ime_area = None;
        if let Some(st) = self.panes.get_mut(&id) {
            st.last_drawn = None;
        }
    }

    // ------------------------------------------------------ restoring

    fn resolve_task(
        &mut self,
        host: &mut dyn Host,
        sel: TaskSelector,
    ) -> Result<Option<PaneId>, ActionError> {
        match self.tray.resolve(sel) {
            Ok(p) => Ok(Some(p)),
            Err(TrayError::Ambiguous) => {
                self.open_palette(host, PaletteMode::Parked);
                Ok(None)
            }
            Err(_) if self.tray.is_empty() => Err(ActionError::Unavailable("no parked tasks")),
            Err(_) => Err(ActionError::Unavailable("no such parked task")),
        }
    }

    /// `restore_parked`, `restore_parked_split`, `restore_parked_tab`
    /// (spec 5).
    pub(super) fn restore_parked(
        &mut self,
        host: &mut dyn Host,
        sel: TaskSelector,
        target: RestoreTarget,
    ) -> Result<(), ActionError> {
        let Some(parked) = self.resolve_task(host, sel)? else {
            return Ok(());
        };
        match target {
            RestoreTarget::Here => {
                let place = self.focused_pane();
                self.swap_in(host, parked, place);
            }
            RestoreTarget::Split => {
                // The minimum size is the window's, in pixels (`model`).
                let bounds = self.content_bounds_for(self.tray.len() - 1);
                let params = self.layout_params();
                let at = self.focused_pane();
                let mut probe = self.model.active_tab().tree().clone();
                match probe.split(at, Axis::Horizontal, parked, bounds, &params) {
                    Ok(()) => {}
                    Err(LayoutError::TooSmall) => {
                        self.show_banner(LayoutError::TooSmall.to_string(), BannerKind::Warning);
                        host.request_redraw();
                        return Ok(());
                    }
                    Err(_) => {
                        return Err(ActionError::Unavailable("the focused pane cannot split"));
                    }
                }
                let restore = Intent::RestoreParked {
                    selector: WireSelector::Pane(wp(parked)),
                    how: RestoreHow::Split,
                };
                // The layout picks the side in the window's pixels.
                if let Err(e) = self.apply_intent_in(&restore, Instant::now()) {
                    self.show_banner(intent_text(&e), BannerKind::Warning);
                    host.request_redraw();
                    return Ok(());
                }
                self.focus_changed(host, at, parked);
            }
            RestoreTarget::Tab => {
                let now = Instant::now();
                let old = self.focused_pane();
                let old_tab = self.active_tab();
                // The model places and selects the tab
                // (`tabs.new_tab_position`).
                let restore = Intent::RestoreParked {
                    selector: WireSelector::Pane(wp(parked)),
                    how: RestoreHow::Tab,
                };
                if let Err(e) = self.apply_intent(&restore, now) {
                    self.show_banner(intent_text(&e), BannerKind::Warning);
                    host.request_redraw();
                    return Ok(());
                }
                self.tab_shown(host, old, old_tab, now);
            }
        }
        if let Some(st) = self.panes.get_mut(&parked) {
            st.last_drawn = None;
        }
        self.chrome_update(host);
        Ok(())
    }

    /// The content area with `tasks` parked tasks.
    fn content_bounds_for(&self, tasks: usize) -> Rect {
        let g = self.renderer.geometry();
        let strip = self.strip_height_now();
        let band = self.tray_height_for(tasks);
        [
            0,
            strip,
            g.surface.width,
            g.surface.height.saturating_sub(strip + band),
        ]
    }

    /// `parked` takes the place of `place`, the selected tab's focused
    /// pane; `place` is parked in its turn.
    fn swap_in(&mut self, host: &mut dyn Host, parked: PaneId, place: PaneId) {
        let now = Instant::now();
        if !self.model.is_parked(parked) || place != self.focused_pane() {
            return;
        }
        let restore = Intent::RestoreParked {
            selector: WireSelector::Pane(wp(parked)),
            how: RestoreHow::Replace,
        };
        if self.apply_intent(&restore, now).is_err() {
            return;
        }
        self.swapped(host, parked, place, now);
    }

    /// After the model put `parked` in `place`'s leaf: `place` was ended
    /// (it is no longer in the model) or parked in its turn.
    fn swapped(&mut self, host: &mut dyn Host, parked: PaneId, place: PaneId, now: Instant) {
        self.leave_view(place);
        if self.model.is_parked(place) {
            let tab = self.active_tab();
            let t = self.new_task(place, tab, now);
            self.adopt_task(&t, now);
            if self.focused {
                self.send_focus(place, false);
            }
        } else {
            if let Some(st) = self.panes.remove(&place) {
                st.pane.terminate();
            }
            self.forget_pane(place);
        }
        if self.focused {
            self.send_focus(parked, true);
        }
        if let Some(st) = self.panes.get_mut(&parked) {
            st.last_drawn = None;
        }
        self.reset_blink(host);
        self.chrome_update(host);
    }

    /// The last pane of the last tab closes while tasks are parked (spec
    /// 6): the most recently parked one takes its place instead of the
    /// window closing. Returns whether it did.
    pub(super) fn restore_instead_of_closing(
        &mut self,
        host: &mut dyn Host,
        closing: PaneId,
    ) -> bool {
        if self.tray.resolve(TaskSelector::Last).is_err() {
            return false;
        }
        let shown = self.tray.clone();
        let now = Instant::now();
        // The model restores its most recently parked task in the place.
        let close = Intent::ClosePane {
            pane: wp(closing),
            confirmed: true,
        };
        if self.apply_intent(&close, now).is_err() || self.model.is_parked(closing) {
            return false;
        }
        let parked = self.focused_pane();
        let title = shown
            .get(parked)
            .map(|t| t.title.clone())
            .unwrap_or_default();
        self.swapped(host, parked, closing, now);
        self.show_banner(
            format!("The last pane closed, so the parked task \"{title}\" came back."),
            BannerKind::Warning,
        );
        true
    }

    // ----------------------------------------------------- dismissing

    /// `dismiss_parked` (spec 5): ends the task's pane, asking first per
    /// `tabs.confirm_close` when it still runs.
    pub(super) fn dismiss_parked(
        &mut self,
        host: &mut dyn Host,
        sel: TaskSelector,
    ) -> Result<(), ActionError> {
        let Some(id) = self.resolve_task(host, sel)? else {
            return Ok(());
        };
        let running = self.parked_running(id);
        let ask = match self.config.tabs.confirm_close {
            ConfirmClose::Never => false,
            ConfirmClose::Always => true,
            ConfirmClose::Running => running,
        };
        if !ask {
            self.dismiss_now(host, id);
            return Ok(());
        }
        let title = self
            .tray
            .get(id)
            .map(|t| t.title.clone())
            .unwrap_or_default();
        let prompt = PromptId(self.next_token);
        self.next_token += 1;
        let request = ConfirmRequest {
            title: "Dismiss this parked task?".into(),
            detail: format!("\"{title}\" is still running. Dismissing it ends the program."),
            accept: "Dismiss".into(),
            destructive: true,
        };
        if host.confirm(prompt, &request) {
            self.closes
                .insert(prompt, Pending::Close(CloseTarget::Parked(id)));
        }
        Ok(())
    }

    /// Ends a parked pane now.
    pub(super) fn dismiss_now(&mut self, host: &mut dyn Host, id: PaneId) {
        let dismiss = Intent::DismissParked { pane: wp(id) };
        if !self.model.is_parked(id) || self.apply_intent(&dismiss, Instant::now()).is_err() {
            return;
        }
        if let Some(st) = self.panes.remove(&id) {
            st.pane.terminate();
        }
        self.forget_pane(id);
        self.chrome_update(host);
    }

    /// `toggle_tray`.
    pub(super) fn toggle_tray(&mut self, host: &mut dyn Host) {
        self.tray.expanded = !self.tray.expanded;
        host.request_redraw();
    }

    /// Whether a parked pane still runs something (close confirmation).
    fn parked_running(&self, id: PaneId) -> bool {
        let Some(st) = self.panes.get(&id) else {
            return false;
        };
        st.exited.is_none()
            && (st.pane.program_running() == Some(true)
                || self.tray.get(id).is_some_and(|t| t.state.is_running()))
    }

    /// The running parked tasks' titles, for a window close confirmation.
    pub(super) fn running_parked_titles(&self) -> Vec<String> {
        self.tray
            .tasks()
            .iter()
            .filter(|t| self.parked_running(t.pane))
            .map(|t| t.title.clone())
            .collect()
    }

    /// The sentence naming running parked tasks (spec 6), if any.
    pub(super) fn parked_confirm_text(&self) -> Option<String> {
        let names = self.running_parked_titles();
        if names.is_empty() {
            return None;
        }
        let shown: Vec<String> = names
            .iter()
            .take(NAMED_IN_CONFIRM)
            .map(|n| format!("\"{n}\""))
            .collect();
        let more = names.len().saturating_sub(NAMED_IN_CONFIRM);
        let list = if more > 0 {
            format!("{} and {more} more", shown.join(", "))
        } else {
            shown.join(", ")
        };
        let noun = if names.len() == 1 {
            "task is"
        } else {
            "tasks are"
        };
        Some(format!(
            "{} parked {noun} still running: {list}. Closing the window ends them.",
            names.len()
        ))
    }

    // ------------------------------------------------- parked events

    /// Output, previews and the elapsed-time tick of parked panes (spec
    /// 4.2). Returns whether to redraw.
    pub(super) fn tray_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        if self.tray.is_empty() {
            self.tray_ui.tick = None;
            return false;
        }
        let shows = self.tray_height_now() > 0;
        let previews = shows && self.tray_expanded_now();
        let rows = usize::from(self.preview_rows());
        let mut redraw = false;
        let mut next: Option<Instant> = None;
        // Output marks the card (`model`) and makes the preview stale.
        let mut marked = false;
        for id in self.tray.panes() {
            if !self.panes.get(&id).is_some_and(|st| st.pane.take_dirty()) {
                continue;
            }
            if let Some(t) = self.tray.get_mut(id) {
                t.preview_stale = true;
            }
            if self.model.note_activity(id) {
                marked = true;
                redraw |= shows;
            }
        }
        if marked {
            self.sync_tray(now);
        }
        for task in self.tray.tasks_mut() {
            // A session window's parked pane has no mirror to read: its
            // preview is the daemon's (`SessionUpdate::TrayPreview`), shown
            // as the local tray shows its own.
            if let Some(lines) = self
                .session
                .as_ref()
                .and_then(|s| s.previews.get(&task.pane))
            {
                let lines = super::session::preview_of(lines, rows);
                task.preview_stale = false;
                if lines != task.preview {
                    task.preview = lines;
                    redraw |= previews;
                }
                continue;
            }
            let Some(st) = self.panes.get(&task.pane) else {
                continue;
            };
            if !previews || !task.preview_stale {
                continue;
            }
            let due = task.preview_at.map_or(now, |t| t + PREVIEW_INTERVAL);
            if now >= due {
                let lines = {
                    let t = st.pane.lock();
                    preview_lines(&t, rows)
                };
                task.preview_stale = false;
                task.preview_at = Some(now);
                if lines != task.preview {
                    task.preview = lines;
                    redraw = true;
                }
            } else {
                next = Some(next.map_or(due, |n: Instant| n.min(due)));
            }
        }
        if let Some(at) = next {
            host.schedule_wake(at);
        }
        let running = self.tray.tasks().iter().any(|t| t.state.is_running());
        if shows && running {
            match self.tray_ui.tick {
                Some(at) if now < at => host.schedule_wake(at),
                _ => {
                    let at = now + TICK;
                    self.tray_ui.tick = Some(at);
                    host.schedule_wake(at);
                    redraw = true;
                }
            }
        } else {
            self.tray_ui.tick = None;
        }
        redraw
    }

    /// An OSC 133 mark of a parked pane (spec 4.3). Returns whether to
    /// redraw.
    pub(super) fn parked_prompt_mark(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        kind: PromptKind,
        exit_code: Option<i32>,
        now: Instant,
    ) -> bool {
        let title = self.task_title(id);
        let Some(running) = self.tray.get(id).map(|t| t.state.is_running()) else {
            return false;
        };
        match kind {
            PromptKind::OutputStart => {
                self.model.set_task_state(id, TaskState::Running, Some(now));
                self.model.set_task_title(id, &title);
                self.sync_tray(now);
                if let Some(t) = self.tray.get_mut(id) {
                    t.started = now;
                }
                true
            }
            PromptKind::CommandEnd if running => {
                // The model marks a finished task unseen.
                let done = TaskState::Done { exit: exit_code };
                self.model.set_task_state(id, done, None);
                self.sync_tray(now);
                self.parked_notice(host, id, now);
                true
            }
            _ => false,
        }
    }

    /// A parked pane's program exited: held whatever `shell.on_exit` says
    /// (spec 4.3).
    pub(super) fn parked_exited(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        status: Option<ExitStatus>,
        now: Instant,
    ) {
        if let Some(st) = self.panes.get_mut(&id) {
            st.exited = Some(status);
            st.exit_banner = Some(super::events::exit_text(status));
        }
        // The model marks an ended task unseen.
        self.model.set_task_state(id, ended(status), None);
        self.sync_tray(now);
        if let Some(task) = self.tray.get_mut(id) {
            task.preview_stale = true;
        }
        self.parked_notice(host, id, now);
    }

    /// A parked task stopped running (the model marked its card unseen):
    /// banner, notification (spec 4.3).
    fn parked_notice(&mut self, host: &mut dyn Host, id: PaneId, now: Instant) {
        let Some(task) = self.tray.get(id) else {
            return;
        };
        if !self.config.parking.notify {
            return;
        }
        let title = task.title.clone();
        let (headline, what) = match task.state {
            TaskState::Done { exit: Some(c) } if c != 0 => {
                ("Parked task failed", format!("failed (exit {c})"))
            }
            TaskState::Done { exit } => (
                "Parked task finished",
                match exit {
                    Some(c) => format!("finished (exit {c})"),
                    None => "finished".to_owned(),
                },
            ),
            TaskState::Ended { code, signal } => (
                "Parked task ended",
                match (code, signal) {
                    (_, Some(s)) => format!("ended (signal {s})"),
                    (Some(c), None) => format!("ended (exit {c})"),
                    (None, None) => "ended".to_owned(),
                },
            ),
            _ => return,
        };
        let how = self.restore_how();
        self.show_banner(
            format!("Parked task \"{title}\" {what}. {how}"),
            BannerKind::Warning,
        );
        host.request_redraw();
        self.notify_trigger(
            host,
            id,
            Trigger::Background {
                title: headline.into(),
                body: format!("{title}: {what}"),
            },
            now,
        );
    }

    /// The card title follows a parked pane's OSC title until a command
    /// line is known.
    pub(super) fn parked_title_changed(&mut self, id: PaneId) -> bool {
        let title = self.task_title(id);
        let shown = self
            .tray
            .get(id)
            .is_some_and(|t| t.state.is_running() || t.state == TaskState::Idle);
        if !shown {
            return false;
        }
        let changed = self.model.set_task_title(id, &title);
        if changed {
            self.sync_tray(Instant::now());
        }
        changed
    }

    // ---------------------------------------------------------- Ctrl+Z

    /// Ctrl+Z on a running command (spec 8, on by default). Returns whether the key was consumed
    /// (the pane was parked); `false` passes it on to the focused pane,
    /// which after an undo is the restored one.
    pub(super) fn ctrl_z(&mut self, host: &mut dyn Host, ev: &KeyEvent) -> bool {
        let key = ev.base_layout.map(Key::Char).unwrap_or(ev.key);
        if ev.mods != Modifiers::CTRL || !matches!(key, Key::Char('z' | 'Z')) {
            return false;
        }
        let id = self.focused_pane();
        let now = Instant::now();
        let double = self.tray_ui.ctrl_z.is_some_and(|(at, parked, repl)| {
            repl == id
                && self.tray.contains(parked)
                && now.saturating_duration_since(at) < CTRL_Z_DOUBLE
        });
        let st = self.state(id);
        let modes = st.pane.lock().input_modes();
        let facts = CtrlZFacts {
            enabled: self.config.parking.ctrl_z,
            double,
            integrated: st.integrated,
            alternate_screen: modes.alternate_screen,
            mouse_tracking: modes.mouse_tracking != MouseTracking::Off,
            keyboard_protocol: modes.kitty.0 != 0 || modes.modify_other_keys > 0,
            application_cursor: modes.cursor_keys_application,
            command_running: st.prompt.output.is_some(),
            tray_full: self.tray.is_full(),
        };
        match ctrl_z_decision(facts) {
            CtrlZ::Pass => false,
            CtrlZ::PassFull => {
                self.show_banner(TrayError::Full.to_string(), BannerKind::Warning);
                host.request_redraw();
                false
            }
            CtrlZ::Park => match self.park_with(host, ParkReason::CtrlZ) {
                Ok(Some(new)) => {
                    self.tray_ui.ctrl_z = Some((now, id, new));
                    true
                }
                _ => false,
            },
            CtrlZ::Undo => {
                if let Some((_, parked, repl)) = self.tray_ui.ctrl_z.take() {
                    self.undo_park(host, parked, repl, now);
                }
                false
            }
        }
    }

    /// The second Ctrl+Z (spec 8): the parked pane comes back and its
    /// replacement closes, with the daemon's `UndoPark` (a closed slot is
    /// put back instead). When the model no longer holds that undo slot
    /// (an earlier copy of the model was put back, for instance), the two
    /// are swapped as a restore in place does.
    fn undo_park(&mut self, host: &mut dyn Host, parked: PaneId, repl: PaneId, now: Instant) {
        if self
            .apply_intent(&Intent::UndoPark { pane: wp(parked) }, now)
            .is_ok()
        {
            if self.model.index_of_pane(repl).is_some() {
                // A closed slot came back: `repl` is the neighbour that
                // had the focus, and it stays.
                if let Some(st) = self.panes.get_mut(&parked) {
                    st.last_drawn = None;
                }
                self.focus_changed(host, repl, parked);
            } else {
                self.swapped(host, parked, repl, now);
            }
        } else {
            self.swap_in(host, parked, repl);
        }
    }

    // ----------------------------------------------------------- pointer

    /// Pointer events on the band; returns whether they were the band's.
    pub(super) fn tray_mouse(&mut self, host: &mut dyn Host, m: &MouseInput) -> bool {
        let Some(layout) = self.tray_layout() else {
            if self.tray_ui.hover.take().is_some() {
                host.request_redraw();
            }
            return false;
        };
        let hit = layout.hit(m.x, m.y);
        if hit == TrayHit::None || matches!(m.kind, MouseInputKind::Leave) {
            if self.tray_ui.hover.take().is_some() {
                host.request_redraw();
            }
            if !matches!(m.kind, MouseInputKind::Release(_)) || self.tray_ui.pressed.is_none() {
                return false;
            }
        }
        match m.kind {
            MouseInputKind::Motion => {
                if self.tray_ui.hover != Some(hit) {
                    self.tray_ui.hover = Some(hit);
                    host.request_redraw();
                }
                if self.pointer != PointerShape::Default {
                    self.pointer = PointerShape::Default;
                    host.set_pointer(PointerShape::Default);
                }
            }
            MouseInputKind::Press(MouseButton::Left) => self.tray_ui.pressed = Some(hit),
            MouseInputKind::Release(MouseButton::Left) => {
                let pressed = self.tray_ui.pressed.take();
                if pressed == Some(hit) {
                    self.tray_click(host, hit);
                }
            }
            MouseInputKind::Press(MouseButton::Middle) => {
                if let TrayHit::Card(id) | TrayHit::Close(id) = hit {
                    self.mark_tray_seen();
                    let _ = self.dismiss_parked(host, TaskSelector::Id(id.0));
                }
            }
            MouseInputKind::Press(MouseButton::Right) => {
                if let TrayHit::Card(id) | TrayHit::Close(id) = hit {
                    let k = id.0;
                    let items = vec![
                        menu_item("Restore Here", format!("restore_parked:id={k}")),
                        menu_item("Restore in a Split", format!("restore_parked_split:id={k}")),
                        menu_item("Restore in a New Tab", format!("restore_parked_tab:id={k}")),
                        MenuItem::Separator,
                        menu_item("Dismiss", format!("dismiss_parked:id={k}")),
                    ];
                    host.show_menu(&items, m.x, m.y);
                }
            }
            _ => {}
        }
        true
    }

    fn tray_click(&mut self, host: &mut dyn Host, hit: TrayHit) {
        self.mark_tray_seen();
        let r = match hit {
            TrayHit::Toggle => {
                self.toggle_tray(host);
                Ok(())
            }
            TrayHit::More => {
                self.open_palette(host, PaletteMode::Parked);
                Ok(())
            }
            TrayHit::Card(id) => {
                self.restore_parked(host, TaskSelector::Id(id.0), RestoreTarget::Here)
            }
            TrayHit::Close(id) => self.dismiss_parked(host, TaskSelector::Id(id.0)),
            TrayHit::Band | TrayHit::None => Ok(()),
        };
        if let Err(e) = r {
            self.show_banner(e.to_string(), BannerKind::Warning);
        }
        host.request_redraw();
    }

    // ---------------------------------------------------- palette rows

    /// The parked picker's rows (spec 5): restore here, in a split, in a
    /// new tab, dismiss, per task.
    pub(super) fn parked_entries(&self) -> Vec<Entry> {
        let now = Instant::now();
        let mut out = Vec::new();
        for (i, t) in self.tray.tasks().iter().enumerate() {
            let k = t.pane.0;
            let status = t.status(now);
            for (id, verb) in [
                ("restore_parked", "Restore here"),
                ("restore_parked_split", "Restore in a split"),
                ("restore_parked_tab", "Restore in a new tab"),
                ("dismiss_parked", "Unpark and close"),
            ] {
                let Ok(action) = ActionRef::parse(&format!("{id}:id={k}")) else {
                    continue;
                };
                let mut e = Entry::new(
                    action,
                    format!("{verb}: {} ({status})", t.title),
                    Category::Pane,
                );
                e.keywords = format!("{} parked {status}", i + 1).into();
                out.push(e);
            }
        }
        out
    }

    /// The jobs picker's rows for the focused pane (spec 7.2); each says
    /// that the job's output shares the pane.
    pub(super) fn job_entries(&self) -> Vec<Entry> {
        let Some(st) = self.panes.get(&self.focused_pane()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for j in st.jobs.live() {
            let state = match j.state {
                JobState::Running => "running",
                JobState::Stopped => "stopped",
                JobState::Done => "done",
            };
            let mut rows = vec![(
                format!("job_foreground:{}", j.number),
                format!(
                    "Foreground job {}: {} ({state}; output shares this pane)",
                    j.number, j.command
                ),
            )];
            if j.state == JobState::Stopped {
                rows.push((
                    format!("job_background:{}", j.number),
                    format!(
                        "Continue job {} in background: {} (output shares this pane)",
                        j.number, j.command
                    ),
                ));
            }
            for (action, title) in rows {
                if let Ok(a) = ActionRef::parse(&action) {
                    let mut e = Entry::new(a, title, Category::Pane);
                    e.keywords = format!("{state} job no preview").into();
                    out.push(e);
                }
            }
        }
        out
    }

    // ------------------------------------------------------------- jobs

    /// A job report from pane `id` (spec 7). Returns whether to redraw.
    pub(super) fn job_report(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        payload: &[u8],
        now: Instant,
    ) -> bool {
        let focused = self.focused_pane();
        let window_focused = self.focused;
        let parked = self.tray.contains(id);
        let Some(st) = self.panes.get_mut(&id) else {
            return false;
        };
        let Ok(out) = st.jobs.report(payload) else {
            return false;
        };
        let wanted = self.config.jobs.notify
            && !out.user_foregrounded
            && (out.command_ran || id != focused || !window_focused || parked);
        if wanted {
            for j in out.finished.iter().take(3) {
                self.show_banner(
                    format!("Background job [{}] {} finished", j.number, j.command),
                    BannerKind::Warning,
                );
                self.notify_trigger(
                    host,
                    id,
                    Trigger::Background {
                        title: "Shell job finished".into(),
                        body: format!("[{}] {}", j.number, j.command),
                    },
                    now,
                );
            }
        }
        (out.changed && self.is_visible(id)) || (wanted && !out.finished.is_empty())
    }

    /// `job_foreground` / `job_background` (spec 7.2): types `fg %N` or
    /// `bg %N` into the focused pane's shell when it may.
    pub(super) fn job_action(
        &mut self,
        host: &mut dyn Host,
        number: Option<u16>,
        background: bool,
    ) -> Result<(), ActionError> {
        let id = self.focused_pane();
        let st = self.state(id);
        let facts = {
            let t = st.pane.lock();
            let c = t.cursor();
            TypingFacts {
                cursor: (t.grid().active_row_id(c.row).0, c.col),
                alternate_screen: t.active_screen() != Screen::Primary,
                exited: st.exited.is_some(),
            }
        };
        match st.jobs.check_typing(number, background, facts) {
            Ok(n) => {
                st.write(crate::jobs::command_bytes(n, background));
                if let Some(st) = self.panes.get_mut(&id) {
                    st.jobs.used();
                }
                self.after_typing(host);
                Ok(())
            }
            Err("several jobs: choose one") => {
                self.open_palette(host, PaletteMode::Jobs);
                Ok(())
            }
            Err(why) => Err(ActionError::Unavailable(why)),
        }
    }

    /// The jobs indicator of a pane shown at `r` (spec 7.3): its box and
    /// text, `None` without live jobs or while its search bar is open.
    fn job_chip(&self, id: PaneId, r: Rect) -> Option<(Rect, String)> {
        let st = self.panes.get(&id)?;
        if st.search.is_some() {
            return None;
        }
        let text = st.jobs.summary()?;
        let scale = self.renderer.geometry().surface.scale.0;
        let pad = px(8, scale);
        let h = px(20, scale);
        let inset = px(4, scale);
        let w = (self.renderer.chrome_text_width(&text) + 2 * pad).min(r[2] / 2);
        Some((
            [(r[0] + r[2]).saturating_sub(w + inset), r[1] + inset, w, h],
            text,
        ))
    }

    /// The visible panes and their rectangles.
    pub(super) fn visible_rects(&self) -> Vec<(PaneId, Rect)> {
        if self.single_view() {
            let g = self.renderer.geometry();
            vec![(
                self.focused_pane(),
                [0, 0, g.surface.width, g.surface.height],
            )]
        } else {
            self.layout().panes
        }
    }

    /// The jobs indicators of the visible panes, overlay items.
    pub(super) fn job_chip_items(&self) -> Vec<ChromeItem> {
        let colors = ChromeColors::from_config(&self.config.colors);
        let scale = self.renderer.geometry().surface.scale.0;
        let mut out = Vec::new();
        for (id, r) in self.visible_rects() {
            let Some((b, text)) = self.job_chip(id, r) else {
                continue;
            };
            out.push(crate::chrome::solid(b, colors.bar));
            out.push(ChromeItem::Rect {
                rect: b.map(|v| v as f32),
                color: colors.divider,
                kind: RectKind::Hollow,
                border: px(1, scale).max(1) as f32,
            });
            out.push(ChromeItem::Text(ChromeText {
                text,
                rect: b.map(|v| v as f32),
                color: colors.active_fg,
                align: TextAlign::Center,
                bold: false,
            }));
        }
        out
    }

    /// A press on a jobs indicator: focuses its pane and opens the jobs
    /// picker. Returns whether it was one.
    pub(super) fn job_chip_press(&mut self, host: &mut dyn Host, x: f64, y: f64) -> bool {
        let hit = self.visible_rects().into_iter().find_map(|(id, r)| {
            let (b, _) = self.job_chip(id, r)?;
            let [bx, by, bw, bh] = b.map(f64::from);
            (x >= bx && x < bx + bw && y >= by && y < by + bh).then_some(id)
        });
        let Some(id) = hit else {
            return false;
        };
        if id != self.focused_pane() {
            self.focus_pane(host, id);
        }
        self.open_palette(host, PaletteMode::Jobs);
        true
    }

    /// A desktop notification about a parked pane was clicked: the band
    /// expands and the task counts as seen; the layout does not change
    /// (spec 4.3).
    pub(super) fn parked_activated(&mut self, host: &mut dyn Host, id: PaneId) -> bool {
        if !self.model.is_parked(id) {
            return false;
        }
        if self.model.mark_card_seen(id) {
            self.sync_tray(Instant::now());
        }
        self.tray.expanded = true;
        host.request_redraw();
        true
    }
}

/// A task state for a program's exit.
fn ended(status: Option<ExitStatus>) -> TaskState {
    TaskState::Ended {
        code: status.and_then(|s| s.code),
        signal: status.and_then(|s| s.signal),
    }
}
