//! Window, tab and pane actions (`docs/specs/daily-driver.md` sections
//! 3.2 to 3.6, 4.2 and 6): `perform`, the answers to host prompts and
//! menus, tabs, splits, focus, zoom and closing with confirmation.

use std::path::PathBuf;
use std::time::Instant;

use crabitty_config::model::{ConfirmClose, NewWorkingDirectory};
use crabitty_config::{ActionRef, Config};
use crabitty_pty::{ExitStatus, WinSize};
use crabitty_session_proto::intent::{self as pi, Intent};

use super::model::{ended, no_launch, spawned, wdir, wp, wt};
use super::park::RestoreTarget;
use super::{BannerKind, CloseTarget, PaneState, Pending, TerminalWindow};
use crate::action::{ActionArg, ActionError, TabIndex};
use crate::instance::{PaneRequest, WindowRequest};
use crate::layout::{Axis, LayoutError, PaneId, TabId};
use crate::selection::{GridPoint, Selection, SelectionMode};
use crate::session_layout::IntentError;
use crate::{ClipboardToken, ConfirmRequest, CoreError, FilePurpose, Host, Pane, PromptId};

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
        crate::elevation::kernel_host_name()
            .or_else(|| from_file("/proc/sys/kernel/hostname"))
            .or_else(|| from_file("/etc/hostname"))
            .or_else(|| std::env::var("COMPUTERNAME").ok())
            .or_else(|| std::env::var("HOSTNAME").ok())
    })
    .clone()
}

/// The text a refused layout intent shows.
pub(super) fn intent_text(e: &IntentError) -> String {
    match e {
        IntentError::Stale => "the layout changed".into(),
        IntentError::NeedsConfirm(t) | IntentError::Refused(t) => t.clone(),
    }
}

/// The wire form of a split axis.
pub(super) fn wire_axis(a: Axis) -> pi::Axis {
    match a {
        Axis::Horizontal => pi::Axis::Horizontal,
        Axis::Vertical => pi::Axis::Vertical,
    }
}

/// A new pane's launch as a session intent carries it: profile, directory
/// and argument vector (never a shell line).
fn session_launch_of(req: &PaneRequest) -> pi::Launch {
    pi::Launch {
        profile: req.profile.clone(),
        cwd: req
            .working_directory
            .as_ref()
            .and_then(|p| p.to_str())
            .map(str::to_owned),
        argv: (!req.command.is_empty()).then(|| {
            req.command
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        }),
    }
}

pub(super) fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

use crate::profile::is_wsl;

/// What `open_help` shows where the shell has no help window. The key
/// bindings page of Settings and the command palette list the keys too.
const NO_HELP_WINDOW: &str = "Help cannot open in this window. Settings and the command palette \
     list every action with its keys.";

