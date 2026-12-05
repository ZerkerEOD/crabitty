//! What a window tells the process's window registry
//! ([`crate::window_registry`]): what it shows, each time that changes, so
//! the next start can open it again.
//!
//! Every hook in the window code is one call into this file, and every one
//! returns at once while recording is off. A report holds the window's name,
//! its tabs and splits, its size in cells and its state, and for each pane
//! the profile, whether it was started with a command of its own, and where
//! to read its folder. It holds no title, no command line and no program
//! name; what the layout document carries of those is removed by the
//! recorder before a write.
//!
//! The same hooks feed the kept text of the process's plain windows
//! ([`crate::kept_text`]), which is kept in files of its own: each report
//! hands over the window's plain panes (their ids, a weak handle of each
//! engine and each pane's change flag), and a close, a hand-over or a quit
//! is told to it as well. Every one of these returns at once while kept
//! text is off.

use std::sync::Arc;

use crabitty_session_proto::ids as wire;
use crabitty_session_proto::layout::PaneFacts;
use crabitty_session_proto::msg::{Role, ViewMode};

use super::TerminalWindow;
use super::actions::local_host_name;
use crate::input::InputEvent;
use crate::kept_text::KeptPane;
use crate::layout::PaneId;
use crate::session_layout::IdentityIds;
use crate::window_registry::{
    Desktop, FolderProbe, MAX_PIXELS, MAX_PLACE_BYTES, Mark, MonitorRecord, PaneSnapshot, Recorder,
    SnapshotKind, WindowSnapshot, WindowState, WorkspaceRecord, place_name_ok,
};

/// Where a desktop has a window, as the desktop itself told the shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopPlace {
    /// The desktop that told.
    pub desktop: Desktop,
    /// The workspace.
    pub workspace: Option<WorkspaceRecord>,
    /// Floating (not tiled).
    pub floating: Option<bool>,
    /// Position in the desktop's own coordinates.
    pub position: Option<(i32, i32)>,
    /// Size in pixels.
    pub pixel_size: Option<(u32, u32)>,
    /// Maximised, full screen or neither, when the desktop's adapter reads
    /// it. Where it does, its word is recorded instead of the toolkit's
    /// (Hyprland tells the toolkit that every window is maximised).
    pub state: Option<WindowState>,
}

/// What a window knows of its place on the desktop.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct KnownPlace {
    monitor: Option<MonitorRecord>,
    desktop: Option<DesktopPlace>,
}

impl KnownPlace {
    /// The workspace and the monitor as a layout file names them: the
    /// workspace by its number when it has one, else by its name, and
    /// the monitor by its connector. A part nobody told is `None`.
    pub(super) fn names(&self) -> (Option<String>, Option<String>) {
        let workspace = self
            .desktop
            .as_ref()
            .and_then(|d| d.workspace.as_ref())
            .map(|w| match w.number {
                Some(number) if number >= 1 => number.to_string(),
                _ => w.name.clone(),
            });
        let monitor = self.monitor.as_ref().map(|m| m.connector.clone());
        (workspace, monitor)
    }
}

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

impl TerminalWindow {
    /// The process's recorder while recording is on.
    fn recorder(&self) -> Option<&Recorder> {
        let registry = self.process.window_registry();
        registry.is_on().then_some(registry)
    }

    /// Reports this window to the process's window registry: a write is
    /// due. [`Instance::attach`](crate::instance::Instance::attach) calls
    /// it when the window opens; a shell calls it for every open window
    /// after it turned recording on. Nothing happens while recording is
    /// off.
    pub fn record_window(&self) {
        self.record(Mark::Dirty);
    }

    /// The monitor's connector and the workspace's name, as plugins may
    /// see them: only names that pass the place-name check (a workspace
    /// with another name is told by its number, when it has one).
    pub(super) fn place_names(&self) -> (Option<String>, Option<String>) {
        let monitor = self.place.monitor.as_ref().map(|m| m.connector.clone());
        let workspace = self
            .place
            .desktop
            .as_ref()
            .and_then(|d| d.workspace.as_ref())
            .and_then(|w| {
                if place_name_ok(&w.name) {
                    Some(w.name.clone())
                } else {
                    w.number.map(|n| n.to_string())
                }
            });
        (monitor.filter(|m| place_name_ok(m)), workspace)
    }

