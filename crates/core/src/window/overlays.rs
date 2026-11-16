//! The overlays of a window: the command palette (`docs/specs/daily-driver.md`
//! section 6.4, with its text prompts and the theme preview) and the
//! search bars of the panes (section 5), following the lifecycles their
//! modules document (`crate::palette`, `crate::search::SearchBar`).

use std::time::Instant;

use hermitty_config::ActionRef;
use hermitty_config::model::ThemeSetting;
use hermitty_render::ChromeItem;
use hermitty_vt_core::grid::RowId;
use hermitty_vt_core::input::KeyEvent;

use super::{BannerKind, PaletteState, TerminalWindow};
use crate::action::{Category, Entry};
use crate::chrome::ChromeColors;
use crate::layout::PaneId;
use crate::palette::{
    OverlayMetrics, OverlayStyle, Palette, PaletteMode, PaletteOutcome, TextPrompt,
};
use crate::search::{Match, SearchBar, SearchBarOutcome};
use crate::selection::{GridPoint, Selection, SelectionMode};
use crate::{Host, apply};

impl TerminalWindow {
    // ------------------------------------------------------------ drawing

    pub(super) fn overlay_metrics(&self) -> OverlayMetrics {
        let g = self.renderer.geometry();
        OverlayMetrics {
            cell_width: f32::from(g.cell_width),
            cell_height: f32::from(g.cell_height),
            scale: g.surface.scale.0,
        }
    }

    pub(super) fn overlay_style(&self) -> OverlayStyle {
        let c = &self.config.colors;
        let accent = ChromeColors::from_config(c).accent;
        OverlayStyle::derive(
            [c.foreground.r, c.foreground.g, c.foreground.b],
            [c.background.r, c.background.g, c.background.b],
            [accent[0], accent[1], accent[2]],
        )
    }

    /// Overlay items for the frame: the search bars of the visible panes,
    /// then the palette on top.
    pub(super) fn overlay_items(&self) -> Vec<ChromeItem> {
        let any_search = self.panes.values().any(|s| s.search.is_some());
        if self.palette.is_none() && !any_search {
            return Vec::new();
        }
        let m = self.overlay_metrics();
        let style = self.overlay_style();
        let preedit = self.preedit.as_ref().map(|p| p.text.as_str());
        let focused = self.focused_pane();
        let mut out = Vec::new();
        if any_search {
            let rects: Vec<(PaneId, [u32; 4])> = if self.single_view() {
                let g = self.renderer.geometry();
                vec![(focused, [0, 0, g.surface.width, g.surface.height])]
            } else {
                self.layout().panes
            };
            for (id, r) in rects {
                if let Some(bar) = self.panes.get(&id).and_then(|s| s.search.as_ref()) {
                    let pre = if id == focused && self.palette.is_none() {
                        preedit
                    } else {
                        None
                    };
                    out.extend(bar.overlay(r.map(|v| v as f32), &m, &style, pre));
                }
            }
        }
        if let Some(p) = &self.palette {
            let area = self.content_bounds().map(|v| v as f32);
            out.extend(p.palette.overlay(area, &m, &style, preedit));
        }
        out
    }

    // ------------------------------------------------------------ palette

    /// Whether the palette is open.
    pub fn palette_open(&self) -> bool {
        self.palette.is_some()
    }

    /// The palette, while open (tests, accessibility later).
    pub fn palette(&self) -> Option<&Palette> {
        self.palette.as_ref().map(|p| &p.palette)
    }