impl TerminalWindow {
    /// Runs an action by id (key bindings, the palette, native menus;
    /// spec section 6). The registry checks the id and parses the argument
    /// ([`ActionRegistry::resolve`](crate::action::ActionRegistry::resolve));
    /// every built-in is dispatched here. A namespaced (plugin) id that is
    /// registered goes to the plugin host (`docs/specs/plugins.md` 9.1),
    /// which activates the plugin if needed; the call's own outcome arrives
    /// later (a failure is a banner).
    pub fn perform(&mut self, host: &mut dyn Host, action: &ActionRef) -> Result<(), ActionError> {
        let arg = self.registry.resolve(action)?;
        // Tab cycling over view tabs, and what runs while one is shown
        // (`views`).
        if let Some(r) = self.view_perform(host, action, &arg) {
            return r;
        }
        if let Some(a) = action.builtin_phase2() {
            self.action(host, a);
            return Ok(());
        }
        // A plain window gives its programs to the session daemon
        // (`promote`): detaching closes the window afterwards, promoting
        // keeps it as a session window. Run again, either one stops a
        // transfer that is not final yet.
        match action.id() {
            "session_detach" if !self.is_session() => {
                let name = self.proposed_session_name();
                return self.handover_start_named(host, super::promote::Then::Close, Some(name));
            }
            "session_promote" => {
                let name = (!self.is_session()).then(|| self.proposed_session_name());
                return self.handover_start_named(host, super::promote::Then::Keep, name);
            }
            // Every window closes, with one question at most (`close`).
            "quit" => {
                self.quit(host);
                return Ok(());
            }
            "rename_window" if !self.handover_busy() => {
                // A session window renames its session, which is the
                // owner's or an admin device's to do.
                if self.session.as_ref().is_some_and(|s| !s.may_manage()) {
                    return Err(ActionError::Unavailable(super::session::NOT_ADMIN));
                }
                self.open_window_name_prompt(host);
                return Ok(());
            }
            _ => {}
        }
        if self.handover_busy() && action.id() != "close_window" {
            return Err(ActionError::Unavailable(
                "this window is being moved to a session",
            ));
        }
        // Closing a tab or a pane asks and acts the same way in a plain
        // window and a session window (`close`).
        match action.id() {
            "close_tab" => {
                let id = self.active_tab();
                self.request_close(host, CloseTarget::Tab(id));
                return Ok(());
            }
            "close_pane" => {
                let id = self.focused_pane();
                self.request_close(host, CloseTarget::Pane(id));
                return Ok(());
            }
            _ => {}
        }
        // Moving panes and tabs (`moves`): the same in a plain window and a
        // session window, which sends what it applies to its daemon.
        if let Some(r) = self.move_perform(host, action.id(), &arg) {
            return r;
        }
        // A session window sends layout actions to its daemon
        // (remote-sessions 5.6, 10.1).
        if let Some(r) = self.session_perform(host, action.id(), &arg) {
            return r;
        }
        let now = Instant::now();
        match (action.id(), arg) {
            (_, ActionArg::Plugin(_)) => return self.run_plugin_action(action),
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
                if self.model.len() > 1 {
                    self.request_close(host, CloseTarget::OtherTabs(id));
                }
            }
            ("move_tab_to_new_window", _) => self.move_tab_out(host)?,
            ("next_tab" | "previous_tab", _) => {
                let n = self.model.len();
                let active = self.model.active();
                let i = if action.id() == "next_tab" {
                    (active + 1) % n
                } else {
                    (active + n - 1) % n
                };
                self.select_tab(host, i);
            }
            ("goto_tab", ActionArg::Tab(t)) => {
                let n = self.model.len();
                let i = match t {
                    TabIndex::Last => n - 1,
                    TabIndex::Nth(k) => usize::from(k - 1).min(n - 1),
                };
                self.select_tab(host, i);
            }
            ("move_tab_left" | "move_tab_right", _) => {
                let i = self.model.active();
                let j = if action.id() == "move_tab_left" {
                    i.checked_sub(1)
                } else {
                    (i + 1 < self.model.len()).then_some(i + 1)
                };
                if let Some(j) = j {
                    let tab = wt(self.active_tab());
                    let index = u16::try_from(j).unwrap_or(u16::MAX);
                    let _ = self.apply_intent(&Intent::MoveTab { tab, index }, now);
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
                // The neighbour is found in pixels (the window's layout),
                // then focused by id (`model`).
                let bounds = self.content_bounds();
                let params = self.layout_params();
                let mut tree = self.model.active_tab().tree().clone();
                let before = tree.focused();
                let layout = tree.layout_all(bounds, &params);
                if let Some(after) = tree.focus_direction(dir, &layout) {
                    let _ = self.apply_intent(&Intent::FocusPane { pane: wp(after) }, now);
                    self.focus_changed(host, before, after);
                }
            }
            ("next_pane" | "previous_pane", _) => {
                let before = self.focused_pane();
                let forward = action.id() == "next_pane";
                let _ = self.apply_intent(&Intent::CyclePane { forward }, now);
                let after = self.focused_pane();
                if after != before {
                    self.focus_changed(host, before, after);
                }
            }
            ("resize_pane", ActionArg::Direction(dir)) => {
                // One cell of the window's font, in pixels (`model`).
                let _ = self.apply_intent_in(&Intent::ResizePane { dir: wdir(dir) }, now);
                host.request_redraw();
            }
            ("toggle_zoom", _) => {
                let tab = wt(self.active_tab());
                let _ = self.apply_intent(&Intent::ToggleZoom { tab }, now);
                self.chrome_update(host);
            }
            ("equalize_panes", _) => {
                let tab = wt(self.active_tab());
                let _ = self.apply_intent(&Intent::Equalize { tab }, now);
                host.request_redraw();
            }
            ("new_window", ActionArg::Profile(p)) => {
                host.request_new_window(WindowRequest {
                    // A persistent profile's window is a session window
                    // (remote-sessions 10.2), and so is every new window
                    // while new windows are kept running.
                    session: crate::instance::window_birth(
                        &self.config,
                        &crate::instance::Birth::NewWindow {
                            profile: p.as_deref(),
                        },
                    ),
                    profile: p,
                    working_directory: self
                        .inherited_cwd(self.config.tabs.working_directory, false),
                    ..WindowRequest::default()
                });
            }
            ("close_window", _) => self.close_window_action(host),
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
                self.jump_to_prompt(id, action.id() == "scroll_to_previous_prompt")
                    .map_err(|e| self.needs_integration(id, e))?;
                host.request_redraw();
            }
            ("select_command_output" | "copy_command_output", _) => {
                let id = self.focused_pane();
                self.select_command_output(id)
                    .map_err(|e| self.needs_integration(id, e))?;
                if action.id() == "copy_command_output"
                    && let Some(text) = self.selection_text_of(id)
                {
                    let said = super::toast::copied(&text);
                    host.set_clipboard(crate::ClipboardKind::Clipboard, text);
                    self.show_toast(host, said, now);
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
            ("reload_config", _) => {
                // What an earlier reload said no longer holds.
                self.clear_toast();
                if self.reload_now(host)? {
                    self.show_toast(host, super::toast::CONFIG_RELOADED.to_owned(), now);
                }
            }
            ("set_theme", ActionArg::Theme(name)) => self.set_theme(host, &name)?,
            // A shell with a theme chooser opens it; the others get the
            // themes palette.
            ("choose_theme", _) => {
                if !host.open_theme_chooser() {
                    self.open_palette(host, crate::palette::PaletteMode::Themes);
                }
            }
            ("opacity_up", _) => self.step_opacity(host, true, now)?,
            ("opacity_down", _) => self.step_opacity(host, false, now)?,
            ("import_theme", _) => {
                let token = ClipboardToken(self.next_token);
                self.next_token += 1;
                host.pick_file(token, FilePurpose::ImportTheme);
            }
            ("install_terminfo", _) => self.install_terminfo(host),
            ("show_about", _) => host.show_about(),
            ("restore_windows", _) => {
                if !self.process.restore_available() {
                    return Err(ActionError::Unavailable(
                        crate::window_restore::NOTHING_TO_RESTORE,
                    ));
                }
                host.restore_windows();
            }
            (
                name @ ("pair_device" | "pair_host" | "manage_devices" | "manage_services"
                | "manage_sync"),
                _,
            ) => {
                use crate::pairing_ui::{PageKind, open_page};
                let kind = match name {
                    "pair_device" => PageKind::PairDevice,
                    "pair_host" => PageKind::PairHost,
                    "manage_devices" => PageKind::Devices,
                    "manage_services" => PageKind::Services,
                    _ => PageKind::Sync,
                };
                // A session window's SSH alias names its host; `None` is the
                // local daemon. Without an installed opener (the launcher's
                // own process) nothing opens.
                let _ = open_page(kind, self.session_info().and_then(|i| i.alias));
            }
            ("park_pane", _) => {
                self.park_focused(host)?;
            }
            ("restore_parked" | "restore_parked_split", ActionArg::Parked(sel)) => {
                self.restore_parked(host, sel, RestoreTarget::Beside)?;
            }
            ("restore_parked_here", ActionArg::Parked(sel)) => {
                self.restore_parked(host, sel, RestoreTarget::Here)?;
            }
            ("restore_parked_tab", ActionArg::Parked(sel)) => {
                self.restore_parked(host, sel, RestoreTarget::Tab)?;
            }
            ("dismiss_parked", ActionArg::Parked(sel)) => self.dismiss_parked(host, sel)?,
            ("toggle_tray", _) => self.toggle_tray(host),
            ("job_foreground" | "job_background", ActionArg::Job(n)) => {
                self.job_action(host, n, action.id() == "job_background")?;
            }
            ("session_end_idle", _) => self.end_idle_sessions_action(host),
            ("open_overview", _) => self.toggle_overview(host),
            ("session_end_all", _) => self.end_all_sessions(host),
            ("detach_pane", _) => {
                let id = self.focused_pane();
                self.detach_part(host, CloseTarget::Pane(id))?;
            }
            ("detach_tab", _) => {
                let id = self.active_tab();
                self.detach_part(host, CloseTarget::Tab(id))?;
            }
            ("open_help", ActionArg::HelpPage(page)) => {
                if !host.open_help(page.as_deref()) {
                    self.show_warning(host, NO_HELP_WINDOW.into());
                }
            }
            ("send_right_click", _) => self.send_kept_right_click()?,
            ("session_kill" | "session_follow", _) => {
                return Err(ActionError::Unavailable("this window shows no session"));
            }
            (id, _) => return Err(ActionError::Unknown(id.to_owned())),
        }
        Ok(())
    }

    /// A prompt action found no mark: in a pane without our integration
    /// (an unknown shell, integration off, a failed injection) the reason
    /// is that it needs shell integration (spec 7.1); a program that sends
    /// OSC 133 itself still works.
    fn needs_integration(&self, id: PaneId, e: ActionError) -> ActionError {
        match self.panes.get(&id) {
            Some(st) if !st.integrated => ActionError::Unavailable("needs shell integration"),
            _ => e,
        }
    }

    /// Scrolls the pane so the previous (older) or next OSC 133 prompt
    /// above or below the view's top row is at the top.
    pub(super) fn jump_to_prompt(&mut self, id: PaneId, previous: bool) -> Result<(), ActionError> {
        use crabitty_vt_core::grid::{PromptKind, RowId};
        let st = self.pane_state_mut(id).expect("pane");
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
    pub(super) fn select_command_output(&mut self, id: PaneId) -> Result<(), ActionError> {
        use crabitty_vt_core::grid::{PromptKind, RowId};
        let st = self.pane_state_mut(id).expect("pane");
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
        if self.overview_menu_chosen(host, action) {
            return;
        }
        if let Err(e) = self.perform(host, action)
            && !matches!(e, ActionError::NotImplemented)
        {
            self.show_banner(e.to_string(), BannerKind::Warning);
            host.request_redraw();
        }
    }

    /// The user answered a [`Host::confirm`] question.
    pub fn answer_prompt(&mut self, host: &mut dyn Host, id: PromptId, yes: bool) {
        if self.overview_prompt_answered(host, id, yes) || self.move_prompt_answered(host, id, yes)
        {
            return;
        }
        match self.closes.remove(&id) {
            Some(Pending::Close(target)) if yes => self.close_now(host, target),
            Some(Pending::Link(target)) => self.answer_link(host, &target, yes),
            Some(Pending::PluginConfirm { plugin, prompt }) => {
                self.answer_plugin_confirm(&plugin, prompt, yes);
            }
            Some(Pending::PluginPaste { pane, text }) if yes => {
                self.plugin_write(host, pane, &text, true);
            }
            Some(Pending::KillSession) if yes => self.kill_session(),
            Some(Pending::EndIdle {
                host: alias,
                sessions,
            }) if yes => {
                self.end_idle(alias, sessions);
            }
            Some(Pending::DisconnectProgram(control)) if yes => {
                self.disconnect_program(host, control);
            }
            Some(Pending::PairAgain) if yes => {
                if !crate::pairing_ui::open_page(crate::pairing_ui::PageKind::PairHost, None) {
                    self.show_banner(
                        "Pairing is not available in this build".into(),
                        super::BannerKind::Warning,
                    );
                    host.request_redraw();
                }
            }
            Some(Pending::Askpass(id)) => {
                crate::instance::askpass_answer(id, yes.then(String::new));
            }
            // A yes/no question of closing (`close`): what Close all could
            // not end.
            Some(Pending::CloseWindow) => self.close_confirm_answered(host, id, yes),
            Some(
                p @ (Pending::SessionIntent(_)
                | Pending::SessionConfirm(_)
                | Pending::SessionClipboard { .. }),
            ) => self.answer_session(p, yes),
            _ => {}
        }
    }

    /// The user clicked a desktop notification about `pane`: select its
    /// tab and focus it (spec section 11.4). The shell raises the window.
    pub fn notification_activated(&mut self, host: &mut dyn Host, pane: PaneId) {
        if self.parked_activated(host, pane) {
            return;
        }
        let Some(i) = self.tab_index_of_pane(pane) else {
            return;
        };
        self.select_tab(host, i);
        let before = self.focused_pane();
        if before != pane
            && self.model.active_tab().tree().contains(pane)
            && self
                .apply_intent(&Intent::FocusPane { pane: wp(pane) }, Instant::now())
                .is_ok()
        {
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
    /// `false` when a question is open or the window's programs are on
    /// their way to a session (the window then closes through
    /// [`Host::close`] if the user agrees, or when they have arrived).
    /// What happens to the programs is `sessions.on_close` (`close`).
    pub fn close_requested(&mut self, host: &mut dyn Host) -> bool {
        self.close_window(host)
    }

    /// Names a tab (`None` returns to the focused pane's title).
    pub fn rename_tab(&mut self, host: &mut dyn Host, tab: TabId, name: Option<String>) {
        if self.model.tab(tab).is_some() {
            let name = name.map(|n| super::strip_controls(&n));
            let rename = Intent::RenameTab { tab: wt(tab), name };
            let _ = self.apply_intent(&rename, Instant::now());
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
        let (profile, config) = self.profile_config(request.profile.as_deref())?;
        let size = self.new_tab_size();
        let req = PaneRequest {
            profile,
            config,
            command: request.command.clone(),
            working_directory: request.working_directory.clone(),
            size,
            notes: Vec::new(),
            restored_text: Vec::new(),
            remote: request.remote.clone(),
        };
        self.open_tab(host, req)
    }

    // ------------------------------------------------------------ tabs

    /// A pane's state, in the layout's panes or a view tab's (`views`).
    pub(super) fn pane_state(&self, id: PaneId) -> Option<&PaneState> {
        self.panes.get(&id).or_else(|| self.views.state(id))
    }

    /// [`pane_state`](Self::pane_state), mutable.
    pub(super) fn pane_state_mut(&mut self, id: PaneId) -> Option<&mut PaneState> {
        if self.panes.contains_key(&id) {
            self.panes.get_mut(&id)
        } else {
            self.views.state_mut(id)
        }
    }

    pub(super) fn select_tab_id(&mut self, host: &mut dyn Host, id: TabId) {
        if self.select_view_tab(host, id) {
            return;
        }
        if let Some(i) = self.model.index_of(id) {
            self.select_tab(host, i);
        }
    }

    /// Selects tab `i`: focus reports move, the old tab starts its
    /// activity grace, the new one's markers clear.
    pub(super) fn select_tab(&mut self, host: &mut dyn Host, i: usize) {
        if self.leave_view_tab(host) && i == self.model.active() {
            return;
        }
        if i >= self.model.len() || i == self.model.active() {
            return;
        }
        let now = Instant::now();
        let old = self.focused_pane();
        let old_tab = self.active_tab();
        let tab = wt(self.model.tabs()[i].id());
        if self.apply_intent(&Intent::GotoTab { tab }, now).is_ok() {
            self.tab_shown(host, old, old_tab, now);
        }
    }

    /// The model selected another tab (and cleared its markers): the old
    /// tab starts its activity grace, focus reports move from `old` to the
    /// new tab's focused pane.
    pub(super) fn tab_shown(
        &mut self,
        host: &mut dyn Host,
        old: PaneId,
        old_tab: TabId,
        now: Instant,
    ) {
        self.views.hide();
        self.model.set_hidden(old_tab, Some(now));
        let tab = self.active_tab();
        self.model.set_hidden(tab, None);
        let new = self.focused_pane();
        if self.focused {
            self.send_focus(old, false);
            self.send_focus(new, true);
        }
        self.mouse.selecting = None;
        self.ime_area = None;
        self.chrome_update(host);
    }

    /// The profile in force and the configuration for a new pane of
    /// `profile` (`None`: `default_profile`, else `[shell]`): user and
    /// detected profiles ([`profile::pane_config`](crate::profile::pane_config)),
    /// a user profile's theme resolved into colours (spec 8, 9.2). The
    /// profile's appearance applies to that pane only.
    pub(super) fn profile_config(
        &self,
        profile: Option<&str>,
    ) -> Result<(Option<String>, Config), ActionError> {
        let sources = self.process.config().sources();
        crate::profile::pane_config(
            &self.config,
            profile,
            &self.process.detected(),
            sources.as_ref(),
        )
        .map_err(|e| ActionError::BadArgument(e.to_string()))
    }

    /// The size a new tab's pane gets (the content area once the strip
    /// shows for one more tab).
    pub(super) fn new_tab_size(&self) -> WinSize {
        let g = self.renderer.geometry();
        let rect = self
            .bands_with(
                self.strip_height_for(self.model.len() + 1),
                self.tray_height_now(),
            )
            .content(g.surface.width, g.surface.height);
        let grid = self.geometry_in(rect);
        WinSize {
            cols: grid.grid.cols,
            rows: grid.grid.rows,
            pixel_width: grid.grid.cols.saturating_mul(grid.cell_width),
            pixel_height: grid.grid.rows.saturating_mul(grid.cell_height),
        }
    }

    /// The working directory for a new tab or split (spec section 3.6):
    /// `inherit` takes the focused pane's OSC 7 directory when
    /// [`integration::validated_cwd`](crate::integration::validated_cwd)
    /// accepts it (local host, absolute, no `..`, an existing directory),
    /// else (Linux) its program's own directory, else as `profile`; `home`
    /// the home directory; `profile` lets the profile's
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
                let ours = local_host_name().unwrap_or_default();
                st.cwd
                    .as_ref()
                    .and_then(|wd| crate::integration::validated_cwd(wd, &ours))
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
        let (profile, config) = self.profile_config(profile.as_deref())?;
        // A tab of a persistent profile opens in a new session window: local
        // and session tabs do not mix (remote-sessions 5.1, 10.2). While
        // new windows are kept running a new tab is still a tab of this
        // window.
        if let Some(session) = crate::instance::window_birth(
            &self.config,
            &crate::instance::Birth::NewTabFromPlain {
                profile: profile.as_deref(),
            },
        ) {
            host.request_window(WindowRequest {
                profile,
                session: Some(session),
                ..WindowRequest::default()
            });
            return Ok(());
        }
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
            notes: Vec::new(),
            restored_text: Vec::new(),
            remote: None,
        };
        self.open_tab(host, req).map(|_| ())
    }

    pub(super) fn open_tab(
        &mut self,
        host: &mut dyn Host,
        req: PaneRequest,
    ) -> Result<TabId, ActionError> {
        if self.is_session() {
            // The daemon starts the pane (remote-sessions 5.6): nothing is
            // spawned here. A connection (a plugin's, or a profile it
            // contributed with ssh facts) goes as one.
            let launch = session_launch_of(&req);
            let remote = req.remote.clone().or_else(|| self.contributed_remote(&req));
            match remote.as_deref() {
                Some(r) => self.session_open_remote(Intent::NewTab(launch), r, Instant::now()),
                None => self.session_intent(Intent::NewTab(launch), Instant::now()),
            };
            return Ok(self.active_tab());
        }
        let pane = match self.spawn(&req) {
            Ok(p) => p,
            Err(e) => {
                self.show_banner(format!("Cannot open a tab: {e}"), BannerKind::Warning);
                host.request_redraw();
                return Ok(self.active_tab());
            }
        };
        let now = Instant::now();
        let old = self.focused_pane();
        let old_tab = self.active_tab();
        // The model places and selects the tab (`tabs.new_tab_position`).
        let id = match self.apply_intent(&Intent::NewTab(no_launch()), now) {
            Ok(fx) => spawned(&fx),
            Err(e) => {
                pane.terminate();
                let e = intent_text(&e);
                self.show_banner(format!("Cannot open a tab: {e}"), BannerKind::Warning);
                host.request_redraw();
                return Ok(self.active_tab());
            }
        };
        let Some(id) = id else {
            return Ok(self.active_tab());
        };
        self.insert_pane(id, pane, &req);
        let tab_id = self.active_tab();
        self.tab_shown(host, old, old_tab, now);
        Ok(tab_id)
    }

    pub(super) fn insert_pane(&mut self, id: PaneId, pane: Pane, req: &PaneRequest) {
        self.place_pane(id, pane, req);
        self.record_window();
    }

    /// [`insert_pane`](Self::insert_pane) without the report to the
    /// window registry (several panes are placed, then one report).
    pub(super) fn place_pane(&mut self, id: PaneId, pane: Pane, req: &PaneRequest) {
        let launch = pane.launch().clone();
        self.report_launch(&launch);
        let mut st = PaneState::new(pane);
        st.profile = req.profile.clone();
        st.profile_title = self.profile_title_of(req.profile.as_deref());
        st.wsl = is_wsl(req.profile.as_deref(), &req.config);
        // What the spawner says it ran; else what was asked for.
        if st.program.is_empty() {
            let program = req
                .command
                .first()
                .cloned()
                .or_else(|| req.config.shell.program.clone().map(Into::into))
                .unwrap_or_default();
            st.program = crate::PaneLaunch::program_name(&program);
        }
        self.panes.insert(id, st);
        self.model.set_profile(id, req.profile.clone());
        // A connection this window started: its fact goes to the plugin
        // host (`events`).
        self.ssh_pane_placed(id);
    }

    /// Starts a pane: the spawner when one is set, else a local PTY with
    /// the profile's command and shell integration
    /// ([`instance::spawn_request`](crate::instance::spawn_request)).
    pub(super) fn spawn(&mut self, req: &PaneRequest) -> Result<Pane, CoreError> {
        // A profile a plugin contributed with ssh facts opens as that
        // connection (plugin API 1.6). A connection's marks are lowered by
        // the person's own configuration only, never by the profile's.
        let connection = req
            .remote
            .clone()
            .or_else(|| self.contributed_remote(req))
            .map(|r| PaneRequest {
                remote: Some(Box::new(crate::env::effective_remote(&self.config, &r))),
                ..req.clone()
            });
        let req = connection.as_ref().unwrap_or(req);
        if let Some(f) = self.spawner.as_mut() {
            return f(req);
        }
        // A pane of an ordinary window carries the window's name; a
        // session's never does (the daemon starts those).
        let window = (!self.is_session()).then(|| self.window_name().to_owned());
        crate::instance::spawn_request_in(
            req,
            &self.injected,
            self.pane().waker().clone(),
            window.as_deref(),
        )
    }

    // ---------------------------------------------------------- splits

    fn split(
        &mut self,
        host: &mut dyn Host,
        axis: Axis,
        profile: Option<String>,
    ) -> Result<(), ActionError> {
        self.split_with(host, axis, profile, Vec::new(), None, None)
            .map(|_| ())
    }

    /// Splits the focused pane, running `command` (an argument vector,
    /// never a shell line; empty runs the profile's shell) in `cwd` when
    /// given, or the connection `remote` (a plugin's, plugin API 1.6).
    /// Returns the new pane, or `None` when it did not open (the banner
    /// says why).
    pub(super) fn split_with(
        &mut self,
        host: &mut dyn Host,
        axis: Axis,
        profile: Option<String>,
        command: Vec<std::ffi::OsString>,
        cwd: Option<PathBuf>,
        remote: Option<Box<crate::remote_launch::RemoteLaunch>>,
    ) -> Result<Option<PaneId>, ActionError> {
        let (profile, config) = self.profile_config(profile.as_deref())?;
        if self.is_session() {
            // The daemon starts the pane (remote-sessions 5.6).
            let mut req = PaneRequest {
                working_directory: cwd,
                profile,
                config,
                command,
                size: self.new_tab_size(),
                notes: Vec::new(),
                restored_text: Vec::new(),
                remote,
            };
            if req.remote.is_none() {
                req.remote = self.contributed_remote(&req);
            }
            let split = Intent::Split {
                pane: wp(self.focused_pane()),
                axis: wire_axis(axis),
                launch: session_launch_of(&req),
            };
            match req.remote.as_deref() {
                Some(r) => self.session_open_remote(split, r, Instant::now()),
                None => self.session_intent(split, Instant::now()),
            };
            return Ok(None);
        }
        let bounds = self.content_bounds();
        let params = self.layout_params();
        let at = self.focused_pane();
        // The minimum size is the window's, in pixels: probed on a copy of
        // the tree before the model splits (`model`).
        let new = PaneId::next();
        let mut probe = self.model.active_tab().tree().clone();
        match probe.split(at, axis, new, bounds, &params) {
            Ok(()) => {}
            Err(LayoutError::TooSmall) => {
                self.show_banner(LayoutError::TooSmall.to_string(), BannerKind::Warning);
                host.request_redraw();
                return Ok(None);
            }
            Err(_) => return Err(ActionError::Unavailable("the focused pane cannot split")),
        }
        let rect = probe.layout(bounds, &params).rect_of(new).unwrap_or(bounds);
        let g = self.geometry_in(rect);
        let wsl = is_wsl(profile.as_deref(), &config);
        let req = PaneRequest {
            working_directory: cwd
                .or_else(|| self.inherited_cwd(self.config.splits.working_directory, wsl)),
            profile,
            config,
            command,
            size: WinSize {
                cols: g.grid.cols,
                rows: g.grid.rows,
                pixel_width: g.grid.cols.saturating_mul(g.cell_width),
                pixel_height: g.grid.rows.saturating_mul(g.cell_height),
            },
            notes: Vec::new(),
            restored_text: Vec::new(),
            remote,
        };
        let pane = match self.spawn(&req) {
            Ok(p) => p,
            Err(e) => {
                self.show_banner(format!("Cannot split: {e}"), BannerKind::Warning);
                host.request_redraw();
                return Ok(None);
            }
        };
        let split = Intent::Split {
            pane: wp(at),
            axis: wire_axis(axis),
            launch: no_launch(),
        };
        let new = match self.apply_intent(&split, Instant::now()) {
            Ok(fx) => spawned(&fx),
            Err(e) => {
                pane.terminate();
                let e = intent_text(&e);
                self.show_banner(format!("Cannot split: {e}"), BannerKind::Warning);
                host.request_redraw();
                return Ok(None);
            }
        };
        let Some(new) = new else {
            return Ok(None);
        };
        self.insert_pane(new, pane, &req);
        self.focus_changed(host, at, new);
        Ok(Some(new))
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
        // Motion reports are made once per cell of one pane: the next one
        // goes to another pane.
        self.mouse.last_cell = None;
        self.ime_area = None;
        self.reset_blink(host);
        self.chrome_update(host);
    }

    /// Focuses a pane of the selected tab (parking, the overview).
    pub(super) fn focus_pane(&mut self, host: &mut dyn Host, id: PaneId) {
        let before = self.focused_pane();
        if self.model.active_tab().tree().contains(id) {
            let _ = self.apply_intent(&Intent::FocusPane { pane: wp(id) }, Instant::now());
            self.focus_changed(host, before, id);
        }
    }

    /// The pointer focuses `id` of the selected tab: a press in it, or the
    /// pointer moving into it (`splits.focus_follows_mouse`). A following
    /// session window asks the session daemon once per pane and changes
    /// nothing until the document arrives (`session_layout_arrived` does
    /// what a focus change does then); a plain window, an independent view
    /// and a read-only one focus at once.
    pub(super) fn pointer_focus(&mut self, host: &mut dyn Host, id: PaneId) {
        if !self.model.active_tab().tree().contains(id) {
            return;
        }
        let now = Instant::now();
        let tab = self.active_tab();
        if self.follows_session() {
            if self.mouse.hover.pending.is_some_and(|p| p.pane == id) {
                return;
            }
            if self.mouse.hover.pending.is_none() && self.focused_pane() == id {
                self.mouse.hover.known = Some((tab, id));
                return;
            }
            if self.session_pointer_intent(id, now) {
                self.mouse.hover.overtaken = self.mouse.hover.pending.map(|p| p.pane);
                self.mouse.hover.pending = Some(super::input::PendingFocus::new(id, now));
                self.mouse.hover.known = Some((tab, id));
            }
            return;
        }
        let before = self.focused_pane();
        let _ = self.apply_intent(&Intent::FocusPane { pane: wp(id) }, now);
        let after = self.focused_pane();
        self.mouse.hover.known = Some((self.active_tab(), after));
        self.focus_changed(host, before, after);
    }

    // --------------------------------------------------------- closing

    /// Whether closing `target` closes the window (its parked tasks end
    /// too; background-tasks spec 6).
    pub(super) fn closes_window(&self, target: CloseTarget) -> bool {
        match target {
            CloseTarget::Window => true,
            CloseTarget::Tab(_) => self.model.len() == 1,
            CloseTarget::Pane(p) => {
                let first = self.model.tabs()[0].tree();
                self.model.len() == 1
                    && first.contains(p)
                    && first.is_single()
                    && self.model.tray().is_empty()
            }
            CloseTarget::OtherTabs(_) | CloseTarget::Parked(_) => false,
        }
    }

    pub(super) fn panes_of(&self, target: CloseTarget) -> Vec<PaneId> {
        if self.closes_window(target) {
            let mut all = self.pane_ids();
            all.extend(self.tray.panes());
            return all;
        }
        match target {
            CloseTarget::Pane(p) | CloseTarget::Parked(p) => vec![p],
            CloseTarget::Tab(t) => self.tab_panes(t),
            CloseTarget::OtherTabs(keep) => self
                .model
                .tabs()
                .iter()
                .filter(|t| t.id() != keep)
                .flat_map(|t| t.tree().panes())
                .collect(),
            CloseTarget::Window => self.pane_ids(),
        }
    }

    /// `tabs.confirm_close` (spec section 3.5).
    pub(super) fn needs_confirmation(&self, target: CloseTarget) -> bool {
        match self.config.tabs.confirm_close {
            ConfirmClose::Never => false,
            ConfirmClose::Always => true,
            ConfirmClose::Running => self.panes_of(target).iter().any(|p| {
                self.panes.get(p).is_some_and(|s| {
                    s.exited.is_none()
                        && (s.pane.program_running() == Some(true)
                            || self.tray.get(*p).is_some_and(|t| t.state.is_running()))
                })
            }),
        }
    }

    /// Closes `target`, asking first when something runs in it
    /// (`tabs.confirm_close`). The whole window, and a tab or a pane whose
    /// closing closes the window, go through the window's own question
    /// (`close`); a tab or a pane in which something runs is asked about
    /// with Detach and Close.
    pub(super) fn request_close(&mut self, host: &mut dyn Host, target: CloseTarget) {
        if let CloseTarget::Tab(t) = target
            && self.close_view_tab(host, t)
        {
            return;
        }
        if target == CloseTarget::Window || self.closes_window(target) {
            self.close_window_action(host);
            return;
        }
        if matches!(target, CloseTarget::Tab(_) | CloseTarget::Pane(_))
            && self.ask_close_part(host, target)
        {
            return;
        }
        if self.session_close(host, target) {
            return;
        }
        if self.needs_confirmation(target) {
            self.ask_close(host, target);
        } else {
            self.close_now(host, target);
        }
    }

    pub(super) fn ask_close(&mut self, host: &mut dyn Host, target: CloseTarget) {
        let id = PromptId(self.next_token);
        self.next_token += 1;
        let request = self.close_question(target);
        // A shell without a prompt answers `false`: treated as "no".
        if host.confirm(id, &request) {
            self.closes.insert(id, Pending::Close(target));
        }
    }

    /// The yes/no question before `target` closes and its programs end.
    pub(super) fn close_question(&self, target: CloseTarget) -> ConfirmRequest {
        let what = match target {
            CloseTarget::Pane(_) => "pane",
            CloseTarget::Tab(_) => "tab",
            CloseTarget::OtherTabs(_) => "the other tabs",
            CloseTarget::Window => "window",
            CloseTarget::Parked(_) => "parked task",
        };
        let (question, place) = match target {
            CloseTarget::OtherTabs(_) => (format!("Close {what}?"), what.to_owned()),
            _ => (format!("Close this {what}?"), format!("this {what}")),
        };
        // Running parked tasks are named when the window goes (spec 6).
        let parked = self
            .closes_window(target)
            .then(|| self.parked_confirm_text())
            .flatten();
        let visible_running = self
            .panes_of(target)
            .iter()
            .filter(|p| !self.tray.contains(**p))
            .any(|p| {
                self.panes
                    .get(p)
                    .is_some_and(|s| s.exited.is_none() && s.pane.program_running() == Some(true))
            });
        let detail = match parked {
            Some(p) if visible_running => format!("A program is still running in {place}. {p}"),
            Some(p) => p,
            None => format!("A program is still running in {place}. Closing it ends the program."),
        };
        ConfirmRequest {
            title: question,
            detail,
            accept: "Close".into(),
            destructive: true,
        }
    }

    pub(super) fn close_now(&mut self, host: &mut dyn Host, target: CloseTarget) {
        // While the window's panes are being moved to a session only the
        // whole window can close; the banner says what is going on.
        if self.handover_busy() && !matches!(target, CloseTarget::Window) {
            return;
        }
        match target {
            CloseTarget::Pane(p) => self.remove_pane(host, p, None),
            CloseTarget::Tab(t) => self.remove_tab(host, t, None),
            CloseTarget::OtherTabs(keep) => {
                let others: Vec<TabId> = self
                    .model
                    .tabs()
                    .iter()
                    .map(|t| t.id())
                    .filter(|t| *t != keep)
                    .collect();
                for t in others {
                    self.remove_tab(host, t, None);
                }
            }
            CloseTarget::Window => {
                self.handover_before_close();
                for st in self.panes.values() {
                    st.pane.terminate();
                }
                host.close(None);
            }
            CloseTarget::Parked(p) => self.dismiss_now(host, p),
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
    pub(super) fn remove_pane(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        status: Option<Option<ExitStatus>>,
    ) {
        let Some(i) = self.tab_index_of_pane(id) else {
            return;
        };
        if self.model.tabs()[i].tree().is_single() {
            // The window's last pane with tasks parked: the most recent
            // takes its place (background-tasks spec 6).
            if self.model.len() == 1 && self.restore_instead_of_closing(host, id) {
                return;
            }
            let t = self.model.tabs()[i].id();
            self.remove_tab(host, t, status);
            return;
        }
        let before = self.model.tabs()[i].tree().focused();
        let close = Intent::ClosePane {
            pane: wp(id),
            confirmed: true,
        };
        if self.apply_intent(&close, Instant::now()).is_err() {
            return;
        }
        if let Some(st) = self.panes.remove(&id) {
            st.pane.terminate();
        }
        self.forget_pane(id);
        if self.mouse.selecting == Some(id) {
            self.mouse.selecting = None;
        }
        let after = self.model.tabs()[i].tree().focused();
        if i == self.model.active() && self.focused && before != after {
            self.send_focus(after, true);
        }
        self.chrome_update(host);
    }

    pub(super) fn remove_tab(
        &mut self,
        host: &mut dyn Host,
        tab: TabId,
        status: Option<Option<ExitStatus>>,
    ) {
        let Some(i) = self.model.index_of(tab) else {
            return;
        };
        if self.model.len() == 1 {
            // The last tab: the window closes (Phase 2: `Host::close` with
            // the program's status). The pane stays until the shell drops
            // the window.
            self.handover_before_close();
            for st in self.panes.values() {
                st.pane.terminate();
            }
            host.close(status.flatten());
            return;
        }
        let was_active = i == self.model.active();
        let close = Intent::CloseTab {
            tab: wt(tab),
            confirmed: true,
        };
        // The tab to the right takes its place, else the new last; its
        // markers clear (`model`).
        let Ok(fx) = self.apply_intent(&close, Instant::now()) else {
            return;
        };
        for p in ended(&fx) {
            if let Some(st) = self.panes.remove(&p) {
                st.pane.terminate();
            }
            self.forget_pane(p);
        }
        self.mouse.selecting = None;
        if was_active {
            let t = self.active_tab();
            self.model.set_hidden(t, None);
            let p = self.focused_pane();
            if self.focused {
                self.send_focus(p, true);
            }
        }
        self.chrome_update(host);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