    /// The monitor the window is on, as the toolkit names it; `None`
    /// when it is not known. A connector that is not a plain name is not
    /// recorded, and a description that is not plain text is left empty:
    /// a record never holds a name that could not be sent to a desktop.
    pub fn set_monitor(&mut self, monitor: Option<MonitorRecord>) {
        let monitor = monitor
            .filter(|m| place_name_ok(&m.connector))
            .map(|mut m| {
                if !crabitty_session_proto::text::is_clean(&m.description, MAX_PLACE_BYTES) {
                    m.description.clear();
                }
                m
            });
        if self.place.monitor != monitor {
            self.place.monitor = monitor;
            self.record_sync();
        }
    }

    /// Where the desktop has the window, as its adapter read it; `None`
    /// when no adapter tells. What breaks the rules of a record (a
    /// workspace name that is not plain, a number below 1, a size outside
    /// 1 to 65535 pixels) is left out and the rest is kept.
    pub fn set_desktop_place(&mut self, place: Option<DesktopPlace>) {
        let pixels = 1..=MAX_PIXELS;
        let place = place.map(|mut p| {
            p.workspace = p
                .workspace
                .filter(|w| place_name_ok(&w.name) && w.number.is_none_or(|n| n >= 1));
            p.pixel_size = p
                .pixel_size
                .filter(|(w, h)| pixels.contains(w) && pixels.contains(h));
            p
        });
        if self.place.desktop != place {
            self.place.desktop = place;
            self.record_sync();
        }
    }

    /// The window's tabs, splits, state or kind may have changed: a write
    /// is due if they did.
    pub(super) fn record_sync(&self) {
        self.record(Mark::IfChanged);
    }

    /// A frame is drawn; `settled`: no pane waits for a size. A write is
    /// due once the window's size in cells differs from the recorded one
    /// and has stopped changing.
    pub(super) fn record_resized(&self, settled: bool) {
        let Some(registry) = self.recorder() else {
            return;
        };
        let (cols, rows) = self.available_cells();
        if settled && registry.cells_differ(self.id, cols, rows) {
            self.record(Mark::IfChanged);
        }
    }

    /// A program of this window reported its folder.
    pub(super) fn record_folder_reported(&self) {
        if self.session.is_none() {
            self.record(Mark::Dirty);
        }
    }

    /// The user typed: the folders of this process's panes are looked at
    /// again within a minute.
    pub(super) fn record_input(&self, event: &InputEvent) {
        if matches!(event, InputEvent::Key(_) | InputEvent::Ime(_)) && self.session.is_none() {
            self.process.window_registry().note_input();
        }
    }

    /// The window closes.
    pub(super) fn record_closed(&self) {
        self.process
            .window_registry()
            .window_closed_by_user(self.id);
        self.process.kept_text().window_closed(self.id);
    }

    /// The application quits and this window is about to close or to
    /// hand its programs over: the windows open now stay in the record.
    pub(super) fn record_quitting(&self) {
        self.process.window_registry().quitting();
        if self.process.kept_text().is_on() {
            // Output this window has not drawn yet is saved too.
            for st in self.panes.values() {
                st.pane.mark_untaken_output();
            }
            self.process.kept_text().quitting();
        }
    }

    /// This window stays open although it was asked to close. If that was
    /// part of the application quitting, the quit is over and recording
    /// goes on; either way the window reports itself again.
    pub(super) fn record_stayed(&self) {
        self.process.window_registry().quit_stopped();
        self.process.kept_text().quit_stopped();
        self.record(Mark::Dirty);
    }

