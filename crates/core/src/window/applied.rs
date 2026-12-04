//! A window of a layout file, and a window as a layout file describes it
//! ([`crate::instance::layouts`]).
//!
//! The shell builds a window around one pane that runs nothing and calls
//! [`TerminalWindow::apply_layout`] with the window's plan. The plan comes
//! from a file that passed its admission (path, hash, trust, limits), and
//! it is the only thing here that can give a pane a program to run: the
//! rebuilding it shares with a restored window takes a program only as
//! the type that admission makes.
//!
//! The other way, [`TerminalWindow::open_window`] says what the window
//! shows for a layout file to be written from it. The command a pane was
//! started with and what its shell runs are read only when the commands
//! were asked for; in a session window they come from the service (what
//! the window asked it to start, and the process it names for a pane).

use std::collections::HashSet;
use std::path::Path;

use crabitty_config::layout::quoted;
use crabitty_session_proto::ids as wire;
use crabitty_session_proto::layout::PaneFacts;

use super::TerminalWindow;
use super::actions::local_host_name;
use super::restored::{FreshIds, Rebuild, RebuildPane};
use crate::Host;
use crate::instance::layouts::{OpenKind, OpenPane, OpenWindow, Opening, PanePlan, WindowPlan};
use crate::instance::working_directory_is_acceptable;
use crate::layout::PaneId;
use crate::session_layout::{IdentityIds, SessionLayout};
use crate::window_registry::WindowState;
use crate::window_restore::{MAX_PANES, PaneStart};

/// Said in a pane whose program was not started.
pub(super) const NOTE_NOT_STARTED: &str = "The program of this pane was not started.";

/// What the layout document is given for a pane: its id only.
fn blank_facts(pane: PaneId) -> PaneFacts {
    PaneFacts {
        pane: wire::PaneId(pane.0),
        instance: wire::Instance(1),
        profile: None,
        program: String::new(),
        integrated: false,
        exited: None,
        command_since_ms: None,
        program_running: None,
        monitor_activity: false,
        monitor_silence_s: 0,
    }
}

/// At most this much of a name in a pane's line.
fn clipped(text: &str) -> String {
    text.chars().take(200).collect()
}

/// What one pane of a plan starts with, asked again now: the folder and
/// the profile were there when the file was admitted, and a window opens
/// some time after that. A pane whose folder or profile is gone starts
/// its default program and says so; its own program is not started in a
/// place the file did not name.
fn pane_start<'a>(
    plan: &'a PanePlan,
    profile_exists: &dyn Fn(&str) -> bool,
    folder_usable: &dyn Fn(&Path) -> bool,
    home: Option<&Path>,
) -> RebuildPane<'a> {
    let mut start = PaneStart::default();
    let mut changed = false;
    match plan.folder() {
        Some(f) if folder_usable(f) => start.folder = Some(f.to_path_buf()),
        Some(f) => {
            changed = true;
            start.folder = home.map(Path::to_path_buf);
            start.notes.push(format!(
                "The folder {} no longer exists or cannot be reached. This pane started in your home folder.",
                quoted(&clipped(&f.to_string_lossy()))
            ));
        }
        None => {}
    }
    match plan.profile() {
        Some(p) if profile_exists(p) => start.profile = Some(p.to_owned()),
        Some(p) => {
            changed = true;
            start.notes.push(format!(
                "The profile {} no longer exists. This pane uses the default profile.",
                quoted(&clipped(p))
            ));
        }
        None => {}
    }
    let program = plan.program().filter(|_| !changed);
    if plan.program().is_some() && program.is_none() {
        start.notes.push(NOTE_NOT_STARTED.to_owned());
    }
    RebuildPane {
        // Set by the caller, which knows the ids.
        id: PaneId(0),
        start,
        program,
        text: Vec::new(),
    }
}

