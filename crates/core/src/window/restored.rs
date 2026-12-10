//! A plain window brought back from its record
//! ([`crate::window_restore`]): the tabs and the splits of the saved
//! layout document, each pane a new process of its profile's program in
//! its folder.
//!
//! The shell builds the window around one pane that runs nothing and then
//! calls [`TerminalWindow::restore_plain`]. The record is read from a
//! file, so nothing in it is taken on trust: the document is validated,
//! every pane of the tabs must have exactly one record, every folder and
//! profile is checked again ([`pane_start`]), and the ids are new ones of
//! this process. A pane never gets a command from here: the request's
//! command is always empty, so what starts is what a new tab of the
//! profile starts. With kept text on (`crate::kept_text`), a pane first
//! shows the rows its file kept, as text and SGR only.
//!
//! The rebuilding itself ([`Rebuild`]) is shared with the windows of a
//! layout file (`super::applied`). A pane of it runs a command only when
//! it is given a [`Program`], and only the admission of a layout file
//! makes one: a record has no way to one, so the restore always passes
//! `None`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crabitty_pty::WinSize;

use super::{BannerKind, TerminalWindow};
use crate::instance::layouts::Program;
use crate::instance::{PaneRequest, working_directory_is_acceptable};
use crate::layout::{PaneId, Rect, TabId};
use crate::session_layout::{LayoutTab, SessionLayout, WireIds};
use crate::window_registry::{PaneRecord, WindowKind, WindowRecord, name_ok};
use crate::window_restore::{MAX_PANES, PaneStart, pane_start};
use crate::{CoreError, Host, LaunchOptions, Pane, Waker};

/// New ids of this process for the ids of a record.
#[derive(Default)]
pub(super) struct FreshIds {
    pub(super) panes: HashMap<u64, PaneId>,
    tabs: HashMap<u64, TabId>,
}

/// What a blank window is rebuilt as.
pub(super) struct Rebuild<'a> {
    /// The tabs and the splits, with ids of this process.
    pub layout: SessionLayout,
    /// Every pane of the tabs, once.
    pub panes: Vec<RebuildPane<'a>>,
    /// The window's name, taken if it is a valid one that is free.
    pub name: Option<&'a str>,
}

/// One pane of a [`Rebuild`].
pub(super) struct RebuildPane<'a> {
    pub id: PaneId,
    /// Its profile, its folder and the lines shown above its prompt.
    pub start: PaneStart,
    /// The program it runs in place of its profile's. Only a layout file
    /// that passed its admission has one to give.
    pub program: Option<&'a Program>,
    /// Its kept text from the last run (`crate::kept_text`), as text and
    /// SGR; empty for a layout file.
    pub text: Vec<u8>,
}

impl WireIds for FreshIds {
    fn pane(&mut self, w: u64) -> PaneId {
        *self.panes.entry(w).or_insert_with(PaneId::next)
    }
    fn tab(&mut self, w: u64) -> TabId {
        *self.tabs.entry(w).or_insert_with(TabId::next)
    }
    fn wire_pane(&self, p: PaneId) -> u64 {
        p.0
    }
    fn wire_tab(&self, t: TabId) -> u64 {
        t.0
    }
}

/// The pane shown where a program could not start: the reason as text.
pub(super) fn unstarted(req: &PaneRequest, error: &CoreError, waker: Arc<dyn Waker>) -> Pane {
    // The name of what did not start, shown as text: no control
    // character of it reaches the grid.
    let program: String = match req.command.first() {
        Some(program) => program.to_string_lossy().into_owned(),
        None => crate::env::child_command(&req.config.shell, &LaunchOptions::default(), &[])
            .program
            .to_string_lossy()
            .into_owned(),
    }
    .chars()
    .filter(|c| !c.is_control())
    .take(256)
    .collect();
    let text = crate::startup::failure_text(&program, &error.to_string());
    let size = crabitty_vt_core::Size::new(req.size.cols, req.size.rows);
    let engine = crate::apply::engine_config(&req.config, size);
    Pane::message(&text, crate::startup::FAILED_STATUS, engine, waker)
}

impl TerminalWindow {
    /// Whether nothing has been done in this window: no key and no
    /// composed text has gone to it and it still has its one tab of one
    /// pane. A shell closes such a first window once the restored windows
    /// are up.
    #[must_use]
    pub fn untouched(&self) -> bool {
        !self.touched && self.blank()
    }

