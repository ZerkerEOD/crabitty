//! Wakes: pane events of every pane, titles, bells, activity, prompt
//! marks, progress, exits, config reloads and timers
//! (`docs/specs/daily-driver.md` sections 3.5, 3.7, 7.1 and 20).

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Instant, SystemTime};

use crabitty_config::model::OnExit;
use crabitty_config::{ApplyScope, ReloadEvent, Section};
use crabitty_pty::ExitStatus;
use crabitty_render::GridGeometry;
use crabitty_vt_core::Event;
use crabitty_vt_core::event::ProgressState;
use crabitty_vt_core::grid::PromptKind;

use super::actions::local_host_name;
use super::strip_controls;
use super::{
    ACTIVITY_GRACE, BannerKind, DISCOVERY_OVERDUE, DISCOVERY_POLL, MAX_REPORTED_FOLDERS,
    PromptTiming, TerminalWindow,
};
use crate::chrome::TabProgress;
use crate::instance::{
    CommandFacts, CommandOutcome, CommandRecord, EndState, MAX_FACT, MAX_HOST, RunningCommand,
    clean_fact,
};
use crate::layout::PaneId;
use crate::notify::Trigger;
use crate::osc52::{self, ReadAction};
use crate::plugins::{CaptureEvent, CommandElevated};
use crate::startup::banner_text;
use crate::{Host, PaneEvent, PointerShape, ProgramPointer, apply, trace};

impl TerminalWindow {
    /// Panes drawn in the current frame.
    pub(super) fn visible_panes(&self) -> Vec<PaneId> {
        if self.single_view() {
            vec![self.focused_pane()]
        } else {
            // A view tab's pane is the window's own: it is never reported
            // (to a session's daemon among others).
            self.layout()
                .panes
                .into_iter()
                .map(|(p, _)| p)
                .filter(|p| self.views.state(*p).is_none())
                .collect()
        }
    }