    /// Every pane of this window now runs in the local session `name`:
    /// the daemon keeps their text from now on, so this window's kept
    /// text goes.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) fn record_handed_over(&self, name: &str) {
        self.process.window_registry().handed_over(self.id, name);
        self.process.kept_text().window_closed(self.id);
    }

    fn record(&self, mark: Mark) {
        // Another account's session is not this account's to bring back:
        // a record could only name it as one of this account's own.
        if self.is_guest() {
            return;
        }
        if let Some(registry) = self.recorder() {
            registry.window_changed(self.id, self.registry_snapshot(), mark);
            self.report_kept_text();
        }
    }

    /// Hands this window's panes to the process's kept text: those of an
    /// ordinary window, and those of a window that is a session only
    /// because new windows are kept running (it comes back as a window);
    /// none for any other session window. Called with every report to the registry; a
    /// shell calls it for every open window after it turned kept text on.
    /// Nothing happens while kept text is off or the process keeps no
    /// record (the files are named after the record).
    pub fn report_kept_text(&self) {
        let kept = self.process.kept_text();
        if !kept.is_on() || self.is_guest() {
            return;
        }
        let Some(instance) = self.process.window_registry().instance_id() else {
            return;
        };
        // A window that is a session only because new windows are kept
        // running is restored as a window, so its text is kept as an
        // ordinary window's is: the rows its panes show here.
        let panes = if self.session.is_none() || self.session_auto() {
            self.model
                .layout()
                .pane_ids()
                .into_iter()
                .filter(|id| !self.model.is_parked(*id))
                .filter_map(|id| {
                    let st = self.panes.get(&id)?;
                    Some(KeptPane {
                        pane: id.0,
                        terminal: Arc::downgrade(st.pane.terminal()),
                        mark: st.pane.kept_mark(kept),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        kept.window_panes(self.id, instance, panes);
    }

    pub(super) fn registry_snapshot(&self) -> WindowSnapshot {
        let (cols, rows) = self.available_cells();
        let kind = match self.session.as_ref() {
            Some(s) => {
                let info = &s.info;
                let name = info.name.clone();
                if info.tmux {
                    SnapshotKind::Tmux {
                        name: name.strip_prefix("tmux:").unwrap_or(&name).to_owned(),
                    }
                } else if let Some(host) = &info.alias {
                    SnapshotKind::Remote {
                        host: host.clone(),
                        name,
                    }
                } else if self.session_auto() {
                    // A session that is the window's own only: its name
                    // and stamp to attach again, and the window to build
                    // again.
                    match self.plain_snapshot() {
                        SnapshotKind::Plain {
                            name: window,
                            layout,
                            panes,
                        } => SnapshotKind::DefaultSession {
                            session: name,
                            stamp: s.made,
                            name: window,
                            layout,
                            panes,
                        },
                        other => other,
                    }
                } else {
                    SnapshotKind::Session {
                        name,
                        read_only: info.role == Role::ReadOnly,
                        independent: info.view == ViewMode::Independent,
                    }
                }
            }
            None => self.plain_snapshot(),
        };
        let mut snap = WindowSnapshot::new(kind, cols, rows);
        snap.state = if self.fullscreen {
            WindowState::Fullscreen
        } else if self.maximized {
            WindowState::Maximized
        } else {
            WindowState::Normal
        };
        snap.monitor = self.place.monitor.clone();
        if let Some(place) = &self.place.desktop {
            if let Some(state) = place.state {
                snap.state = state;
            }
            snap.workspace = place.workspace.clone();
            snap.floating = place.floating;
            snap.position = place.position;
            snap.pixel_size = place.pixel_size;
            snap.desktop = Some(place.desktop);
        }
        snap
    }

    /// A reader of the folder the program of pane `id` is in, for a shell
    /// that reads it on a thread of its own (a read through a session's
    /// link may wait a short while for the service): as
    /// [`pane_folder_probe`](Self::pane_folder_probe).
    pub fn pane_folder_reader(&self, id: PaneId) -> FolderProbe {
        self.pane_folder_probe(id)
    }

    /// A reader of the folder the program of pane `id` is in. An ordinary
    /// window reads it from the pane's process. A session's programs run in
    /// the service: the link reads their folders, and only from this
    /// machine's own service (never another host's, an adopted tmux
    /// session's or another account's). A read through the link may wait a
    /// short while for the service.
    pub(super) fn pane_folder_probe(&self, id: PaneId) -> FolderProbe {
        match &self.session {
            None => self
                .panes
                .get(&id)
                .map_or_else(FolderProbe::none, |st| st.pane.folder_probe()),
            Some(s) if s.info.alias.is_none() && !s.info.tmux && !self.is_guest() => {
                s.link.folder_probe(id)
            }
            Some(_) => FolderProbe::none(),
        }
    }

    fn plain_snapshot(&self) -> SnapshotKind {
        let layout = self.model.layout();
        let ours = local_host_name().unwrap_or_default();
        let panes = layout
            .pane_ids()
            .into_iter()
            .filter_map(|id| {
                let st = self.panes.get(&id)?;
                // What the program reported is taken only for this machine
                // and as an absolute path (on Windows its drive form,
                // `/C:/Users/u`, as the folder `C:/Users/u`); the recorder checks its length
                // and its characters, and whoever restores checks that it
                // exists.
                let reported = st
                    .cwd
                    .as_ref()
                    .and_then(|wd| {
                        crate::integration::validated_cwd_with(wd, &ours, cfg!(windows), &|_| true)
                    })
                    .and_then(|p| p.into_os_string().into_string().ok());
                Some(PaneSnapshot {
                    pane: id.0,
                    custom_program: st.pane.custom_program(),
                    probe: self.pane_folder_probe(id),
                    reported,
                })
            })
            .collect();
        SnapshotKind::Plain {
            name: self.window_name().to_owned(),
            layout: layout.to_doc(&IdentityIds, &blank_facts),
            panes,
        }
    }
}
