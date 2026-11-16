//! Window, tab and pane actions (`docs/specs/daily-driver.md` sections
//! 3.2 to 3.6, 4.2 and 6): `perform`, the answers to host prompts and
//! menus, tabs, splits, focus, zoom and closing with confirmation.

use std::path::{Path, PathBuf};
use std::time::Instant;

use hermitty_config::model::{ConfirmClose, NewWorkingDirectory};
use hermitty_config::{ActionRef, Config};
use hermitty_pty::{ExitStatus, WinSize};

use super::{BannerKind, CloseTarget, PaneState, Pending, Tab, TerminalWindow};
use crate::action::{ActionArg, ActionError, TabIndex};
use crate::instance::{PaneRequest, WindowRequest};
use crate::layout::{Axis, LayoutError, PaneId, SplitTree, TabId};
use crate::selection::{GridPoint, Selection, SelectionMode};
use crate::{
    ClipboardToken, ConfirmRequest, CoreError, FilePurpose, Host, Pane, PaneOptions, PromptId,
};

/// Rows a prompt jump scans at most (our choice: bounds the time the pane
/// lock is held on a huge scrollback).
const PROMPT_SCAN_ROWS: u64 = 200_000;

/// This machine's host name, for OSC 7 and `file:` host checks (spec
/// sections 3.6 and 14.2).
pub(super) fn local_host_name() -> Option<String> {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let from_file = |p: &str| {
            std::fs::read_to_string(p)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        from_file("/proc/sys/kernel/hostname")
            .or_else(|| from_file("/etc/hostname"))
            .or_else(|| std::env::var("COMPUTERNAME").ok())
            .or_else(|| std::env::var("HOSTNAME").ok())
    })
    .clone()
}

/// Whether an OSC 7 host part names this machine: empty, `localhost` or
/// our host name, compared case-insensitively.
pub(crate) fn local_host(host: Option<&str>, ours: Option<&str>) -> bool {
    match host {
        None | Some("") => true,
        Some(h) => {
            h.eq_ignore_ascii_case("localhost") || ours.is_some_and(|o| h.eq_ignore_ascii_case(o))
        }
    }
}

/// The local path of an OSC 7 directory (`/C:/x` → `C:/x` on Windows).
fn osc7_path(path: &str) -> PathBuf {
    if cfg!(windows) {
        let b = path.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            return PathBuf::from(&path[1..]);
        }
    }
    PathBuf::from(path)
}

fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Whether a profile starts WSL (detected `auto:wsl:` ids, or a program
/// named `wsl`).
fn is_wsl(profile: Option<&str>, config: &Config) -> bool {
    profile.is_some_and(|p| p.starts_with("auto:wsl:"))
        || config.shell.program.as_deref().is_some_and(|p| {
            Path::new(p)
                .file_stem()
                .is_some_and(|s| s.eq_ignore_ascii_case("wsl"))
        })
}

impl TerminalWindow {
    /// Runs an action by id (key bindings, the palette, native menus;
    /// spec section 6). The registry checks the id and parses the argument
    /// ([`ActionRegistry::resolve`](crate::action::ActionRegistry::resolve));
    /// every built-in is dispatched here. A namespaced (plugin) id that is
    /// registered returns [`ActionError::Unavailable`] until Phase 4 runs
    /// plugins.
    pub fn perform(&mut self, host: &mut dyn Host, action: &ActionRef) -> Result<(), ActionError> {
        let arg = self.registry.resolve(action)?;
        if let Some(a) = action.builtin_phase2() {
            self.action(host, a);
            return Ok(());
        }
        let now = Instant::now();
        match (action.id(), arg) {
            (_, ActionArg::Plugin(_)) => {
                return Err(ActionError::Unavailable("plugins arrive in Phase 4"));
            }
            ("new_tab", ActionArg::Profile(p)) => self.new_tab(host, p, false)?,
            ("duplicate_tab", _) => {
                let profile = self.state(self.focused_pane()).profile.clone();
                self.new_tab(host, profile, true)?;
            }
            ("close_tab", _) => {
                let id = self.active_tab();
                self.request_close(host, CloseTarget::Tab(id));
            }
            ("close_other_tabs", _) => {
                let id = self.active_tab();
                if self.tabs.len() > 1 {
                    self.request_close(host, CloseTarget::OtherTabs(id));
                }
            }
            ("move_tab_to_new_window", _) => self.move_tab_out(host)?,
            ("next_tab" | "previous_tab", _) => {
                let n = self.tabs.len();
                let i = if action.id() == "next_tab" {
                    (self.active + 1) % n
                } else {
                    (self.active + n - 1) % n
                };
                self.select_tab(host, i);
            }
            ("goto_tab", ActionArg::Tab(t)) => {
                let n = self.tabs.len();
                let i = match t {
                    TabIndex::Last => n - 1,
                    TabIndex::Nth(k) => usize::from(k - 1).min(n - 1),
                };
                self.select_tab(host, i);
            }
            ("move_tab_left" | "move_tab_right", _) => {
                let i = self.active;
                let j = if action.id() == "move_tab_left" {
                    i.checked_sub(1)
                } else {
                    (i + 1 < self.tabs.len()).then_some(i + 1)
                };
                if let Some(j) = j {
                    self.tabs.swap(i, j);
                    self.active = j;
                    self.chrome_update(host);
                }
            }
            ("rename_tab", _) => self.open_rename_prompt(host),
            ("split_right" | "split_down", ActionArg::Profile(p)) => {
                let axis = if action.id() == "split_right" {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                };
                self.split(host, axis, p)?;
            }
            ("close_pane", _) => {
                let id = self.focused_pane();
                self.request_close(host, CloseTarget::Pane(id));
            }
            ("focus_pane", ActionArg::Direction(dir)) => {
                let bounds = self.content_bounds();
                let params = self.layout_params();
                let tab = &mut self.tabs[self.active];
                let before = tab.tree.focused();
                let layout = tab.tree.layout_all(bounds, &params);
                if let Some(after) = tab.tree.focus_direction(dir, &layout) {
                    self.focus_changed(host, before, after);
                }
            }
            ("next_pane" | "previous_pane", _) => {
                let tab = &mut self.tabs[self.active];
                let before = tab.tree.focused();
                let after = tab.tree.focus_cycle(action.id() == "next_pane");
                if after != before {
                    self.focus_changed(host, before, after);
                }
            }
            ("resize_pane", ActionArg::Direction(dir)) => {
                let bounds = self.content_bounds();
                let params = self.layout_params();
                let _ = self.tabs[self.active].tree.resize(dir, 1, bounds, &params);
                host.request_redraw();
            }
            ("toggle_zoom", _) => {
                self.tabs[self.active].tree.toggle_zoom();
                self.chrome_update(host);
            }
            ("equalize_panes", _) => {
                self.tabs[self.active].tree.equalize();
                host.request_redraw();
            }
            ("new_window", ActionArg::Profile(p)) => {
                host.request_window(WindowRequest {
                    profile: p,
                    working_directory: self
                        .inherited_cwd(self.config.tabs.working_directory, false),
                    ..WindowRequest::default()
                });
            }
            ("close_window", _) => self.request_close(host, CloseTarget::Window),
            ("toggle_fullscreen", _) => host.toggle_fullscreen(),
            ("search", _) => self.open_search(host, now),
            ("search_next" | "search_previous", _) => {
                let id = self.focused_pane();
                if self.state(id).search.is_none() {
                    return Err(ActionError::Unavailable("no search is open"));
                }
                self.search_step(host, id, action.id() == "search_next");
            }
            ("scroll_to_previous_prompt" | "scroll_to_next_prompt", _) => {
                let id = self.focused_pane();
                self.jump_to_prompt(id, action.id() == "scroll_to_previous_prompt")?;
                host.request_redraw();
            }
            ("select_command_output" | "copy_command_output", _) => {
                let id = self.focused_pane();
                self.select_command_output(id)?;
                if action.id() == "copy_command_output"
                    && let Some(text) = self.selection_text_of(id)
                {
                    host.set_clipboard(crate::ClipboardKind::Clipboard, text);
                }
                host.request_redraw();
            }
            ("select_all", _) => {
                let id = self.focused_pane();
                let st = self.panes.get_mut(&id).expect("focused pane");
                let all = {
                    let t = st.pane.lock();
                    Selection::all(&t)
                };
                st.selection = Some(all);
                host.request_redraw();
            }
            ("clear_scrollback", _) => {
                let id = self.focused_pane();
                self.clear_scrollback(id)?;
                host.request_redraw();
            }
            ("open_palette", ActionArg::Mode(m)) => self.open_palette(host, m),
            ("open_settings", _) => host.open_settings(),
            ("open_config_file", _) => self.open_config_file(host)?,
            ("reload_config", _) => self.reload_now(host)?,
            ("set_theme", ActionArg::Theme(name)) => self.set_theme(host, &name)?,
            ("import_theme", _) => {
                let token = ClipboardToken(self.next_token);
                self.next_token += 1;
                host.pick_file(token, FilePurpose::ImportTheme);
            }
            ("install_terminfo", _) => {
                return Err(ActionError::Unavailable(
                    "installing the terminfo entry comes with shell integration",
                ));
            }
            ("show_about", _) => host.show_about(),
            (id, _) => return Err(ActionError::Unknown(id.to_owned())),
        }
        Ok(())
    }

    /// Scrolls the pane so the previous (older) or next OSC 133 prompt
    /// above or below the view's top row is at the top.
    fn jump_to_prompt(&mut self, id: PaneId, previous: bool) -> Result<(), ActionError> {
        use hermitty_vt_core::grid::{PromptKind, RowId};
        let st = self.panes.get_mut(&id).expect("pane");
        let target = {
            let t = st.pane.lock();
            let g = t.grid();
            let top = st.viewport_top(&t).0;
            let oldest = g.oldest_row_id().0;
            let bottom_top = g.active_row_id(0).0;
            let last = g.active_row_id(t.size().rows.saturating_sub(1)).0;
            let is_prompt = |r: u64| {
                g.row_by_id(RowId(r)).is_some_and(|row| {
                    row.row()
                        .prompt_marks()
                        .iter()
                        .any(|m| m.kind == PromptKind::PromptStart)
                })
            };
            let found = if previous {
                let stop = top.saturating_sub(PROMPT_SCAN_ROWS).max(oldest);
                (stop..top).rev().find(|&r| is_prompt(r))
            } else {
                let stop = (top + PROMPT_SCAN_ROWS).min(last);
                (top + 1..=stop).find(|&r| is_prompt(r))
            };
            found.map(|r| r.min(bottom_top))
        };
        let Some(r) = target else {
            return Err(ActionError::Unavailable(
                "no prompt there (shell integration)",
            ));
        };
        let bottom = st.pane.lock().grid().active_row_id(0).0;
        st.scroll_top = (r < bottom).then_some(RowId(r));
        Ok(())
    }

    /// Selects the output of the last command whose output started (OSC
    /// 133 C) at or above the view's bottom: from its C mark to its D mark,
    /// or to the cursor while it runs.
    fn select_command_output(&mut self, id: PaneId) -> Result<(), ActionError> {
        use hermitty_vt_core::grid::{PromptKind, RowId};
        let st = self.panes.get_mut(&id).expect("pane");
        let sel = {
            let t = st.pane.lock();
            let g = t.grid();
            let oldest = g.oldest_row_id().0;
            let bottom = g.active_row_id(t.size().rows.saturating_sub(1)).0;
            let top = st.viewport_top(&t).0;
            let view_bottom = (top + u64::from(t.size().rows)).min(bottom + 1);
            let mark = |r: u64, k: PromptKind| {
                g.row_by_id(RowId(r)).and_then(|row| {
                    row.row()
                        .prompt_marks()
                        .iter()
                        .rev()
                        .find(|m| m.kind == k)
                        .map(|m| m.col)
                })
            };
            let stop = view_bottom.saturating_sub(PROMPT_SCAN_ROWS).max(oldest);
            let start = (stop..view_bottom)
                .rev()
                .find_map(|r| mark(r, PromptKind::OutputStart).map(|c| (r, c)));
            let Some((sr, sc)) = start else {
                return Err(ActionError::Unavailable(
                    "no command output (shell integration)",
                ));
            };
            let end = (sr..=bottom)
                .find_map(|r| mark(r, PromptKind::CommandEnd).map(|c| (r, c)))
                .unwrap_or_else(|| {
                    let c = t.cursor();
                    (g.active_row_id(c.row).0, c.col)
                });
            let mut s = Selection::new(
                GridPoint {
                    row: RowId(sr),
                    col: sc,
                },
                SelectionMode::Cells,
            );
            s.head = GridPoint {
                row: RowId(end.0),
                col: end.1,
            };
            s
        };
        st.selection = Some(sel);
        Ok(())
    }

    /// `clear_scrollback`: ED 3 (xterm "Erase Saved Lines") on the pane's
    /// engine, when its parser is between sequences.
    fn clear_scrollback(&mut self, id: PaneId) -> Result<(), ActionError> {
        let st = self.panes.get_mut(&id).expect("pane");
        let done = st.with_term(|t| {
            if t.at_ground() {
                t.advance(b"\x1b[3J");
                true
            } else {
                false
            }
        });
        if !done {
            return Err(ActionError::Unavailable(
                "the program is writing a sequence",
            ));
        }
        st.scroll_top = None;
        st.selection = None;
        if let Some(b) = &st.search {
            b.refresh();
        }
        Ok(())
    }

    /// The user picked a native menu entry ([`Host::show_menu`]).
    pub fn menu_selected(&mut self, host: &mut dyn Host, action: &ActionRef) {
        if let Err(e) = self.perform(host, action)
            && !matches!(e, ActionError::NotImplemented)
        {
            self.show_banner(e.to_string(), BannerKind::Warning);
            host.request_redraw();
        }
    }

    /// The user answered a [`Host::confirm`] question.
    pub fn answer_prompt(&mut self, host: &mut dyn Host, id: PromptId, yes: bool) {
        match self.closes.remove(&id) {
            Some(Pending::Close(target)) if yes => self.close_now(host, target),
            Some(Pending::Link(target)) => self.answer_link(host, &target, yes),
            _ => {}
        }
    }

    /// The user clicked a desktop notification about `pane`: select its
    /// tab and focus it (spec section 11.4). The shell raises the window.
    pub fn notification_activated(&mut self, host: &mut dyn Host, pane: PaneId) {
        let Some(i) = self.tab_index_of_pane(pane) else {
            return;
        };
        self.select_tab(host, i);
        let before = self.focused_pane();
        if before != pane && self.tabs[self.active].tree.focus(pane).is_ok() {
            self.focus_changed(host, before, pane);
        }
    }

    /// The shell's answer to [`Host::pick_file`] (`import_theme`): the
    /// file is imported into the user theme directory (spec 9.4).
    pub fn file_picked(
        &mut self,
        host: &mut dyn Host,
        token: ClipboardToken,
        path: Option<PathBuf>,
    ) {
        let _ = token;
        if let Some(p) = path {
            self.import_theme_file(host, &p);
        }
    }

    /// The user asked to close the native window (title bar button,
    /// Alt+F4, the window menu). Returns `true` when it may close now;
    /// `false` when a confirmation is pending (the window then closes
    /// through [`Host::close`] if the user agrees).
    pub fn close_requested(&mut self, host: &mut dyn Host) -> bool {
        if !self.needs_confirmation(CloseTarget::Window) {
            return true;
        }
        self.ask_close(host, CloseTarget::Window);
        false
    }

    /// Names a tab (`None` returns to the focused pane's title).
    pub fn rename_tab(&mut self, host: &mut dyn Host, tab: TabId, name: Option<String>) {
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
            t.name = name
                .map(|n| super::strip_controls(&n))
                .filter(|n| !n.is_empty());
            self.chrome_update(host);
        }
    }

    /// Opens a request from another launch (`--tab`, IPC) or the shell as
    /// a new tab of this window.
    pub fn open_request(
        &mut self,
        host: &mut dyn Host,
        request: &WindowRequest,
    ) -> Result<TabId, ActionError> {
        let profile = request
            .profile
            .clone()
            .or_else(|| self.config.default_profile.clone());
        let config = self.profile_config(profile.as_deref())?;
        let size = self.new_tab_size();
        let req = PaneRequest {
            profile,
            config,
            command: request.command.clone(),
            working_directory: request.working_directory.clone(),
            size,
        };
        self.open_tab(host, req)
    }

    // ------------------------------------------------------------ tabs

    pub(super) fn select_tab_id(&mut self, host: &mut dyn Host, id: TabId) {
        if let Some(i) = self.tabs.iter().position(|t| t.id == id) {
            self.select_tab(host, i);
        }
    }

    /// Selects tab `i`: focus reports move, the old tab starts its
    /// activity grace, the new one's markers clear.
    pub(super) fn select_tab(&mut self, host: &mut dyn Host, i: usize) {
        if i >= self.tabs.len() || i == self.active {
            return;
        }
        let now = Instant::now();
        let old = self.focused_pane();
        self.tabs[self.active].hidden_since = Some(now);
        self.active = i;
        let tab = &mut self.tabs[i];
        tab.hidden_since = None;
        tab.bell = false;
        tab.activity = false;
        let new = tab.tree.focused();
        if self.focused {
            self.send_focus(old, false);
            self.send_focus(new, true);
        }
        self.mouse.selecting = None;
        self.ime_area = None;
        self.chrome_update(host);
    }

    /// The configuration for a new pane of `profile`, with the profile's
    /// theme resolved into colours (spec 8, 9.2).
    fn profile_config(&self, profile: Option<&str>) -> Result<Config, ActionError> {
        match profile {
            Some(name) => {
                let sources = self.process.config().sources();
                hermitty_config::profile::resolve_in(&self.config, name, sources.as_ref())
                    .map_err(|e| ActionError::BadArgument(e.to_string()))
            }
            None => Ok(self.config.clone()),
        }
    }

    /// The size a new tab's pane gets (the content area once the strip
    /// shows for one more tab).
    fn new_tab_size(&self) -> WinSize {
        let g = self.renderer.geometry();
        let h = self.strip_height_for(self.tabs.len() + 1);
        let rect = [0, h, g.surface.width, g.surface.height.saturating_sub(h)];
        let grid = self.geometry_in(rect);
        WinSize {
            cols: grid.grid.cols,
            rows: grid.grid.rows,
            pixel_width: grid.grid.cols.saturating_mul(grid.cell_width),
            pixel_height: grid.grid.rows.saturating_mul(grid.cell_height),
        }
    }

    /// The working directory for a new tab or split (spec section 3.6):
    /// `inherit` takes the focused pane's OSC 7 directory when it is local
    /// and exists, else (Linux) its program's own directory, else as
    /// `profile`; `home` the home directory; `profile` lets the profile's
    /// `working_directory` (else home) apply. Never into WSL.
    pub(super) fn inherited_cwd(&self, mode: NewWorkingDirectory, wsl: bool) -> Option<PathBuf> {
        match mode {
            NewWorkingDirectory::Home => home_dir(),
            NewWorkingDirectory::Profile => None,
            NewWorkingDirectory::Inherit => {
                if wsl {
                    return None;
                }
                let st = self.panes.get(&self.focused_pane())?;
                let ours = local_host_name();
                st.cwd
                    .as_ref()
                    .filter(|wd| local_host(wd.host.as_deref(), ours.as_deref()))
                    .map(|wd| osc7_path(&wd.path))
                    .filter(|p| p.is_absolute() && p.is_dir())
                    .or_else(|| st.pane.process_cwd().filter(|p| p.is_dir()))
            }
        }
    }

    fn new_tab(
        &mut self,
        host: &mut dyn Host,
        profile: Option<String>,
        duplicate: bool,
    ) -> Result<(), ActionError> {
        let profile = profile.or_else(|| self.config.default_profile.clone());
        let config = self.profile_config(profile.as_deref())?;
        let wsl = is_wsl(profile.as_deref(), &config);
        let mode = if duplicate {
            NewWorkingDirectory::Inherit
        } else {
            self.config.tabs.working_directory
        };
        let req = PaneRequest {
            working_directory: self.inherited_cwd(mode, wsl),
            profile,
            config,
            command: Vec::new(),
            size: self.new_tab_size(),
        };
        self.open_tab(host, req).map(|_| ())
    }

    fn open_tab(&mut self, host: &mut dyn Host, req: PaneRequest) -> Result<TabId, ActionError> {
        let pane = match self.spawn(&req) {
            Ok(p) => p,
            Err(e) => {
                self.show_banner(format!("Cannot open a tab: {e}"), BannerKind::Warning);
                host.request_redraw();
                return Ok(self.active_tab());
            }
        };
        let id = PaneId::next();
        self.insert_pane(id, pane, &req);
        let tab = Tab {
            id: TabId::next(),
            name: None,
            tree: SplitTree::single(id),
            bell: false,
            activity: false,
            hidden_since: None,
        };
        let tab_id = tab.id;
        let at = match self.config.tabs.new_tab_position {
            hermitty_config::model::NewTabPosition::End => self.tabs.len(),
            hermitty_config::model::NewTabPosition::AfterCurrent => self.active + 1,
        };
        self.tabs.insert(at, tab);
        if at <= self.active {
            self.active += 1;
        }
        self.select_tab(host, at);
        Ok(tab_id)
    }

    fn insert_pane(&mut self, id: PaneId, pane: Pane, req: &PaneRequest) {
        let mut st = PaneState::new(pane);
        st.profile = req.profile.clone();
        st.profile_title = req
            .profile
            .as_ref()
            .and_then(|p| self.config.profile.get(p))
            .and_then(|p| p.title.clone());
        st.wsl = is_wsl(req.profile.as_deref(), &req.config);
        let program = req
            .command
            .first()
            .cloned()
            .or_else(|| req.config.shell.program.clone().map(Into::into))
            .unwrap_or_default();
        st.program = Path::new(&program)
            .file_name()
            .map(|n| super::strip_controls(&n.to_string_lossy()))
            .unwrap_or_default();
        self.panes.insert(id, st);
    }

    /// Starts a pane: the spawner when one is set, else a local PTY.
    fn spawn(&mut self, req: &PaneRequest) -> Result<Pane, CoreError> {
        if let Some(f) = self.spawner.as_mut() {
            return f(req);
        }
        let launch = crate::LaunchOptions {
            working_directory: req.working_directory.clone(),
            command: req.command.clone(),
            ..crate::LaunchOptions::default()
        };
        let size = hermitty_vt_core::Size::new(req.size.cols, req.size.rows);
        let options = PaneOptions {
            command: crate::env::child_command(&req.config.shell, &launch, &self.injected),
            size: req.size,
            engine: crate::apply::engine_config(&req.config, size),
        };
        Pane::spawn_local(options, self.pane().waker().clone())
    }

    // ---------------------------------------------------------- splits

    fn split(
        &mut self,
        host: &mut dyn Host,
        axis: Axis,
        profile: Option<String>,
    ) -> Result<(), ActionError> {
        let profile = profile.or_else(|| self.config.default_profile.clone());
        let config = self.profile_config(profile.as_deref())?;
        let bounds = self.content_bounds();
        let params = self.layout_params();
        let at = self.focused_pane();
        let new = PaneId::next();
        let mut probe = self.tabs[self.active].tree.clone();
        match probe.split(at, axis, new, bounds, &params) {
            Ok(()) => {}
            Err(LayoutError::TooSmall) => {
                self.show_banner(LayoutError::TooSmall.to_string(), BannerKind::Warning);
                host.request_redraw();
                return Ok(());
            }
            Err(_) => return Err(ActionError::Unavailable("the focused pane cannot split")),
        }
        let rect = probe.layout(bounds, &params).rect_of(new).unwrap_or(bounds);
        let g = self.geometry_in(rect);
        let wsl = is_wsl(profile.as_deref(), &config);
        let req = PaneRequest {
            working_directory: self.inherited_cwd(self.config.splits.working_directory, wsl),
            profile,
            config,
            command: Vec::new(),
            size: WinSize {
                cols: g.grid.cols,
                rows: g.grid.rows,
                pixel_width: g.grid.cols.saturating_mul(g.cell_width),
                pixel_height: g.grid.rows.saturating_mul(g.cell_height),
            },
        };
        let pane = match self.spawn(&req) {
            Ok(p) => p,
            Err(e) => {
                self.show_banner(format!("Cannot split: {e}"), BannerKind::Warning);
                host.request_redraw();
                return Ok(());
            }
        };
        self.insert_pane(new, pane, &req);
        self.tabs[self.active].tree = probe;
        self.focus_changed(host, at, new);
        Ok(())
    }

    /// Focus moved inside the selected tab: focus reports, redraw.
    pub(super) fn focus_changed(&mut self, host: &mut dyn Host, before: PaneId, after: PaneId) {
        if before == after {
            return;
        }
        if self.focused {
            self.send_focus(before, false);
            self.send_focus(after, true);
        }
        self.mouse.selecting = None;
        self.ime_area = None;
        self.reset_blink(host);
        self.chrome_update(host);
    }

    /// Focuses a pane of the selected tab (mouse).
    pub(super) fn focus_pane(&mut self, host: &mut dyn Host, id: PaneId) {
        let before = self.focused_pane();
        if self.tabs[self.active].tree.focus(id).is_ok() {
            self.focus_changed(host, before, id);
        }
    }

    // --------------------------------------------------------- closing

    fn panes_of(&self, target: CloseTarget) -> Vec<PaneId> {
        match target {
            CloseTarget::Pane(p) => vec![p],
            CloseTarget::Tab(t) => self.tab_panes(t),
            CloseTarget::OtherTabs(keep) => self
                .tabs
                .iter()
                .filter(|t| t.id != keep)
                .flat_map(|t| t.tree.panes())
                .collect(),
            CloseTarget::Window => self.pane_ids(),
        }
    }

    /// `tabs.confirm_close` (spec section 3.5).
    fn needs_confirmation(&self, target: CloseTarget) -> bool {
        match self.config.tabs.confirm_close {
            ConfirmClose::Never => false,
            ConfirmClose::Always => true,
            ConfirmClose::Running => self.panes_of(target).iter().any(|p| {
                self.panes
                    .get(p)
                    .is_some_and(|s| s.exited.is_none() && s.pane.program_running() == Some(true))
            }),
        }
    }

    /// Closes `target`, asking first when `tabs.confirm_close` says so.
    pub(super) fn request_close(&mut self, host: &mut dyn Host, target: CloseTarget) {
        if self.needs_confirmation(target) {
            self.ask_close(host, target);
        } else {
            self.close_now(host, target);
        }
    }

    fn ask_close(&mut self, host: &mut dyn Host, target: CloseTarget) {
        let what = match target {
            CloseTarget::Pane(_) => "pane",
            CloseTarget::Tab(_) => "tab",
            CloseTarget::OtherTabs(_) => "the other tabs",
            CloseTarget::Window => "window",
        };
        let (question, place) = match target {
            CloseTarget::OtherTabs(_) => (format!("Close {what}?"), what.to_owned()),
            _ => (format!("Close this {what}?"), format!("this {what}")),
        };
        let id = PromptId(self.next_token);
        self.next_token += 1;
        let request = ConfirmRequest {
            title: question,
            detail: format!("A program is still running in {place}. Closing it ends the program."),
            accept: "Close".into(),
            destructive: true,
        };
        // A shell without a prompt answers `false`: treated as "no".
        if host.confirm(id, &request) {
            self.closes.insert(id, Pending::Close(target));
        }
    }

    fn close_now(&mut self, host: &mut dyn Host, target: CloseTarget) {
        match target {
            CloseTarget::Pane(p) => self.remove_pane(host, p, None),
            CloseTarget::Tab(t) => self.remove_tab(host, t, None),
            CloseTarget::OtherTabs(keep) => {
                let others: Vec<TabId> = self
                    .tabs
                    .iter()
                    .map(|t| t.id)
                    .filter(|t| *t != keep)
                    .collect();
                for t in others {
                    self.remove_tab(host, t, None);
                }
            }
            CloseTarget::Window => {
                for st in self.panes.values() {
                    st.pane.terminate();
                }
                host.close(None);
            }
        }
    }

    /// A pane whose program exited closes (`shell.on_exit`, or a key in a
    /// held pane): the window when it was the last pane, as in Phase 2.
    pub(super) fn close_exited(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        status: Option<ExitStatus>,
    ) {
        self.remove_pane(host, id, Some(status));
    }

    /// Removes a pane; its tab closes with its last pane, the window with
    /// its last tab.
    fn remove_pane(&mut self, host: &mut dyn Host, id: PaneId, status: Option<Option<ExitStatus>>) {
        let Some(i) = self.tab_index_of_pane(id) else {
            return;
        };
        if self.tabs[i].tree.is_single() {
            let t = self.tabs[i].id;
            self.remove_tab(host, t, status);
            return;
        }
        let before = self.tabs[i].tree.focused();
        if self.tabs[i].tree.remove(id).is_err() {
            return;
        }
        if let Some(st) = self.panes.remove(&id) {
            st.pane.terminate();
        }
        self.forget_pane(id);
        if self.mouse.selecting == Some(id) {
            self.mouse.selecting = None;
        }
        let after = self.tabs[i].tree.focused();
        if i == self.active && self.focused && before != after {
            self.send_focus(after, true);
        }
        self.chrome_update(host);
    }

    fn remove_tab(&mut self, host: &mut dyn Host, tab: TabId, status: Option<Option<ExitStatus>>) {
        let Some(i) = self.tabs.iter().position(|t| t.id == tab) else {
            return;
        };
        if self.tabs.len() == 1 {
            // The last tab: the window closes (Phase 2: `Host::close` with
            // the program's status). The pane stays until the shell drops
            // the window.
            for st in self.panes.values() {
                st.pane.terminate();
            }
            host.close(status.flatten());
            return;
        }
        let was_active = i == self.active;
        let removed = self.tabs.remove(i);
        for p in removed.tree.panes() {
            if let Some(st) = self.panes.remove(&p) {
                st.pane.terminate();
            }
            self.forget_pane(p);
        }
        self.mouse.selecting = None;
        if was_active {
            // The tab to the right takes its place, else the new last.
            self.active = i.min(self.tabs.len() - 1);
            let tab = &mut self.tabs[self.active];
            tab.hidden_since = None;
            tab.bell = false;
            tab.activity = false;
            let p = tab.tree.focused();
            if self.focused {
                self.send_focus(p, true);
            }
        } else if i < self.active {
            self.active -= 1;
        }
        self.chrome_update(host);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc7_hosts() {
        assert!(local_host(None, Some("box")));
        assert!(local_host(Some(""), None));
        assert!(local_host(Some("LocalHost"), None));
        assert!(local_host(Some("BOX"), Some("box")));
        assert!(!local_host(Some("other"), Some("box")));
        assert!(!local_host(Some("box"), None));
    }

    #[test]
    fn wsl_profiles() {
        let mut c = Config::default();
        assert!(is_wsl(Some("auto:wsl:Ubuntu"), &c));
        assert!(!is_wsl(Some("work"), &c));
        c.shell.program = Some("WSL.exe".into());
        assert!(is_wsl(None, &c));
        c.shell.program = Some("/usr/bin/wsl".into());
        assert!(is_wsl(None, &c));
    }
}