    /// Drains pane events of every pane and applies them (titles, bells,
    /// clipboard, prompt marks, progress, exits), polls background font
    /// discovery, marks activity in hidden tabs, and requests a redraw if
    /// a visible pane is dirty. Schedules the next timed wake (cursor
    /// blink, sync timeout, banner expiry, discovery polling).
    pub fn on_wake(&mut self, host: &mut dyn Host, now: Instant) {
        for st in self.panes.values() {
            st.pane.wake_handled();
        }
        if self.frames > 0 && !self.background.started {
            self.start_background();
        }
        // A session window's link first: new panes and layouts are then
        // drained like the others (`session`).
        let mut session_redraw = self.session_wake(host, now);
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            session_redraw |= self.handover_wake(host, now);
        }
        // A window that told its session to end closes once it has.
        self.close_wake(host);
        self.take_session_reads(host);
        session_redraw |= self.sessions_ui_wake(host);
        session_redraw |= self.askpass_wake(host);
        session_redraw |= self.reach_wake(host);
        let visible = self.visible_panes();
        let mut redraw = visible
            .iter()
            .any(|p| self.panes.get(p).is_some_and(|s| s.pane.is_dirty()))
            || std::mem::take(&mut self.redraw_pending)
            || session_redraw;
        // A window showing a part of its session: the focused pane can lie
        // outside the part (the view was moved by hand, or the pane shows
        // no cursor). Its output still asks for a frame, so that the view
        // goes to the cursor once it moves.
        if self.session_part().is_some() {
            let focused = self.focused_pane();
            redraw |= !visible.contains(&focused)
                && self
                    .panes
                    .get(&focused)
                    .is_some_and(|s| s.pane.take_dirty());
        }
        self.take_pending_read(host);
        let mut ids = self.pane_ids();
        ids.extend(self.tray.panes());
        for id in ids {
            while let Some(ev) = self.panes.get(&id).and_then(|s| s.pane.try_event()) {
                redraw |= self.pane_event(host, id, ev, now);
            }
        }
        // Before `track_activity` takes hidden panes' dirty flags: the
        // monitors read them (`local_events`).
        redraw |= self.local_wake(host, now);
        redraw |= self.search_wake(host, now);
        redraw |= self.track_activity(now);
        redraw |= self.tray_wake(host, now);
        redraw |= self.plugin_status_wake(host, now);
        if !self.background.managed {
            for ev in self.process.config().take() {
                self.config_reloaded(host, ev);
            }
        }
        redraw |= self.plugins_wake(host, now);
        if self.themes_wake() && self.palette.is_some() {
            redraw = true;
        }
        if self.profiles_wake() && self.palette.is_some() {
            redraw = true;
        }
        if let Some(d) = self.background.discovery.as_mut() {
            match d.try_take() {
                Some(result) => {
                    self.background.discovery = None;
                    self.background.discovery_since = None;
                    trace::mark_once("font_discovery_done");
                    match result {
                        Ok(r) => {
                            if self.renderer.fonts_mut().install_discovery(r) {
                                self.renderer.invalidate_rows();
                                redraw = true;
                            }
                            self.remember_fallbacks();
                        }
                        // Targeted searches serve what waited for it.
                        Err(_) => self.renderer.fonts_mut().discovery_failed(),
                    }
                }
                None => {
                    if self
                        .background
                        .discovery_since
                        .is_some_and(|t| now.saturating_duration_since(t) >= DISCOVERY_OVERDUE)
                    {
                        // Keep the job (its faces still help when they
                        // come), but stop waiting for it.
                        self.background.discovery_since = None;
                        self.renderer.fonts_mut().discovery_failed();
                    }
                    host.schedule_wake(now + DISCOVERY_POLL);
                }
            }
        }
        redraw |= self.fallback_wake(host, now);
        self.elevation_wake(host, now);
        self.ssh_wake(host, now);
        if self.foreground_wake(host, now) {
            self.update_title(host);
            host.chrome_changed();
            redraw = true;
        }
        if let Some(b) = &self.banner
            && let Some(until) = b.until
        {
            if now >= until {
                self.banner = None;
                redraw = true;
            } else {
                host.schedule_wake(until);
            }
        }
        // Cursor blink (spec 7.2) of the focused pane: `cursor.blink` while
        // the program has not chosen a style; a style chosen with DECSCUSR
        // 1-6 blinks only when it asks and `cursor.blink` allows it.
        let wants_blink = {
            let t = self.pane().lock();
            let c = t.cursor();
            !c.shape_chosen || c.blinking
        };
        let active =
            self.config.cursor.blink && wants_blink && self.focused && self.preedit.is_none();
        if active {
            let interval = self.blink_interval();
            match self.next_blink {
                None => self.next_blink = Some(now + interval),
                Some(at) if now >= at => {
                    self.blink_on = !self.blink_on;
                    redraw = true;
                    self.next_blink = Some(now + interval);
                }
                Some(_) => {}
            }
            if let Some(at) = self.next_blink {
                host.schedule_wake(at);
            }
        } else {
            self.next_blink = None;
            if !self.blink_on {
                self.blink_on = true;
                redraw = true;
            }
        }
        redraw |= self.autoscroll_step(host, now);
        // The calm rules (`calm`): the programs mark leaves at the end of
        // its hold and a pill's room shrinks, each on a wake of its own.
        redraw |= self.calm_wake(host, now);
        redraw |= self.bar_wake(now);
        if self.focused {
            // The IME candidate window follows the real cursor cell (spec
            // 9.3), also before a pre-edit starts.
            self.update_ime_area(host, false);
        }
        if redraw {
            host.request_redraw();
        }
    }

    /// Output in a hidden tab sets its activity marker after the grace
    /// period (spec section 3.7); output in panes hidden by a zoom is
    /// consumed without a redraw. Returns whether the strip changed.
    fn track_activity(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let strip = self.strip_height_now() > 0;
        let active = self.model.active();
        let tabs: Vec<_> = self
            .model
            .tabs()
            .iter()
            .map(|t| (t.id(), t.tree().panes(), t.tree().zoomed()))
            .collect();
        for (i, (tab, panes, zoomed)) in tabs.into_iter().enumerate() {
            if i == active {
                if let Some(z) = zoomed {
                    for p in panes {
                        if p != z
                            && let Some(st) = self.panes.get(&p)
                        {
                            st.pane.take_dirty();
                        }
                    }
                }
                continue;
            }
            // The grace is the window's own (`model`).
            let past_grace = self
                .model
                .hidden_since(tab)
                .is_none_or(|h| now.saturating_duration_since(h) >= ACTIVITY_GRACE);
            for p in panes {
                let dirty = self.panes.get(&p).is_some_and(|s| s.pane.take_dirty());
                if dirty && past_grace && self.model.note_activity(p) {
                    changed = true;
                }
            }
        }
        changed && strip
    }

    /// Applies one pane event; returns whether a redraw is needed.
    fn pane_event(&mut self, host: &mut dyn Host, id: PaneId, ev: PaneEvent, now: Instant) -> bool {
        if let PaneEvent::Exited(status) = &ev {
            // `pane.exited` (spec 12.2), before closing forgets the pane.
            self.local_event(
                id,
                crate::session::LocalEventKind::PaneExited {
                    exit_code: status.as_ref().and_then(|s| s.code),
                    signal: status.as_ref().and_then(|s| s.signal),
                },
            );
        }
        if matches!(ev, PaneEvent::Exited(_) | PaneEvent::Failed(_)) {
            self.command_pane_exited(id, now);
        }
        match ev {
            PaneEvent::Engine(e) => self.engine_event(host, id, e, now),
            PaneEvent::Exited(status) if self.model.is_parked(id) => {
                // Held while parked (background-tasks spec 4.3).
                self.parked_exited(host, id, status, now);
                true
            }
            PaneEvent::Failed(msg) if self.model.is_parked(id) => {
                if let Some(st) = self.panes.get_mut(&id) {
                    st.exit_banner = Some(strip_controls(&msg));
                }
                self.parked_exited(host, id, None, now);
                true
            }
            PaneEvent::Exited(status) => {
                if self.ssh_failed_fast(id, status, now) {
                    return true;
                }
                let Some(st) = self.panes.get_mut(&id) else {
                    return false;
                };
                st.exited = Some(status);
                let close = match self.config.shell.on_exit {
                    OnExit::Close => true,
                    OnExit::Hold => false,
                    OnExit::HoldOnError => status.is_some_and(|s| s.success()),
                };
                if close {
                    self.close_exited(host, id, status);
                } else {
                    st.exit_banner = Some(exit_text(status));
                    if id == self.focused_pane() {
                        // An exit replaces a window banner, as in Phase 2.
                        self.banner = None;
                    }
                }
                true
            }
            PaneEvent::Failed(msg) => {
                if let Some(st) = self.panes.get_mut(&id) {
                    st.exit_banner = Some(strip_controls(&msg));
                    st.exited.get_or_insert(None);
                }
                if id == self.focused_pane() {
                    self.banner = None;
                }
                true
            }
        }
    }

    pub(super) fn is_visible(&self, id: PaneId) -> bool {
        let tree = self.model.active_tab().tree();
        tree.contains(id) && tree.zoomed().is_none_or(|z| z == id)
    }

    fn engine_event(&mut self, host: &mut dyn Host, id: PaneId, e: Event, now: Instant) -> bool {
        let visible = self.is_visible(id);
        let local = self.local_triggers();
        let strip = self.strip_height_now() > 0;
        let guest = self.is_guest();
        let Some(st) = self.panes.get_mut(&id) else {
            return false;
        };
        match e {
            Event::Bell => {
                // `bell` (spec 12.2; the bus keeps one per pane per 5 s).
                self.local_event(id, crate::session::LocalEventKind::Bell);
                host.bell();
                self.plugin_core_event(crate::plugins::CoreEvent::Bell(id));
                let mut changed = false;
                // The card's marker, or the tab's until the tab is selected
                // (spec 3.7; `model`).
                let parked = self.model.is_parked(id);
                if self.model.note_bell(id) {
                    if parked {
                        self.sync_tray(now);
                        changed = true;
                    } else {
                        changed = strip;
                    }
                }
                if self.config.notifications.bell && local && self.inline_default_rules() {
                    changed |= self.notify_trigger(host, id, Trigger::Bell, now);
                }
                return changed;
            }
            Event::TitleChanged => {
                let title = strip_controls(st.pane.lock().title());
                if title != st.title {
                    st.title = title;
                    if self.model.is_parked(id) {
                        return self.parked_title_changed(id);
                    }
                    self.update_title(host);
                    return strip;
                }
            }
            // Another account's session never reaches this account's
            // clipboard (session-sharing 3.3; the mirrors refuse OSC 52
            // already, this is the window's own refusal).
            Event::ClipboardWrite { .. } if guest => {}
            Event::ClipboardReadRequest { id: req, .. } if guest => {
                self.answer_read(id, req, None);
            }
            Event::ClipboardWrite { targets, data } => {
                let text = osc52::write_text(&data);
                let kinds = osc52::write_targets(self.config.clipboard.osc52_write, targets);
                // The user did not ask for this copy: say that it happened.
                // An empty write only clears, nothing was copied.
                let copied = !kinds.is_empty() && !data.is_empty();
                for kind in kinds {
                    host.set_clipboard(kind, text.clone());
                }
                if copied {
                    self.show_toast(host, super::toast::PROGRAM_COPIED.to_owned(), now);
                }
            }
            Event::ClipboardReadRequest { id: req, targets } => {
                match osc52::read_action(
                    self.config.clipboard.osc52_read,
                    targets,
                    self.prompt.is_some(),
                ) {
                    ReadAction::Refuse => self.answer_read(id, req, None),
                    ReadAction::Read(kind) => self.read_for(host, id, req, kind),
                    ReadAction::Ask(kind) => self.ask_clipboard(host, id, req, kind),
                }
            }
            // Session panes raise no local notifications: the daemon's
            // desktop channel delivers (remote-sessions 10.1).
            Event::Notification { .. } if !local => {}
            Event::Notification {
                title,
                body,
                urgency,
                ..
            } => {
                self.local_event(
                    id,
                    crate::session::LocalEventKind::OscNotify {
                        title: title.clone(),
                        body: body.clone(),
                    },
                );
                if !self.inline_default_rules() {
                    return false;
                }
                let t = Trigger::Program {
                    title,
                    body,
                    urgency,
                };
                return self.notify_trigger(host, id, t, now);
            }
            Event::SizeChanged { cols, rows } => {
                if self.single_view() {
                    let m = self.renderer.metrics();
                    let g = self.renderer.geometry();
                    let (w, h) = GridGeometry::surface_for(
                        crabitty_vt_core::Size::new(cols, rows),
                        &m,
                        self.config.window.padding,
                        g.surface.scale,
                    );
                    self.awaiting_surface = true;
                    host.request_surface_size(w, h);
                } else {
                    // One pane among several cannot resize the window: the
                    // next frame puts its grid back (our choice).
                    return visible;
                }
            }
            Event::InputModesChanged => {
                if id == self.focused_pane() && self.pointer != PointerShape::Hidden {
                    let want = self.pointer_for_modes(id);
                    if want != self.pointer {
                        self.pointer = want;
                        host.set_pointer(want);
                    }
                }
            }
            Event::ScreenChanged => {
                st.selection = None;
                st.scroll_top = None;
                return visible;
            }
            Event::Reset => {
                st.selection = None;
                return visible;
            }
            Event::SynchronizedOutput(_) => return visible,
            Event::WorkingDirectoryChanged => {
                let cwd = st.pane.lock().working_directory().cloned();
                // Shells report at every prompt: only another folder
                // counts as a change.
                let changed = cwd != st.cwd;
                let before = std::mem::replace(&mut st.cwd, cwd);
                self.record_folder_reported();
                if changed {
                    self.queue_reported_folder(id, before.as_ref());
                    // A title made from the folder follows it now, not at
                    // the next title change or prompt mark.
                    self.update_title(host);
                    return strip;
                }
            }
            Event::PromptMark {
                kind,
                exit_code,
                row,
                signed,
            } => {
                st.marks_seen = true;
                // An entry under the running command, or a mark that is not
                // the shell's: neither the pane's timing, its job gate nor
                // its title follow it (session-control spec 2.3).
                if self.entry_route(id, kind, row, exit_code, signed, now) {
                    return false;
                }
                let Some(st) = self.panes.get_mut(&id) else {
                    return false;
                };
                let trigger = st.clock.mark(kind, exit_code, now);
                // `command.finished` (spec 12.2) with the command line read
                // at C (sent only by rules with `include_command`); the bus
                // applies `notify.long_command`. Parked panes too, as the
                // daemon's do.
                if let Some(Trigger::CommandFinished { duration, .. }) = &trigger {
                    let command = st.prompt.command.clone();
                    let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
                    self.local_event(
                        id,
                        crate::session::LocalEventKind::CommandFinished {
                            exit_code,
                            duration_ms,
                            command,
                        },
                    );
                }
                self.prompt_mark(id, kind, row, exit_code, now);
                // The running command names the tab (`window::title`).
                if matches!(kind, PromptKind::OutputStart | PromptKind::CommandEnd) {
                    self.update_title(host);
                    host.chrome_changed();
                }
                if self.model.is_parked(id) {
                    // The parked task's own notice covers a long command
                    // (background-tasks spec 4.3).
                    return self.parked_prompt_mark(host, id, kind, exit_code, now);
                }
                if let Some(t) = trigger
                    && local
                    && self.inline_default_rules()
                {
                    return self.notify_trigger(host, id, t, now);
                }
            }
            Event::Progress { state, percent } => {
                let p = percent.unwrap_or(0).min(100);
                st.progress = match state {
                    ProgressState::Hidden => None,
                    ProgressState::Normal => Some(TabProgress::Normal(p)),
                    ProgressState::Error => Some(TabProgress::Error(p)),
                    ProgressState::Paused => Some(TabProgress::Paused(p)),
                    ProgressState::Indeterminate => Some(TabProgress::Indeterminate),
                };
                let before = self.progress;
                let now_p = self.tab_progress(self.model.active_tab().tree());
                if now_p != before {
                    self.progress = now_p;
                    host.set_progress(now_p);
                }
                return strip;
            }
            Event::PointerShape(name) => {
                st.program_pointer = ProgramPointer::from_css(&name.0);
                if id == self.focused_pane()
                    && self.pointer != PointerShape::Hidden
                    && self.link.pane == Some(id)
                {
                    let want = self.pointer_for_modes(id);
                    if want != self.pointer {
                        self.pointer = want;
                        host.set_pointer(want);
                    }
                }
            }
            Event::IconTitleChanged => {}
            Event::ShellJobs(payload) => return self.job_report(host, id, &payload, now),
        }
        false
    }

    /// Queues the folder pane `id` reported, for the shell (a project's
    /// layout file may be offered from it): ordinary windows and windows
    /// on a session of this machine's own service only (whose programs run
    /// on this machine, as an ordinary window's do), what
    /// [`integration::validated_cwd`](crate::integration::validated_cwd)
    /// accepts for this machine, one entry per pane. A report naming the
    /// folder of `before`, the pane's previous report, in another form
    /// (with or without the host name) is no change. Whether the folder
    /// exists is not asked here: that would touch a path the terminal
    /// output named on the window's thread, and the look the shell starts
    /// settles it on a thread of its own.
    fn queue_reported_folder(
        &mut self,
        id: PaneId,
        before: Option<&crabitty_vt_core::term::WorkingDirectory>,
    ) {
        if self.session.is_some() && !self.session_of_this_machine() {
            return;
        }
        let ours = local_host_name().unwrap_or_default();
        let validated = |wd: &crabitty_vt_core::term::WorkingDirectory| {
            crate::integration::validated_cwd_with(wd, &ours, cfg!(windows), &|_| true)
        };
        let folder = self
            .panes
            .get(&id)
            .and_then(|st| st.cwd.as_ref())
            .and_then(validated);
        let Some(folder) = folder else {
            return;
        };
        if before.and_then(validated).as_ref() == Some(&folder) {
            return;
        }
        if let Some(entry) = self.reported_folders.iter_mut().find(|(p, _)| *p == id) {
            entry.1 = folder;
        } else if self.reported_folders.len() < MAX_REPORTED_FOLDERS {
            self.reported_folders.push((id, folder));
        }
    }

    /// The panes of this window whose shell reported another folder since
    /// the last call, each with its latest folder: an absolute path for
    /// this machine, not checked against the file system. Always empty
    /// for a window on a session of another host, an adopted tmux session
    /// or another account's session.
    pub fn take_reported_folders(&mut self) -> Vec<(PaneId, PathBuf)> {
        std::mem::take(&mut self.reported_folders)
    }

    /// OSC 133 timing per pane and the command record (spec sections 7.1
    /// and 20). Untrusted: only timed, displayed and logged.
    fn prompt_mark(
        &mut self,
        id: PaneId,
        kind: PromptKind,
        row: crabitty_vt_core::grid::RowId,
        exit_code: Option<i32>,
        now: Instant,
    ) {
        let tab = self
            .tab_index_of_pane(id)
            .map(|i| self.model.tabs()[i].id())
            .or_else(|| self.tray.get(id).map(|t| t.from_tab));
        let Some(tab) = tab else {
            return;
        };
        let window = self.id;
        // A session window's commands are the daemon's to log (remote
        // sessions spec 16.5): neither the command log nor
        // `command-started` here.
        let capture = self.plugin_capture_hooks();
        // The titles as they are before this mark: a start mark names the
        // tab after its command (`update_title` after this call).
        let titles = (capture && kind == PromptKind::OutputStart)
            .then(|| (self.title.clone(), self.tab_title(tab)));
        let log = std::sync::Arc::clone(&self.commands);
        let Some(st) = self.panes.get_mut(&id) else {
            return;
        };
        let cwd = st.cwd.as_ref().map(|w| w.path.clone());
        // A pane this window connected with ssh: a mark came, and the rule
        // against a flood of them. Marks that are not followed change no
        // record; a command running when a flood starts ends there.
        if let Some(v) = st.ssh.as_mut() {
            v.mark_seen = true;
            let followed = if kind == PromptKind::OutputStart {
                v.flood.start(now)
            } else {
                !v.flood.flooding(now)
            };
            if !followed {
                if kind == PromptKind::OutputStart
                    && let Some(r) = st.prompt.running.take()
                {
                    let record = r.close(EndState::Superseded, None, now, Vec::new());
                    log.push_capture(CaptureEvent::End(Box::new(record)));
                }
                self.ssh_tell(id, now);
                return;
            }
        }
        let unmarked = capture_unmarked(&st.pane);
        // Capture events of this mark, in order (`CommandLog::push_capture`).
        let mut events: Vec<CaptureEvent> = Vec::new();
        // A command still running when a prompt (A) or another command
        // (C) starts lost its end mark (session-control spec 2.3).
        if matches!(kind, PromptKind::PromptStart | PromptKind::OutputStart)
            && let Some(r) = st.prompt.running.take()
        {
            let record = r.close(EndState::Superseded, None, now, Vec::new());
            events.push(CaptureEvent::End(Box::new(record)));
        }
        // The jobs gate follows the marks (background-tasks spec 7.2); a
        // B mark's position is where the empty command line starts.
        let input_at = (kind == PromptKind::CommandStart)
            .then(|| {
                let t = st.pane.lock();
                let col = t.grid().row_by_id(row).and_then(|r| {
                    r.row()
                        .prompt_marks()
                        .iter()
                        .rev()
                        .find(|m| m.kind == PromptKind::CommandStart)
                        .map(|m| m.col)
                })?;
                Some((row.0, col))
            })
            .flatten();
        st.jobs.mark(kind, input_at);
        let mut started = None;
        match kind {
            PromptKind::PromptStart => st.prompt = PromptTiming::default(),
            PromptKind::CommandStart => {
                // A running command stays running (only A, C, D close it).
                let running = st.prompt.running.take();
                st.prompt = PromptTiming {
                    input: Some(now),
                    output: None,
                    cwd,
                    input_row: Some(row),
                    command: None,
                    running,
                };
            }
            PromptKind::OutputStart => {
                st.prompt.output = Some(now);
                if st.prompt.cwd.is_none() {
                    st.prompt.cwd = cwd;
                }
                // The command line between B and C (plugins spec 6.5),
                // read from the grid now; clipped to 4 KiB.
                if let Some(b) = st.prompt.input_row {
                    let t = st.pane.lock();
                    st.prompt.command = crate::pane_access::command_line(&t, b, row);
                }
                st.jobs.set_command(st.prompt.command.clone());
                // Who and where (API 1.3 capture), for plugins only.
                let facts = match &titles {
                    Some((window_title, tab_title)) => {
                        let size = st.pane.lock().size();
                        CommandFacts {
                            capture: log.next_capture(),
                            cmd: log.next_cmd(id),
                            host: st
                                .cwd
                                .as_ref()
                                .and_then(|w| w.host.as_deref())
                                .and_then(|h| clean_fact(h, MAX_HOST)),
                            profile: st.profile.as_deref().and_then(|p| clean_fact(p, MAX_FACT)),
                            session: None,
                            session_name: None,
                            window_title: clean_fact(window_title, MAX_FACT),
                            tab_title: tab_title.as_deref().and_then(|t| clean_fact(t, MAX_FACT)),
                            user: crate::elevation::local_account(),
                            cols: size.cols,
                            rows: size.rows,
                            // Known from the launch, never from output.
                            via: st.ssh.as_ref().map(|v| v.via(unmarked)),
                            parent: None,
                        }
                    }
                    None => CommandFacts::default(),
                };
                // The output captured from this mark is this command's
                // (plugins spec 26.4).
                if titles.is_some() {
                    st.pane.bind_capture(row, facts.capture);
                }
                // The `terminal2` kind `command-started` (plugins spec 6.5;
                // remote-sessions 26.3.1), after the pane's borrow ends.
                let start = crate::plugins::CommandStart {
                    window,
                    tab,
                    pane: id,
                    command_line: st.prompt.command.clone(),
                    cwd: st.prompt.cwd.clone(),
                    started_at: SystemTime::now(),
                    facts,
                };
                if capture {
                    // A connected pane's foreground program is ssh: never
                    // looked at, only the line's own `requested` mark.
                    let (elevation, requested) = if st.ssh.is_some() {
                        crate::elevation::Sampler::requested_only(
                            now,
                            start.command_line.as_deref(),
                        )
                    } else {
                        crate::elevation::Sampler::new(now, start.command_line.as_deref())
                    };
                    events.push(CaptureEvent::Begin(Box::new(start.clone())));
                    if let Some(m) = requested {
                        events.push(CaptureEvent::Elevated(CommandElevated {
                            capture: start.facts.capture,
                            pane: id,
                            how: m.how,
                            by: m.by,
                        }));
                    }
                    st.prompt.running = Some(Box::new(RunningCommand {
                        start: start.clone(),
                        input_started: st.prompt.input,
                        output_started: now,
                        elevation,
                    }));
                }
                started = Some(start);
            }
            PromptKind::CommandEnd => {
                let mut p = std::mem::take(&mut st.prompt);
                if !capture {
                    self.ssh_tell(id, now);
                    return;
                }
                let record = match p.running.take() {
                    Some(r) => {
                        let mut record = r.close(EndState::Finished, exit_code, now, Vec::new());
                        if record.cwd.is_none() {
                            record.cwd = cwd;
                        }
                        events.push(CaptureEvent::End(Box::new(record.clone())));
                        record
                    }
                    // A `D` without a start (an empty command line): the
                    // 1.0 log only, as before.
                    None => CommandRecord {
                        window,
                        tab,
                        pane: id,
                        input_started: p.input,
                        output_started: p.output,
                        finished: now,
                        duration: p.output.map(|o| now.saturating_duration_since(o)),
                        finished_at: SystemTime::now(),
                        exit_code,
                        cwd: p.cwd.or(cwd),
                        command: p.command,
                        facts: CommandFacts::default(),
                        outcome: CommandOutcome::default(),
                    },
                };
                log.push(record);
            }
        }
        for e in events {
            log.push_capture(e);
        }
        if kind == PromptKind::OutputStart {
            // The first look for elevated rights, when the mark is handled.
            self.elevation_look(id, now);
        }
        if let Some(start) = started.filter(|_| capture) {
            self.process
                .with_plugin_bridge(|b| b.command_started(start));
        }
        self.ssh_tell(id, now);
    }

    /// The program of pane `id` ended: an entry still running under its
    /// command, then the command, end as `pane-exited` (session-control
    /// spec 2.3).
    fn command_pane_exited(&mut self, id: PaneId, now: Instant) {
        let Some(st) = self.panes.get_mut(&id) else {
            return;
        };
        st.inner.nest.exited();
        let inner = st.inner.outer_ended();
        let outer = st.prompt.running.take();
        for r in [inner, outer].into_iter().flatten() {
            let record = r.close(EndState::PaneExited, None, now, Vec::new());
            self.commands
                .push_capture(CaptureEvent::End(Box::new(record)));
        }
    }

    /// Routes one prompt mark of pane `id` by the rule of entries under a
    /// running command ([`crate::capture::MarkNest`], the same the capture
    /// and the session daemon apply). Returns `true` when the mark is not
    /// the pane's own (an entry's, or one that is not followed): it is
    /// handled here and nothing else follows it. A mark of the shell that
    /// ends the command entries were under first ends the entry still
    /// running (it lost its end), so its record comes before the
    /// command's. A pane the window connected with ssh has no shell of its
    /// own: its marks are its own, under the rules of that connection.
    fn entry_route(
        &mut self,
        id: PaneId,
        kind: PromptKind,
        row: crabitty_vt_core::grid::RowId,
        exit_code: Option<i32>,
        signed: bool,
        now: Instant,
    ) -> bool {
        use crate::capture::MarkRoute;
        let Some(st) = self.panes.get_mut(&id) else {
            return false;
        };
        if st.ssh.is_some() {
            return false;
        }
        let route = st.inner.nest.route(kind, signed, now);
        let flood = st.inner.nest.take_flood(now);
        if let Some(n) = flood {
            self.commands.note_flood(n);
        }
        match route {
            MarkRoute::Own => {
                if signed && kind != PromptKind::CommandStart {
                    let ended = self
                        .panes
                        .get_mut(&id)
                        .and_then(|st| st.inner.outer_ended());
                    if let Some(r) = ended.filter(|_| self.plugin_capture_hooks()) {
                        let record = r.close(EndState::Superseded, None, now, Vec::new());
                        self.commands
                            .push_capture(CaptureEvent::End(Box::new(record)));
                    }
                }
                false
            }
            MarkRoute::Skip => true,
            MarkRoute::Inner | MarkRoute::Flooded => {
                self.entry_mark(id, kind, row, exit_code, route == MarkRoute::Inner, now);
                true
            }
        }
    }

    /// One mark of an entry under pane `id`'s running command: an entry
    /// that ends gets its record (`finished` at its end mark, else
    /// `superseded`), a start opens one whose parent is the running
    /// command, with the facts a command of the pane gets. The entry runs
    /// on the other side of that command (a host reached with ssh, a shell
    /// started by hand): its rights are never looked at, only its own
    /// line's `requested` mark. Records only while plugins follow
    /// commands here (not in a session window: the daemon logs those).
    fn entry_mark(
        &mut self,
        id: PaneId,
        kind: PromptKind,
        row: crabitty_vt_core::grid::RowId,
        exit_code: Option<i32>,
        followed: bool,
        now: Instant,
    ) {
        let tab = self
            .tab_index_of_pane(id)
            .map(|i| self.model.tabs()[i].id())
            .or_else(|| self.tray.get(id).map(|t| t.from_tab));
        let capture = self.plugin_capture_hooks();
        let titles = (capture && kind == PromptKind::OutputStart)
            .then(|| tab.map(|t| (self.title.clone(), self.tab_title(t))))
            .flatten();
        let window = self.id;
        let log = std::sync::Arc::clone(&self.commands);
        let Some(st) = self.panes.get_mut(&id) else {
            return;
        };
        let step = st.inner.mark(kind, row, followed, now);
        let mut events: Vec<CaptureEvent> = Vec::new();
        let mut started = None;
        if let Some((r, state)) = step.ended {
            let record = r.close(state, exit_code, now, Vec::new());
            if capture {
                events.push(CaptureEvent::End(Box::new(record.clone())));
                if state == EndState::Finished {
                    log.push(record);
                }
            }
        }
        // The command the entry goes under, as plugins saw it start.
        let parent = st.prompt.running.as_ref().map(|r| r.start.facts.cmd);
        if let (Some(typed), Some((window_title, tab_title)), Some(tab), Some(parent)) =
            (step.starts, titles, tab, parent)
        {
            let cwd = st.cwd.as_ref().map(|w| w.path.clone());
            let (command_line, size) = {
                let t = st.pane.lock();
                (
                    typed.and_then(|b| crate::pane_access::command_line(&t, b, row)),
                    t.size(),
                )
            };
            let facts = CommandFacts {
                capture: log.next_capture(),
                cmd: log.next_cmd(id),
                host: st
                    .cwd
                    .as_ref()
                    .and_then(|w| w.host.as_deref())
                    .and_then(|h| clean_fact(h, MAX_HOST)),
                profile: st.profile.as_deref().and_then(|p| clean_fact(p, MAX_FACT)),
                session: None,
                session_name: None,
                window_title: clean_fact(&window_title, MAX_FACT),
                tab_title: tab_title.as_deref().and_then(|t| clean_fact(t, MAX_FACT)),
                user: crate::elevation::local_account(),
                cols: size.cols,
                rows: size.rows,
                via: None,
                parent: Some(parent),
            };
            // The output captured from this mark is the entry's.
            st.pane.bind_capture(row, facts.capture);
            let start = crate::plugins::CommandStart {
                window,
                tab,
                pane: id,
                command_line,
                cwd,
                started_at: SystemTime::now(),
                facts,
            };
            let (elevation, requested) =
                crate::elevation::Sampler::requested_only(now, start.command_line.as_deref());
            events.push(CaptureEvent::Begin(Box::new(start.clone())));
            if let Some(m) = requested {
                events.push(CaptureEvent::Elevated(CommandElevated {
                    capture: start.facts.capture,
                    pane: id,
                    how: m.how,
                    by: m.by,
                }));
            }
            st.inner.running = Some(Box::new(RunningCommand {
                start: start.clone(),
                input_started: st.inner.input.take(),
                output_started: now,
                elevation,
            }));
            started = Some(start);
        }
        for e in events {
            log.push_capture(e);
        }
        if let Some(start) = started {
            self.process
                .with_plugin_bridge(|b| b.command_started(start));
        }
    }

    /// One look for elevated rights at pane `id`'s running command, when
    /// one is due; a stronger mark than before is told as `elevated`. Off
    /// the pty thread: called from the wake and the start mark. Looks only
    /// while a plugin listens to commands.
    fn elevation_look(&mut self, id: PaneId, now: Instant) {
        let listening = self.commands.is_attached();
        let Some(st) = self.panes.get_mut(&id) else {
            return;
        };
        let pid = st.pane.process_id();
        let Some(r) = st.prompt.running.as_mut() else {
            return;
        };
        if r.elevation.due().is_none_or(|d| d > now) {
            return;
        }
        let Some(pid) = pid.filter(|_| listening) else {
            // Nothing to look at: no more looks for this command.
            r.elevation.stop();
            return;
        };
        let seen = crate::elevation::look_pane(pid);
        if let Some(m) = r.elevation.record(seen) {
            let e = CaptureEvent::Elevated(CommandElevated {
                capture: r.start.facts.capture,
                pane: id,
                how: m.how,
                by: m.by,
            });
            self.commands.push_capture(e);
        }
    }

    /// The looks for elevated rights that are due (from the wake, as
    /// `foreground_wake`), and the wake for the next one.
    pub(super) fn elevation_wake(&mut self, host: &mut dyn Host, now: Instant) {
        let running: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, st)| st.prompt.running.is_some())
            .map(|(id, _)| *id)
            .collect();
        let mut next: Option<Instant> = None;
        for id in running {
            self.elevation_look(id, now);
            let due = self
                .panes
                .get(&id)
                .and_then(|st| st.prompt.running.as_ref())
                .and_then(|r| r.elevation.due());
            if let Some(d) = due {
                next = Some(next.map_or(d, |n| n.min(d)));
            }
        }
        if let Some(n) = next {
            host.schedule_wake(n);
        }
    }

    // ------------------------------------------- panes connected with ssh

    /// Tells the plugin host what the terminal knows of pane `id`'s
    /// connection when its marks mode is not the one told last (the first
    /// time too), and counts in the command log the command starts a
    /// flood that ended did not follow. Nothing for other panes.
    pub(super) fn ssh_tell(&mut self, id: PaneId, now: Instant) {
        let Some(st) = self.panes.get_mut(&id) else {
            return;
        };
        let unmarked = capture_unmarked(&st.pane);
        let Some(v) = st.ssh.as_mut() else {
            return;
        };
        if let Some(n) = v.flood.take_ended(now) {
            self.commands.note_flood(n);
        }
        let Some(marks) = v.changed(unmarked) else {
            return;
        };
        let via = crate::plugins::PaneVia {
            pane: id,
            launch: v.launch.clone(),
            marks,
        };
        self.process.with_plugin_bridge(|b| b.pane_via(via));
    }

    /// Pane `id` was placed in this window: one with a connection's fact is
    /// told to the plugin host (again, when it moved here).
    pub(super) fn ssh_pane_placed(&mut self, id: PaneId) {
        let Some(v) = self.panes.get_mut(&id).and_then(|st| st.ssh.as_mut()) else {
            return;
        };
        v.told = None;
        self.ssh_tell(id, Instant::now());
    }

    /// The wake's look at the connected panes: a mode that changed (the
    /// capture's options changed whether panes without marks are kept), a
    /// flood that ended; and the wake for the end of one that lasts.
    pub(super) fn ssh_wake(&mut self, host: &mut dyn Host, now: Instant) {
        let ids: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, st)| st.ssh.is_some())
            .map(|(id, _)| *id)
            .collect();
        let mut next: Option<Instant> = None;
        for id in ids {
            self.ssh_tell(id, now);
            if let Some(end) = self
                .panes
                .get(&id)
                .and_then(|st| st.ssh.as_ref())
                .and_then(|v| v.flood.ends())
            {
                next = Some(next.map_or(end, |n| n.min(end)));
            }
        }
        if let Some(n) = next {
            host.schedule_wake(n);
        }
    }

    /// The program of pane `id` ended with `status`: when that is the fast
    /// failure of a connection with command marks
    /// ([`ViaPane::fast_failure`](crate::instance::ViaPane::fast_failure)),
    /// the pane holds (whatever `shell.on_exit` says) with the banner that
    /// offers to connect without them, the plugin that opened it is told,
    /// and `true` is returned.
    fn ssh_failed_fast(&mut self, id: PaneId, status: Option<ExitStatus>, now: Instant) -> bool {
        let Some(st) = self.panes.get_mut(&id) else {
            return false;
        };
        let Some(v) = st.ssh.as_mut() else {
            return false;
        };
        let (code, signal) = status.map_or((None, None), |s| (s.code, s.signal));
        if !v.fast_failure(now, code, signal) {
            return false;
        }
        v.failed = true;
        let (source, alias) = (v.launch.source.clone(), v.launch.alias.clone());
        st.exited = Some(status);
        st.exit_banner = Some(crate::instance::marks_refused_banner());
        if id == self.focused_pane() {
            self.banner = None;
        }
        self.process
            .with_plugin_bridge(|b| b.ssh_marks_failed(&source, id, &alias));
        true
    }

    /// A key on pane `id`'s end banner: after a fast failure, Enter
    /// connects to the same host without command marks in the pane's place
    /// ("Connect without command marks"); a session's pane asks its daemon
    /// to start it again that way. `false`: the key is not taken here (the
    /// banner closes as every end banner does).
    pub(super) fn ssh_retry_key(&mut self, host: &mut dyn Host, id: PaneId, enter: bool) -> bool {
        if !enter {
            return false;
        }
        if self.is_session() {
            // The daemon holds the fact and lowers the marks itself.
            let refused = self.session_of_this_machine()
                && self
                    .state(id)
                    .exit_banner
                    .as_deref()
                    .is_some_and(|b| b.starts_with(crate::instance::MARKS_REFUSED));
            if refused {
                let respawn = crabitty_session_proto::intent::Intent::RespawnPane {
                    pane: super::model::wp(id),
                };
                self.session_intent(respawn, Instant::now());
            }
            return refused;
        }
        let Some((plain, profile, size)) = self.panes.get(&id).and_then(|st| {
            let v = st.ssh.as_ref().filter(|v| v.failed)?;
            let size = st.pane.lock().size();
            Some((v.plain(), st.profile.clone(), size))
        }) else {
            return false;
        };
        let Ok((profile, config)) = self.profile_config(profile.as_deref()) else {
            return false;
        };
        let (cw, ch) = self.panes.get(&id).map_or((0, 0), |st| st.cell_pixels);
        let req = crate::instance::PaneRequest {
            profile,
            config,
            command: plain.plain_argv().into_iter().map(Into::into).collect(),
            working_directory: None,
            size: crabitty_pty::WinSize {
                cols: size.cols,
                rows: size.rows,
                pixel_width: size.cols.saturating_mul(cw),
                pixel_height: size.rows.saturating_mul(ch),
            },
            notes: Vec::new(),
            restored_text: Vec::new(),
            remote: Some(Box::new(plain)),
        };
        let pane = match self.spawn(&req) {
            Ok(p) => p,
            Err(e) => {
                self.show_banner(format!("Cannot connect again: {e}"), BannerKind::Warning);
                host.request_redraw();
                return true;
            }
        };
        if let Some(old) = self.panes.remove(&id) {
            old.pane.terminate();
        }
        self.place_pane(id, pane, &req);
        self.renderer.retain_views(&[]);
        self.plugin_handles_stale();
        self.record_window();
        host.chrome_changed();
        host.request_redraw();
        true
    }

    fn palette_previewing(&self) -> bool {
        self.palette.as_ref().is_some_and(|p| p.previewing)
    }

    /// Applies a config reload: live changes now, `new-surface` changes are
    /// stored for the next pane, rejected loads show the banner (renderer
    /// spec section 11.4). The banner of an earlier rejected load clears on
    /// any successful load, even one whose change list is empty. Live
    /// changes reach every pane of every tab.
    pub fn config_reloaded(&mut self, host: &mut dyn Host, event: ReloadEvent) {
        match event {
            ReloadEvent::Rejected { diagnostics } => {
                if let Some(text) = banner_text(&diagnostics) {
                    self.show_banner(text, BannerKind::Error);
                }
            }
            ReloadEvent::Applied {
                config,
                changes,
                warnings,
            } => {
                self.banner = None;
                // The window shows the files' configuration with its
                // profile's look laid over it, now as at its creation.
                let shown = self.window_config_of(&config);
                self.file_config = *config;
                let old = std::mem::replace(&mut self.config, shown);
                self.opacity_reloaded();
                // The watcher diffs against its own snapshot, which may be
                // older than ours (the cache verifier applies too), so the
                // change list is recomputed here as well.
                let mut changes = changes;
                changes.extend(crabitty_config::diff(&old, &self.config));
                let live: HashSet<Section> = changes
                    .iter()
                    .filter(|c| c.scope == ApplyScope::Live)
                    .map(|c| c.section)
                    .collect();
                let options_before = self.renderer.options().clone();
                if live.contains(&Section::Font) {
                    self.apply_fonts(host);
                }
                if live.contains(&Section::Colors) || self.palette_previewing() {
                    // Each pane its own colours (a profile's theme); a
                    // theme preview ends.
                    let c = self.config.clone();
                    self.apply_colors_of(&c, false);
                    if let Some(p) = self.palette.as_mut() {
                        p.previewing = false;
                    }
                }
                // Whatever the section: the options in force follow the
                // configuration whenever they differ from what it gives
                // (`cursor.shape` among them, and every option added to
                // `RenderOptions` later).
                let options = self.render_options();
                if options != options_before || *self.renderer.options() != options {
                    self.renderer.set_options(options);
                    self.sync_grid();
                }
                self.renderer
                    .set_highlight_colors(apply::highlight_colors(&self.config));
                if old.window.decorations != self.config.window.decorations {
                    host.set_decorations(
                        self.config.window.decorations == crabitty_config::model::Decorations::Auto,
                    );
                }
                // Profiles may have changed; the theme directory may have.
                self.refresh_dynamic();
                if self.background.started {
                    self.list_themes();
                }
                if live.contains(&Section::Keybinds) {
                    self.rebuild_keymap();
                }
                // `[plugins]` and `[plugin."<id>"]` reach the host live
                // (plugins spec 4.8, 9.3): enable, disable, settings.
                if live.contains(&Section::Plugins) {
                    // The reload guard's probes take what the host would
                    // be given (`reload_tests`).
                    #[cfg(test)]
                    let watched = super::reload_tests::plugins_watched(&self.config);
                    #[cfg(not(test))]
                    let watched = false;
                    if !watched && let Some(m) = self.process.plugins_reconfigure(&self.config) {
                        self.show_banner(m, BannerKind::Warning);
                    }
                }
                self.plugin_core_event(crate::plugins::CoreEvent::ConfigReloaded);
                // `[notify]` and `[notifications]` reach the local event
                // bus (remote-sessions spec 13.2).
                self.local_config_reloaded();
                // `[session]` reaches the session connector's next
                // connection.
                self.session_config_reloaded();
                if self.plugins_refresh(host, std::time::Instant::now()) && self.palette.is_some() {
                    host.request_redraw();
                }
                if live.contains(&Section::Cursor) {
                    self.blink_on = true;
                    self.next_blink = None;
                }
                if live.contains(&Section::Tabs) || live.contains(&Section::Splits) {
                    let h = self.strip_height_now();
                    if h != self.strip_height {
                        self.strip_height = h;
                        host.chrome_changed();
                    }
                    self.sync_grid();
                }
                self.bar_reloaded(host, &old);
                // `window.toasts` is live: turned off, the one showing goes.
                if !self.config.window.toasts {
                    self.clear_toast();
                }
                // `tabs.title` is live: titles are made when asked for, so
                // the new mode shows at once; the window title follows.
                if old.tabs.title != self.config.tabs.title {
                    let setting = self.config.tabs.title.clone();
                    self.set_tab_title_mode(&setting);
                    self.chrome_update(host);
                }
                if let Some(text) = banner_text(&warnings) {
                    self.show_banner(text, BannerKind::Warning);
                }
            }
        }
        host.request_redraw();
    }
}

/// The hold banner of an exited pane.
pub(super) fn exit_text(status: Option<ExitStatus>) -> String {
    let what = match status {
        Some(ExitStatus { code: Some(c), .. }) => format!("exited with code {c}"),
        Some(ExitStatus {
            signal: Some(s), ..
        }) => format!("killed by signal {s}"),
        _ => "exited".into(),
    };
    format!("The program {what}. Press a key to close.")
}

/// Whether the capture of `pane` keeps output of panes without marks
/// (`capture.capture-options.unmarked`); the default when capture is off.
fn capture_unmarked(pane: &crate::Pane) -> bool {
    pane.capture_unmarked()
        .unwrap_or(crate::capture::CaptureOptions::default().unmarked)
}