    /// One tab of one pane and nothing parked.
    fn blank(&self) -> bool {
        self.model.len() == 1
            && self.model.tabs()[0].tree().is_single()
            && self.model.tray().is_empty()
    }

    /// Makes this window the plain window `record` describes: its tabs
    /// and splits, each pane a new process of its profile's program in
    /// its folder, and its old name if no other window has it. The pane
    /// the window had is ended.
    ///
    /// For a window that was built for this and shows one pane that runs
    /// nothing. `false`, and no change, when the window is in use (more
    /// than one pane, a session window, a hand-over under way), when the
    /// record is neither a plain window nor one that was a session only
    /// because new windows were kept running, or when the record does not hold
    /// together. A program that cannot start leaves its pane with the
    /// reason, as a first window does.
    pub fn restore_plain(&mut self, host: &mut dyn Host, record: &WindowRecord) -> bool {
        self.restore_plain_with(host, record, None)
    }

    /// [`restore_plain`](Self::restore_plain); with `preludes`, what each
    /// pane shows above its prompt is taken from it (by the record's pane
    /// id; a pane it does not name shows nothing) instead of from the kept
    /// text's files and the lines worked out now: what a restored window
    /// that was to be a session had taken already.
    pub(super) fn restore_plain_with(
        &mut self,
        host: &mut dyn Host,
        record: &WindowRecord,
        preludes: Option<&[(u64, Vec<u8>)]>,
    ) -> bool {
        // A window that was a session only because new windows were kept
        // running is built the same way when its session is gone.
        let (WindowKind::Plain {
            name,
            layout: doc,
            panes: records,
        }
        | WindowKind::DefaultSession {
            name,
            layout: doc,
            panes: records,
            ..
        }) = &record.kind
        else {
            return false;
        };
        if !self.rebuildable() {
            return false;
        }
        if records.is_empty()
            || records.len() > MAX_PANES
            || doc.panes.len() != records.len()
            || !doc.tray.is_empty()
        {
            return false;
        }
        let mut ids = FreshIds::default();
        let Ok(layout) = SessionLayout::from_doc(doc, &mut ids) else {
            return false;
        };
        // Every pane of the tabs has exactly one record.
        let order = layout.pane_ids();
        let shown: HashSet<PaneId> = order.iter().copied().collect();
        let mut by_pane: HashMap<PaneId, &PaneRecord> = HashMap::with_capacity(records.len());
        for r in records {
            let Some(id) = ids.panes.get(&r.pane) else {
                return false;
            };
            if !shown.contains(id) || by_pane.insert(*id, r).is_some() {
                return false;
            }
        }
        if by_pane.len() != shown.len() || order.len() != shown.len() {
            return false;
        }

        let detected = self.process.detected();
        let home = super::actions::home_dir();
        let kept = self.process.kept_text();
        let panes = order
            .iter()
            .map(|id| {
                let mut start = pane_start(
                    by_pane[id],
                    &|n| crate::profile::exists(&self.config, n, &detected),
                    &working_directory_is_acceptable,
                    home.as_deref(),
                );
                let text = match preludes {
                    // The lines are in the prelude already.
                    Some(p) => {
                        start.notes.clear();
                        p.iter()
                            .find(|(pane, _)| *pane == by_pane[id].pane)
                            .map(|(_, b)| b.clone())
                            .unwrap_or_default()
                    }
                    // Read, checked and removed here; nothing while kept
                    // text is off.
                    None => kept.take(record, by_pane[id].pane),
                };
                RebuildPane {
                    id: *id,
                    start,
                    // A record never names a program.
                    program: None,
                    text,
                }
            })
            .collect();
        self.rebuild(
            host,
            Rebuild {
                layout,
                panes,
                name: Some(name),
            },
        );
        true
    }

    /// Whether this window can be rebuilt: it is not a session's window,
    /// hands nothing over and shows one tab of one pane.
    pub(super) fn rebuildable(&self) -> bool {
        self.session.is_none() && !self.handover_busy() && self.blank()
    }