impl TerminalWindow {
    /// Makes this window the plain window `plan` describes: its tabs and
    /// splits, each pane in its folder with its profile, running its
    /// program if the file gives it one. The pane the window had is
    /// ended.
    ///
    /// For a window that was built for this and shows one pane that runs
    /// nothing. `false`, and no change, when the window is in use, when
    /// the plan is a session's window, or when the plan does not hold
    /// together. A program that cannot start leaves its pane with the
    /// reason, as a first window does.
    pub fn apply_layout(&mut self, host: &mut dyn Host, plan: &WindowPlan) -> bool {
        if plan.opening() != Opening::Plain || !self.rebuildable() {
            return false;
        }
        let Some(document) = plan.document() else {
            return false;
        };
        if document.panes.is_empty()
            || document.panes.len() > MAX_PANES
            || !document.doc.tray.is_empty()
        {
            return false;
        }
        let mut ids = FreshIds::default();
        let Ok(layout) = SessionLayout::from_doc(&document.doc, &mut ids) else {
            return false;
        };
        // Every pane of the tabs has exactly one plan.
        let shown: HashSet<PaneId> = layout.pane_ids().into_iter().collect();
        let detected = self.process.detected();
        let home = super::actions::home_dir();
        let mut seen = HashSet::with_capacity(document.panes.len());
        let mut panes = Vec::with_capacity(document.panes.len());
        for (wire_id, pane) in &document.panes {
            let Some(id) = ids.panes.get(wire_id).copied() else {
                return false;
            };
            if !shown.contains(&id) || !seen.insert(id) {
                return false;
            }
            let mut start = pane_start(
                pane,
                &|n| crate::profile::exists(&self.config, n, &detected),
                &working_directory_is_acceptable,
                home.as_deref(),
            );
            start.id = id;
            panes.push(start);
        }
        if seen.len() != shown.len() {
            return false;
        }
        self.rebuild(
            host,
            Rebuild {
                layout,
                panes,
                name: None,
            },
        );
        true
    }

    /// What this window shows, for a layout file to be written from it.
    /// A window of a session on another machine, of a tmux session or of
    /// another account's session is said to be one a file cannot describe.
    ///
    /// With `commands`, each pane also says the command line it was
    /// started with and what its shell runs now; without, neither is
    /// read.
    ///
    /// The workspace and the monitor are the ones the shell last told
    /// this window ([`set_desktop_place`](Self::set_desktop_place),
    /// [`set_monitor`](Self::set_monitor)); a part nobody told is left
    /// out.
    #[must_use]
    pub fn open_window(&self, commands: bool) -> OpenWindow {
        let guest = self.is_guest();
        let session = match self.session.as_ref().map(|s| &s.info) {
            // Another account's session is not one a file of this
            // account's can open.
            Some(_) if guest => None,
            Some(info) if info.tmux || info.alias.is_some() => None,
            Some(info) => Some(Some(info.name.clone())),
            None => Some(None),
        };
        let name = match &session {
            Some(Some(name)) => name.clone(),
            _ => self.window_name().to_owned(),
        };
        let kind = match session {
            None => OpenKind::Other,
            Some(session) => {
                let layout = self.model.layout();
                let ours = local_host_name().unwrap_or_default();
                let panes = layout
                    .pane_ids()
                    .into_iter()
                    .filter_map(|id| {
                        let st = self.panes.get(&id)?;
                        // What the program reported is taken only for this
                        // machine and as an absolute path (on Windows its
                        // drive form as the folder); else where the
                        // program is. The writer checks it again.
                        let folder = st
                            .cwd
                            .as_ref()
                            .and_then(|wd| {
                                crate::integration::validated_cwd_with(
                                    wd,
                                    &ours,
                                    cfg!(windows),
                                    &|_| true,
                                )
                            })
                            .or_else(|| st.pane.process_cwd())
                            // A session's programs run in the service,
                            // which is asked (once for all the panes).
                            .or_else(|| {
                                self.session
                                    .as_ref()
                                    .and_then(|_| self.pane_folder_probe(id).read())
                            });
                        // A session's programs run in the service: what
                        // the window asked it to start a pane with, and
                        // what runs in the pane's foreground there, read
                        // from the process the service names (this
                        // machine's own service only).
                        let started_with = match (commands, self.session.as_ref()) {
                            (false, _) => None,
                            (true, None) => st.pane.started_with().map(<[_]>::to_vec),
                            (true, Some(s)) => s
                                .link
                                .started_with(id)
                                .map(|v| v.into_iter().map(Into::into).collect()),
                        };
                        let running =
                            match (commands && started_with.is_none(), self.session.as_ref()) {
                                (false, _) => None,
                                (true, None) => st.pane.foreground_command(),
                                (true, Some(s)) => s
                                    .link
                                    .pid_probe(id)
                                    .read()
                                    .and_then(crate::pane::proc_info::foreground_command),
                            };
                        Some(OpenPane {
                            pane: id.0,
                            profile: st.pane.launch().profile.clone(),
                            folder,
                            started_with,
                            running,
                        })
                    })
                    .collect();
                OpenKind::Panes {
                    session,
                    doc: layout.to_doc(&IdentityIds, &blank_facts),
                    panes,
                }
            }
        };
        let (workspace, monitor) = self.place.names();
        OpenWindow {
            name,
            kind,
            cells: self.available_cells(),
            state: if self.fullscreen {
                WindowState::Fullscreen
            } else if self.maximized {
                WindowState::Maximized
            } else {
                WindowState::Normal
            },
            focused: self.focused,
            workspace,
            monitor,
        }
    }
}