    /// One `goto_tab:N` entry per tab, for the tabs mode.
    fn tab_entries(&self) -> Vec<Entry> {
        self.tabs
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let action = ActionRef::parse(&format!("goto_tab:{}", i + 1)).ok()?;
                let title = self.tab_title(t.id).unwrap_or_default();
                Some(Entry::new(
                    action,
                    format!("{}: {title}", i + 1),
                    Category::Tab,
                ))
            })
            .collect()
    }

    /// `open_palette[:mode]`.
    pub(super) fn open_palette(&mut self, host: &mut dyn Host, mode: PaletteMode) {
        self.close_palette(host, false);
        let mut palette = Palette::new(mode);
        let tabs = self.tab_entries();
        let entries = self
            .registry
            .palette_entries(mode, Some(&self.keymap), &tabs);
        let recent = self.process.recent_actions();
        palette.set_candidates(entries, &recent);
        self.palette = Some(PaletteState {
            palette,
            previewing: false,
            plugin: None,
            pick: Vec::new(),
        });
        self.preedit = None;
        host.request_redraw();
    }

    /// `rename_tab`: a one-line prompt with the tab's title.
    pub(super) fn open_rename_prompt(&mut self, host: &mut dyn Host) {
        self.close_palette(host, false);
        let tab = self.active_tab();
        let current = self.tab_title(tab).unwrap_or_default();
        self.palette = Some(PaletteState {
            palette: Palette::text_prompt(TextPrompt::RenameTab, &current),
            previewing: false,
            plugin: None,
            pick: Vec::new(),
        });
        self.preedit = None;
        host.request_redraw();
    }

    /// A plugin's one-line text prompt in the palette (plugins spec 6.6),
    /// labelled with the plugin's name.
    pub(super) fn open_plugin_text_prompt(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        prompt: u64,
        label: String,
        initial: &str,
        secret: bool,
    ) {
        self.close_palette(host, false);
        let p = TextPrompt::Plugin {
            plugin: plugin.to_owned(),
            prompt,
            label,
            secret,
        };
        self.palette = Some(PaletteState {
            palette: Palette::text_prompt(p, if secret { "" } else { initial }),
            previewing: false,
            plugin: Some((plugin.to_owned(), prompt)),
            pick: Vec::new(),
        });
        self.preedit = None;
        host.request_redraw();
    }

    /// A plugin's pick prompt in the palette: `entries[i]` stands for
    /// `ids[i]`.
    pub(super) fn open_plugin_pick(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        prompt: u64,
        entries: Vec<Entry>,
        ids: Vec<String>,
    ) {
        self.close_palette(host, false);
        let mut palette = Palette::new(PaletteMode::Pick);
        palette.set_candidates(entries, &[]);
        self.palette = Some(PaletteState {
            palette,
            previewing: false,
            plugin: Some((plugin.to_owned(), prompt)),
            pick: ids,
        });
        self.preedit = None;
        host.request_redraw();
    }

    /// Closes a plugin's prompt if the palette shows it (the plugin closed
    /// it; no answer is sent).
    pub(super) fn close_plugin_prompt(&mut self, host: &mut dyn Host, plugin: &str, prompt: u64) {
        let ours = self
            .palette
            .as_ref()
            .and_then(|p| p.plugin.as_ref())
            .is_some_and(|(pl, pr)| pl == plugin && *pr == prompt);
        if ours {
            if let Some(p) = self.palette.as_mut() {
                p.plugin = None;
            }
            self.close_palette(host, false);
        }
    }

    /// Closes the palette; a theme preview is undone unless `keep_preview`
    /// (a theme was chosen and its reload is on the way). A plugin prompt
    /// still open is answered "cancelled".
    pub(super) fn close_palette(&mut self, host: &mut dyn Host, keep_preview: bool) {
        if let Some(p) = self.palette.take() {
            if p.previewing && !keep_preview {
                self.restore_colors();
            }
            if let Some((plugin, prompt)) = p.plugin {
                self.plugin_ui_event(host, &plugin, crate::plugins::UiEvent::Cancelled(prompt));
            }
            host.request_redraw();
        }
    }

    /// A key while the palette is open. Always consumed.
    pub(super) fn palette_key(&mut self, host: &mut dyn Host, key: &KeyEvent) {
        let Some(p) = self.palette.as_mut() else {
            return;
        };
        let outcome = p.palette.key(key);
        self.palette_outcome(host, outcome);
    }

    /// Committed text (IME, paste) while the palette is open.
    pub(super) fn palette_text(&mut self, host: &mut dyn Host, text: &str) {
        let Some(p) = self.palette.as_mut() else {
            return;
        };
        let outcome = p.palette.insert_text(text);
        self.palette_outcome(host, outcome);
    }

    fn palette_outcome(&mut self, host: &mut dyn Host, outcome: PaletteOutcome) {
        match outcome {
            PaletteOutcome::Open => {
                self.preview_selected();
                host.request_redraw();
            }
            PaletteOutcome::Closed => self.close_palette(host, false),
            PaletteOutcome::Text(TextPrompt::RenameTab, text) => {
                self.close_palette(host, false);
                let tab = self.active_tab();
                let name = (!text.trim().is_empty()).then_some(text);
                self.rename_tab(host, tab, name);
            }
            PaletteOutcome::Text(TextPrompt::Plugin { plugin, prompt, .. }, text) => {
                if let Some(p) = self.palette.as_mut() {
                    p.plugin = None;
                }
                self.close_palette(host, false);
                self.plugin_ui_event(host, &plugin, crate::plugins::UiEvent::Text(prompt, text));
            }
            PaletteOutcome::Run(action)
                if self
                    .palette
                    .as_ref()
                    .is_some_and(|p| p.palette.mode == PaletteMode::Pick) =>
            {
                let Some(mut p) = self.palette.take() else {
                    return;
                };
                let picked = action
                    .arg()
                    .and_then(|a| a.parse::<usize>().ok())
                    .and_then(|i| p.pick.get(i).cloned());
                // A row that maps to nothing leaves the prompt to be
                // cancelled by the close below.
                let answer = match picked {
                    Some(id) => p.plugin.take().map(|(plugin, prompt)| (plugin, prompt, id)),
                    None => None,
                };
                self.palette = Some(p);
                self.close_palette(host, false);
                if let Some((plugin, prompt, id)) = answer {
                    self.plugin_ui_event(
                        host,
                        &plugin,
                        crate::plugins::UiEvent::Picked(prompt, id),
                    );
                }
            }
            PaletteOutcome::Run(action) => {
                let keep = action.id() == "set_theme";
                self.close_palette(host, keep);
                self.process.with(|u| u.recent.record(&action));
                if let Err(e) = self.perform(host, &action) {
                    self.show_banner(format!("{}: {e}", action.as_str()), BannerKind::Warning);
                    host.request_redraw();
                }
            }
        }
    }

    /// Themes mode: shows the highlighted theme's colours.
    fn preview_selected(&mut self) {
        let Some(p) = self.palette.as_ref() else {
            return;
        };
        if p.palette.mode != PaletteMode::Themes {
            return;
        }
        let name = p
            .palette
            .selected_entry()
            .filter(|e| e.action.id() == "set_theme")
            .and_then(|e| e.action.arg())
            .map(str::to_owned);
        let Some(name) = name else {
            return;
        };
        let sources = self.process.config().sources();
        if let Ok(colors) =
            hermitty_config::theme_colors(sources.as_ref(), &ThemeSetting::Name(name))
        {
            let mut c = self.config.clone();
            c.colors = colors;
            self.apply_colors_of(&c, true);
            if let Some(p) = self.palette.as_mut() {
                p.previewing = true;
            }
        }
    }

    /// Puts the configuration's colours back (and each pane's profile
    /// theme).
    pub(super) fn restore_colors(&mut self) {
        let c = self.config.clone();
        self.apply_colors_of(&c, false);
    }

    /// Applies `c`'s colours to the renderer and to the panes: every pane
    /// when `all`, else each pane its own (a profile's theme).
    pub(super) fn apply_colors_of(&mut self, c: &hermitty_config::Config, all: bool) {
        let window = apply::default_colors(c);
        let sources = self.process.config().sources();
        for st in self.panes.values() {
            let colors = match (&st.profile, all) {
                (Some(p), false)
                    if self
                        .config
                        .profile
                        .get(p)
                        .is_some_and(|p| p.theme.is_some()) =>
                {
                    hermitty_config::profile::resolve_in(&self.config, p, sources.as_ref())
                        .map_or_else(|_| window.clone(), |pc| apply::default_colors(&pc))
                }
                _ => window.clone(),
            };
            st.with_term(|t| t.set_default_colors(colors));
        }
        self.renderer.set_options(apply::render_options(c));
        self.renderer
            .set_highlight_colors(apply::highlight_colors(c));
    }

    // ------------------------------------------------------------- search

    /// Whether the focused pane's search bar has the keyboard.
    pub(super) fn search_has_keyboard(&self) -> bool {
        self.palette.is_none()
            && self
                .panes
                .get(&self.focused_pane())
                .is_some_and(|s| s.search.is_some())
    }

    /// The query of a pane's open search bar.
    pub fn search_query(&self, pane: PaneId) -> Option<&str> {
        self.panes
            .get(&pane)?
            .search
            .as_ref()
            .map(|b| b.query.as_str())
    }

    /// A pane's search bar (tests and the count shown).
    pub fn search_bar(&self, pane: PaneId) -> Option<&SearchBar> {
        self.panes.get(&pane)?.search.as_ref()
    }

    /// `search`: opens the focused pane's bar (or keeps it), with the
    /// selection as the query when it is one line (our choice).
    pub(super) fn open_search(&mut self, host: &mut dyn Host, now: Instant) {
        let id = self.focused_pane();
        let initial = self
            .selection_text_of(id)
            .filter(|t| !t.contains('\n') && t.len() <= crate::search::MAX_QUERY_BYTES);
        let search = self.config.search.clone();
        let Some(st) = self.panes.get_mut(&id) else {
            return;
        };
        if st.search.is_none() {
            let mut bar = SearchBar::new(&search);
            if let Some(q) = initial {
                bar.insert_text(&q, now);
                bar.restart(st.pane.terminal(), st.pane.waker());
            }
            st.search = Some(bar);
        }
        self.preedit = None;
        host.request_redraw();
    }

    /// Closes a pane's bar: highlights go, the selection stays.
    pub(super) fn close_search(&mut self, host: &mut dyn Host, id: PaneId) {
        if let Some(st) = self.panes.get_mut(&id)
            && st.search.take().is_some()
        {
            host.request_redraw();
        }
    }

    /// A key for the focused pane's bar.
    pub(super) fn search_key(&mut self, host: &mut dyn Host, key: &KeyEvent, now: Instant) {
        let id = self.focused_pane();
        let Some(bar) = self.panes.get_mut(&id).and_then(|s| s.search.as_mut()) else {
            return;
        };
        let outcome = bar.key(key, now);
        self.search_outcome(host, id, outcome, now);
    }

    /// Committed text for the focused pane's bar.
    pub(super) fn search_text(&mut self, host: &mut dyn Host, text: &str, now: Instant) {
        let id = self.focused_pane();
        let Some(bar) = self.panes.get_mut(&id).and_then(|s| s.search.as_mut()) else {
            return;
        };
        let outcome = bar.insert_text(text, now);
        self.search_outcome(host, id, outcome, now);
    }

    fn search_outcome(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        outcome: SearchBarOutcome,
        now: Instant,
    ) {
        match outcome {
            SearchBarOutcome::Open => {
                if let Some(at) = self
                    .panes
                    .get(&id)
                    .and_then(|s| s.search.as_ref())
                    .and_then(SearchBar::deadline)
                {
                    host.schedule_wake(at.max(now));
                }
                host.request_redraw();
            }
            SearchBarOutcome::Closed => self.close_search(host, id),
            SearchBarOutcome::Next => self.search_step(host, id, true),
            SearchBarOutcome::Previous => self.search_step(host, id, false),
        }
    }

    /// `search_next` / `search_previous`: moves the current match, scrolls
    /// it to the middle of the view and selects it (spec 5.1).
    pub(super) fn search_step(&mut self, host: &mut dyn Host, id: PaneId, forward: bool) {
        let Some(st) = self.panes.get_mut(&id) else {
            return;
        };
        let Some(bar) = st.search.as_mut() else {
            return;
        };
        // A query still in its debounce runs now.
        if bar.deadline().is_some() {
            let (term, waker) = (st.pane.terminal().clone(), st.pane.waker().clone());
            bar.tick(
                Instant::now() + crate::search::SEARCH_DEBOUNCE,
                &term,
                &waker,
            );
        }
        bar.poll();
        if let Some(m) = bar.step(forward) {
            self.reveal_match(id, m);
        }
        host.request_redraw();
    }

    /// Scrolls `m` to the middle of the pane's view and selects it.
    fn reveal_match(&mut self, id: PaneId, m: Match) {
        let Some(st) = self.panes.get_mut(&id) else {
            return;
        };
        let top = {
            let t = st.pane.lock();
            let g = t.grid();
            let bottom_top = g.active_row_id(0).0;
            let oldest = g.oldest_row_id().0;
            let half = u64::from(t.size().rows / 2);
            let want = m.start.row.0.saturating_sub(half).max(oldest);
            (want < bottom_top).then_some(RowId(want))
        };
        st.scroll_top = top;
        let mut sel = Selection::new(
            GridPoint {
                row: m.start.row,
                col: m.start.col,
            },
            SelectionMode::Cells,
        );
        sel.head = GridPoint {
            row: m.end.row,
            col: m.end.col,
        };
        st.selection = Some(sel);
    }

    /// Search work on a wake: debounced restarts, the threads' results,
    /// and new output. Returns whether a visible bar or its highlights
    /// changed.
    pub(super) fn search_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let visible = self.visible_panes();
        let mut redraw = false;
        for (id, st) in &mut self.panes {
            let Some(bar) = st.search.as_mut() else {
                continue;
            };
            let mut changed = false;
            match bar.deadline() {
                Some(d) if now >= d => {
                    let (term, waker) = (st.pane.terminal().clone(), st.pane.waker().clone());
                    changed |= bar.tick(now, &term, &waker);
                }
                Some(d) => host.schedule_wake(d),
                None => {}
            }
            if st.pane.is_dirty() {
                bar.refresh();
            }
            changed |= bar.poll();
            redraw |= changed && visible.contains(id);
        }
        redraw
    }
}