    /// Makes this window what `rebuild` describes and ends the pane it
    /// had. For a window that is [`rebuildable`](Self::rebuildable); the
    /// caller has checked that every pane of the tabs is in the list
    /// once. A program that cannot start leaves its pane with the reason,
    /// as a first window does.
    pub(super) fn rebuild(&mut self, host: &mut dyn Host, rebuild: Rebuild<'_>) {
        let Rebuild {
            layout,
            panes,
            name,
        } = rebuild;
        // The programs start before the window changes: one that cannot
        // start still gets its pane.
        let sizes = self.sizes_in(&layout);
        let waker = self.pane().waker().clone();
        let mut started = Vec::with_capacity(panes.len());
        for RebuildPane {
            id,
            start,
            program,
            text,
        } in panes
        {
            let (profile, config) = self
                .profile_config(start.profile.as_deref())
                .or_else(|_| self.profile_config(None))
                .unwrap_or_else(|_| (None, self.config.clone()));
            let command = program.map(|p| p.argv().to_vec()).unwrap_or_default();
            // A connection a plugin contributed starts again with its
            // facts and without command marks.
            let remote = self.restored_remote(profile.as_deref(), &command);
            let req = PaneRequest {
                profile,
                config,
                command,
                working_directory: start.folder,
                size: sizes
                    .get(&id)
                    .copied()
                    .unwrap_or_else(|| self.new_tab_size()),
                notes: start.notes,
                restored_text: text,
                remote,
            };
            let pane = match self.spawn(&req) {
                Ok(p) => p,
                Err(e) => unstarted(&req, &e, waker.clone()),
            };
            started.push((id, pane, req));
        }

        let now = Instant::now();
        let old: Vec<PaneId> = self.panes.keys().copied().collect();
        self.model.replace_layout(layout);
        for (id, pane, req) in started {
            self.place_pane(id, pane, &req);
        }
        for p in old {
            if let Some(st) = self.panes.remove(&p) {
                st.pane.terminate();
            }
            self.forget_pane(p);
        }
        let active = self.active_tab();
        let hidden: Vec<TabId> = self
            .model
            .tabs()
            .iter()
            .map(LayoutTab::id)
            .filter(|t| *t != active)
            .collect();
        for tab in hidden {
            self.model.set_hidden(tab, Some(now));
        }
        // The name if it is free; else the one the window has.
        if let Some(name) = name
            && name_ok(name)
        {
            let _ = self.restore_window_name(name);
        }
        self.mouse.selecting = None;
        self.ime_area = None;
        self.renderer.retain_views(&[]);
        self.plugin_handles_stale();
        if self.focused {
            self.send_focus(self.focused_pane(), true);
        }
        self.reset_blink(host);
        self.chrome_update(host);
        self.record_window();
    }

    /// The size each pane of `layout` gets in this window's surface: its
    /// rectangle in its tab, below the strip `layout`'s tabs need.
    fn sizes_in(&self, layout: &SessionLayout) -> HashMap<PaneId, WinSize> {
        let g = self.renderer.geometry();
        // Nothing is parked in a rebuilt window: no tray band.
        let bounds: Rect = self
            .bands_with(self.strip_height_for(layout.tabs().len()), 0)
            .content(g.surface.width, g.surface.height);
        let params = self.layout_params();
        let size_of = |rect: Rect| {
            let grid = self.geometry_in(rect);
            WinSize {
                cols: grid.grid.cols,
                rows: grid.grid.rows,
                pixel_width: grid.grid.cols.saturating_mul(grid.cell_width),
                pixel_height: grid.grid.rows.saturating_mul(grid.cell_height),
            }
        };
        let mut out = HashMap::new();
        for tab in layout.tabs() {
            let shown = tab.tree().layout(bounds, &params);
            let all = tab.tree().layout_all(bounds, &params);
            for pane in tab.tree().panes() {
                let rect = shown.rect_of(pane).or_else(|| all.rect_of(pane));
                out.insert(pane, size_of(rect.unwrap_or(bounds)));
            }
        }
        out
    }

    /// Shows what a restore did not bring back (`text`, one or more full
    /// sentences) in this window until the user dismisses it.
    pub fn show_restore_summary(&mut self, host: &mut dyn Host, text: &str) {
        self.show_banner(text.to_owned(), BannerKind::Error);
        host.request_redraw();
    }
}
