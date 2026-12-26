//! A window's side of the plugin host (`docs/specs/plugins.md` 4.1, 4.8,
//! 5.4, 6.4 to 6.6, 9.1, 9.2): contributions entering and leaving the
//! registry, keymap, menus, profiles and status; plugin actions; the
//! requests the host sends this window; the pane snapshot plugin threads
//! read; and the terminal events plugins subscribe to.
//!
//! Every call into the host returns at once (`PluginBridge`); nothing here
//! waits for a plugin, and no pane lock is held across a host call.
//!
//! **Session windows** (remote-sessions spec 10.1, 6.12, 16.5). Plugins see
//! a session window's panes like local ones (its panes are mirrors; see
//! `crate::pane_access`). What differs, and what the session window's
//! owner calls here:
//! - [`TerminalWindow::set_plugin_session`] when the window attaches, when
//!   its link's [`SessionInfoView`] changes, and with `None` when the
//!   session ends or detaches: the session is listed for plugins
//!   (`sessions.list-sessions`, `pane-info2`'s `session` and `host`), and
//!   its channels end with it.
//! - [`TerminalWindow::plugin_session_wake`] on every wake of the window
//!   with its link and the link's updates: the plugin channel updates are
//!   handled here and the rest is handed back. GUI plugins open daemon
//!   plugins' channels through the link (`RemoteRequest::OpenRemoteChannel`
//!   → [`SessionLink::open_channel`]; the link's `ChannelOpened`,
//!   `ChannelData`, `ChannelClosed` → the bridge's `channel_open`,
//!   `channel_data`, `channel_close`).
//! - A read-only attachment is a security boundary: plugin text for its
//!   panes (`pty.write`) is refused here, before the link (whose input sink
//!   drops it too), plugins' channel messages into it are dropped, and
//!   plugins cannot open panes in it. The daemon decides which channels a
//!   read-only client may open (`readonly = "observe"`).
//! - [`TerminalWindow::plugin_capture_hooks`]: a session window's panes do
//!   not feed this process's capture hooks (the command log the GUI
//!   instance of the audit-log plugin reads); the daemon's instance
//!   records them (spec 16.5).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_session_proto::intent::{Intent, IntentOutcome, Launch};

use super::{BannerKind, Pending, TerminalWindow};
use crate::action::ActionError;
use crate::layout::{Axis, PaneId};
use crate::notify::{Decision, NotifyPolicy, Trigger, Visibility};
use crate::pane_access::PaneHandle;
use crate::plugin_ui::PluginPrompt;
use crate::plugins::{
    ChannelOpen, Contributions, CoreEvent, Invocation, MenuPlace, PaneOpenError, PaneSnapshot,
    PluginRequest, RemoteRequest, SessionSnapshot, UiEvent,
};
use crate::session::{IntentId, SessionLink, SessionUpdate};
use crate::views::ViewRequest;
use crate::{ClipboardKind, ConfirmRequest, Host, MenuItem, PromptId};

/// Largest plugin channel message passed on (remote-sessions spec 6.12:
/// 64 KiB); larger ones are dropped and counted.
pub const MAX_CHANNEL_MESSAGE: usize = 64 * 1024;

/// Why a channel the link closed ended, for the plugin's `closed` handler
/// (spec 6.12): the daemon's `ChannelClose` reasons map one to one; the
/// link itself ending means the client is gone (`detached`); a refusal is
/// `refused`; an error naming the channel is `refused` before the daemon
/// accepted the channel, else `normal`.
pub(crate) fn channel_end_of(
    cause: crate::session::ChannelCloseCause,
    opened: bool,
) -> crate::plugins::ChannelEnd {
    cause.plugin_end(opened)
}

pub use crate::plugins::PluginSession;

/// Most text one `SendText` request writes (spec 6.4: 64 KiB).
pub const MAX_PLUGIN_TEXT: usize = 64 * 1024;

/// How long a pane shows that a plugin wrote to it (spec 7.2: high-risk use
/// lights the indicator for 10 seconds).
pub const PLUGIN_WRITE_INDICATOR: Duration = Duration::from_secs(10);

/// Longest prompt label or dialog title a plugin supplies, in characters.
const MAX_LABEL_CHARS: usize = 64;

/// A view's answer when no plugin host runs.
const NO_PLUGINS: &str = "Plugins are not running.";

/// How long a session window waits for its daemon to open a plugin's pane
/// before it answers that none opened (the plugin's call waits 5 seconds).
const PLUGIN_OPEN_WAIT: Duration = Duration::from_secs(4);

/// Longest reason for a refused open passed to a plugin, in characters.
const MAX_OPEN_REASON_CHARS: usize = 256;

/// Why a plugin's pane did not open, when nothing more is known.
const OPEN_NOT_OPENED: &str = "the pane could not open";
/// A read-only attachment opens nothing for plugins.
const OPEN_READ_ONLY: &str = "this window is a read-only session attachment";
/// A tmux session starts its own shell where tmux likes.
const OPEN_TMUX: &str = "a tmux session starts its own shell in its own folder, so a plugin cannot choose the program or folder of a pane there";
/// The session window's link ended.
const OPEN_NO_SESSION: &str = "the session ended before the pane opened";
/// The daemon did not answer in time.
const OPEN_NO_ANSWER: &str = "the session did not open the pane in time";

/// What a plugin asked to open (`PluginRequest::OpenPane`).
struct OpenAsked {
    profile: Option<String>,
    argv: Option<Vec<String>>,
    cwd: Option<String>,
    /// 0 tab, 1 split right, 2 split down, 3 window.
    placement: u8,
    /// A connection (`PluginRequest::OpenSsh`): the program is built from
    /// it, and `argv` is its plain form (what a session on another
    /// computer, or an older daemon, runs instead).
    remote: Option<Box<crate::remote_launch::RemoteLaunch>>,
    /// The plugin's own program: a path of this computer.
    own: bool,
}

/// A plugin's open a session window sent to its daemon, waiting for the
/// pane.
#[derive(Debug)]
struct PendingOpen {
    plugin: String,
    token: u64,
    /// The intent that asked for the pane.
    intent: IntentId,
    /// The window's panes when it was sent (and panes other opens took).
    before: HashSet<PaneId>,
    /// Answered by then, pane or not.
    until: Instant,
    /// The daemon's outcome: the layout revision that holds the pane, or
    /// why it refused.
    outcome: Option<Result<u64, String>>,
}

fn lock_opening(m: &Mutex<Vec<PendingOpen>>) -> MutexGuard<'_, Vec<PendingOpen>> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Checks the folder a plugin asked a pane to start in: `here`, an
/// absolute path of a folder that exists on this computer; else (the
/// panes run on another computer, which checks it) an absolute path on
/// some system. Never replaced by another folder.
fn check_plugin_folder(cwd: Option<&str>, here: bool) -> Result<(), PaneOpenError> {
    let Some(cwd) = cwd else {
        return Ok(());
    };
    let named = !cwd.is_empty() && cwd.len() <= 4096 && !cwd.chars().any(char::is_control);
    let ok = named
        && if here {
            crate::instance::working_directory_is_acceptable(std::path::Path::new(cwd))
        } else {
            crate::plugins::folder_is_absolute_anywhere(cwd)
        };
    if ok {
        Ok(())
    } else {
        Err(PaneOpenError::folder(cwd))
    }
}

/// `intent` (a new tab or a split) running the plain program of the
/// connection `remote`: what a daemon that cannot build it runs.
fn plain_intent(intent: Intent, remote: &crate::remote_launch::RemoteLaunch) -> Intent {
    let plain = |mut l: Launch| {
        l.argv = Some(remote.plain_argv());
        l
    };
    match intent {
        Intent::NewTab(l) => Intent::NewTab(plain(l)),
        Intent::Split { pane, axis, launch } => Intent::Split {
            pane,
            axis,
            launch: plain(launch),
        },
        other => other,
    }
}

/// The plugin state of one window.
#[derive(Debug, Default)]
pub(super) struct WindowPlugins {
    /// Joined the process's plugin routing.
    registered: bool,
    /// `(host epoch, generation)` of the contributions applied.
    seen: Option<(u64, u64)>,
    /// The contributions applied (empty without a host).
    pub(super) contributions: Arc<Contributions>,
    /// The manifest index was read: plugin key bindings run (else inert).
    pub(super) known: bool,
    /// The pane snapshot last published.
    published: Option<Vec<PaneSnapshot>>,
    /// A pane's engine was replaced (a session pane's mirror arrived or
    /// ended): the registry's handles are republished even when nothing
    /// plugins see changed.
    handles_stale: bool,
    /// Plugin default chords skipped because something else binds them.
    pub(super) skipped_chords: Vec<(String, ActionRef)>,
    /// Panes a plugin wrote to, and when (the indicator).
    writes: HashMap<PaneId, Instant>,
    /// Last input (the `idle` band waits for [`crate::plugins::UI_IDLE`]
    /// without any).
    busy_at: Option<Instant>,
    /// The idle signal went out.
    idle_sent: bool,
    /// The window shows a session (spec 10.1).
    session: Option<PluginSession>,
    /// The session snapshot last published.
    published_session: Option<SessionSnapshot>,
    /// Plugin writes refused (read-only attachment).
    refused_writes: u64,
    /// Plugins' opens a session window waits for (noted from the link's
    /// updates, which are read through a shared borrow).
    opening: Mutex<Vec<PendingOpen>>,
}

fn clip_chars(s: &str, max: usize) -> String {
    let clean: String = s.chars().filter(|c| !c.is_control()).collect();
    if clean.chars().count() <= max {
        clean
    } else {
        let mut out: String = clean.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

impl TerminalWindow {
    /// This computer's name, as reports of a pane's folder are compared
    /// with it (for the pane registry, which plugin threads ask).
    pub(crate) fn computer_name() -> Option<String> {
        super::actions::local_host_name()
    }

    // ---------------------------------------------------------- lifecycle

    /// The shell presented the window's first frame (after it recorded the
    /// `first_frame_presented` trace mark): the plugin host may start now
    /// (spec 4.1). Calling it is optional; the next wake does the same.
    pub fn first_frame_presented(&mut self, host: &mut dyn Host) {
        if self.plugins_wake(host, Instant::now()) {
            host.request_redraw();
        }
    }

    /// Plugin work of one wake. Returns whether a redraw is needed.
    pub(super) fn plugins_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        if !self.plugin.registered {
            self.plugin.registered = true;
            let waker = self.pane().waker().clone();
            self.process
                .plugin_panes()
                .set_waker(self.id, waker.clone());
            self.process.plugin_window_opened(self.id, waker);
        }
        if self.frames > 0
            && let Some(m) = self
                .process
                .start_plugins(&self.config, self.commands.clone())
        {
            self.show_banner(m, BannerKind::Warning);
        }
        let mut redraw = self.plugins_refresh(host, now);
        self.publish_panes();
        for r in self.process.plugin_requests(self.id) {
            redraw |= self.plugin_request(host, r, now);
        }
        let calls = self
            .process
            .with_plugin_bridge(|b| b.take_window_calls())
            .unwrap_or_default();
        for (plugin, token, call) in calls {
            self.plugin_window_call(host, &plugin, token, call);
        }
        self.plugin_opens_check(host, now);
        // Channel traffic for session windows: filed under the window
        // whose link carries it; a session window carries out its own in
        // `plugin_session_wake`, where it has its link.
        if self.route_remote(false).left_for_me {
            self.pane().waker().wake();
        }
        self.plugin_idle_check(host, now);
        let before = self.plugin.writes.len();
        self.plugin
            .writes
            .retain(|_, t| now.saturating_duration_since(*t) < PLUGIN_WRITE_INDICATOR);
        if let Some(next) = self.plugin.writes.values().min() {
            host.schedule_wake(*next + PLUGIN_WRITE_INDICATOR);
        }
        // View tabs: answers prepared off the UI thread, debounced
        // searches, their panes (`views`).
        redraw |= self.views_wake(host, now);
        redraw | (before != self.plugin.writes.len())
    }

    /// Input arrived: the UI is busy (the `idle` band waits).
    pub(super) fn plugin_ui_busy(&mut self) {
        if !self.plugin.idle_sent {
            self.plugin.busy_at = Some(Instant::now());
        }
    }

    /// Tells the host once that the UI went [`crate::plugins::UI_IDLE`]
    /// without input since this window's first frame (spec 4.1).
    fn plugin_idle_check(&mut self, host: &mut dyn Host, now: Instant) {
        if self.plugin.idle_sent || self.frames == 0 {
            return;
        }
        let since = *self.plugin.busy_at.get_or_insert(now);
        let due = since + crate::plugins::UI_IDLE;
        if now < due {
            host.schedule_wake(due);
            return;
        }
        let sent = self.process.with_plugin_bridge(|b| b.ui_idle()).is_some();
        if sent {
            self.plugin.idle_sent = true;
        } else {
            // No host yet: ask again once it exists.
            host.schedule_wake(now + crate::plugins::UI_IDLE);
        }
    }

    /// Leaves the process's plugin routing (the window closes).
    pub(super) fn plugins_shutdown(&mut self) {
        // A plugin's question still open in this window is answered
        // `Cancelled`: the window that would show the answer is gone.
        let open: Vec<(String, u64)> = self
            .closes
            .values()
            .filter_map(|p| match p {
                Pending::PluginConfirm { plugin, prompt } => Some((plugin.clone(), *prompt)),
                _ => None,
            })
            .collect();
        self.closes
            .retain(|_, p| !matches!(p, Pending::PluginConfirm { .. }));
        for (plugin, prompt) in open {
            self.plugin_ui_event(&plugin, UiEvent::Cancelled(prompt));
        }
        // The window's plugin channels end with it.
        self.end_session_channels();
        self.process.plugin_panes().publish_session(self.id, None);
        if self.plugin.registered {
            self.plugin.registered = false;
            self.process.plugin_window_closed(self.id);
            let id = self.id;
            self.process.with_plugin_bridge(|b| {
                b.window_event(crate::plugins::windows::WindowEvent::Closed(id));
            });
        }
    }

    /// Picks up changed contributions: palette entries, key bindings,
    /// menus, status items, profiles (spec 5.4, 4.8). Returns whether
    /// anything changed.
    pub(super) fn plugins_refresh(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let (epoch, contributions) = self.process.plugin_contributions();
        let generation = contributions.as_ref().map_or(0, |c| c.generation);
        let key = (epoch, generation);
        if self.plugin.seen == Some(key) {
            return false;
        }
        self.plugin.seen = Some(key);
        self.plugin.known = contributions.as_ref().is_some_and(|c| c.generation > 0);
        let c = contributions.unwrap_or_default();
        self.registry.set_plugin_entries(c.palette.clone());
        crate::links::set_plugin_schemes(c.uri_schemes.clone());
        let profiles = c
            .profiles
            .iter()
            .filter_map(crate::profile::from_plugin)
            .collect();
        self.process.set_plugin_profiles(profiles);
        // Status segments and the indicator (coalesced per item; a new
        // window gets them here on its first wake).
        let (status, plugins) = (c.status.clone(), c.plugins.clone());
        self.plugin.contributions = c;
        self.rebuild_keymap();
        self.set_plugin_status(host, &status, &plugins, now);
        true
    }

    /// The keymap from `[keybinds]`, the built-in defaults and the
    /// enabled plugins' default chords
    /// ([`Keymap::build_with_plugins`](crate::keybind::Keymap::build_with_plugins)).
    pub(super) fn rebuild_keymap(&mut self) {
        let (keymap, warnings, skipped) = crate::keybind::Keymap::build_with_plugins(
            &self.config.keybinds,
            &self.registry,
            &self.plugin.contributions.keybinds,
            self.plugin.known,
        );
        self.keymap = keymap;
        self.plugin.skipped_chords = skipped;
        if let Some(e) = warnings.first() {
            self.show_banner(e.to_string(), BannerKind::Warning);
        }
    }

    // ------------------------------------------------------------ actions

    /// Runs a plugin action through the host (spec 9.1).
    pub(super) fn run_plugin_action(&mut self, action: &ActionRef) -> Result<(), ActionError> {
        // The person asked a plugin for something: a view it opens now may
        // show at once (`views`).
        self.views.person_asked();
        let context = Invocation {
            window: Some(self.id),
            pane: Some(self.focused_pane()),
        };
        self.process
            .with_plugin_bridge(|b| b.run_action(action, context))
            .unwrap_or(Err(ActionError::Unavailable("plugins are not running")))
    }

    /// Whether a namespaced binding is inert: no host, or its index not
    /// read yet (spec 4.1 item 4: the chord does nothing).
    pub(super) fn plugin_binding_inert(&self, action: &ActionRef) -> bool {
        action.is_namespaced() && !self.plugin.known
    }

    /// Tells the host about something that happened in the terminal.
    pub(super) fn plugin_core_event(&self, event: CoreEvent) {
        self.process.with_plugin_bridge(|b| b.core_event(event));
    }

    // ------------------------------------------------------- what we show

    /// The contributions in force in this window (the plugin page, menus,
    /// tests).
    pub fn plugin_contributions(&self) -> &Arc<Contributions> {
        &self.plugin.contributions
    }

    /// Whether plugin key bindings run (the host read its manifest index).
    pub fn plugins_known(&self) -> bool {
        self.plugin.known
    }

    /// Plugin default chords that were not bound because a built-in, the
    /// user or another plugin binds them (shown on the plugin page).
    pub fn skipped_plugin_chords(&self) -> &[(String, ActionRef)] {
        &self.plugin.skipped_chords
    }

    /// Whether a plugin wrote to `pane` in the last
    /// [`PLUGIN_WRITE_INDICATOR`] (the pane's indicator).
    pub fn plugin_wrote_to(&self, pane: PaneId, now: Instant) -> bool {
        self.plugin
            .writes
            .get(&pane)
            .is_some_and(|t| now.saturating_duration_since(*t) < PLUGIN_WRITE_INDICATOR)
    }

    /// A plugin's display name.
    pub(super) fn plugin_name(&self, id: &str) -> String {
        self.plugin
            .contributions
            .plugins
            .iter()
            .find(|p| p.id == id)
            .map_or_else(|| id.to_owned(), |p| clip_chars(&p.name, MAX_LABEL_CHARS))
    }

    /// Menu entries plugins contribute to `place`, each labelled with its
    /// plugin's name (spec 5.4: grouped under the plugin's name; the native
    /// menus have no submenus, so the name prefixes the label).
    pub(super) fn plugin_menu_items(&self, place: MenuPlace) -> Vec<MenuItem> {
        self.plugin
            .contributions
            .menus
            .iter()
            .filter(|m| m.place == place && self.registry.check(&m.action).is_ok())
            .map(|m| MenuItem::Action {
                label: format!(
                    "{}: {}",
                    self.plugin_name(&m.plugin),
                    clip_chars(&m.label, MAX_LABEL_CHARS)
                ),
                action: m.action.clone(),
                chord: self.keymap.chord_for(&m.action).map(|c| c.to_string()),
                enabled: true,
            })
            .collect()
    }

    // --------------------------------------------------------- pane access

    /// What plugins see of this window itself (plugin API 1.2): its name,
    /// counts, size, state and place. Never a title or a folder.
    fn window_info(&self) -> crate::plugins::windows::WindowSnapshot {
        use crate::plugins::windows::{WindowShown, WindowSnapshot};
        let session = self.session.as_ref().map(|s| &s.info);
        let name = match session {
            Some(info) if !info.tmux && info.alias.is_none() => info.name.clone(),
            _ => self.window_name().to_owned(),
        };
        let (columns, rows) = self.available_cells();
        let (monitor, workspace) = self.place_names();
        let mut panes = Vec::with_capacity(self.panes.len());
        let mut tabs = 0u32;
        for tab in self.model.tabs() {
            tabs = tabs.saturating_add(1);
            panes.extend(tab.tree().panes());
        }
        WindowSnapshot {
            id: self.id,
            session: session.is_some(),
            name,
            tabs,
            panes,
            columns: u32::from(columns),
            rows: u32::from(rows),
            state: if self.fullscreen {
                WindowShown::Fullscreen
            } else if self.maximized {
                WindowShown::Maximized
            } else {
                WindowShown::Normal
            },
            monitor,
            workspace,
            focused: self.focused,
        }
    }

    /// Publishes [`Self::window_info`] and tells the host what changed.
    fn publish_window_info(&mut self) {
        use crate::pane_access::WindowChange as C;
        use crate::plugins::windows::WindowEvent as E;
        let id = self.id;
        let change = self
            .process
            .plugin_panes()
            .publish_window(self.window_info());
        let events = match change {
            C::Same => return,
            C::New if self.focused => vec![E::Opened(id), E::Focused(id)],
            C::New => vec![E::Opened(id)],
            C::Changed => vec![E::Changed(id)],
            C::Focused => vec![E::Focused(id)],
            C::ChangedAndFocused => vec![E::Changed(id), E::Focused(id)],
        };
        self.process.with_plugin_bridge(|b| {
            for e in events {
                b.window_event(e);
            }
        });
    }

    /// Hands a plugin's call about windows to the shell. A shell that
    /// does not take it leaves the answer to the core: this build cannot
    /// do it.
    fn plugin_window_call(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        token: u64,
        call: crate::plugins::windows::WindowCall,
    ) {
        use crate::plugins::windows::WindowError;
        if !host.plugin_window_call(plugin, token, call) {
            let why = WindowError::Unsupported(
                "windows cannot be opened or placed for plugins here".into(),
            );
            self.process
                .with_plugin_bridge(|b| b.window_reply(plugin, token, Err(why)));
        }
    }

    /// Publishes this window's panes for plugin threads when anything they
    /// see changed, and tells the host what changed (spec 9.2, 6.5).
    fn publish_panes(&mut self) {
        let focused = self.focused_pane();
        let mut snaps = Vec::with_capacity(self.panes.len());
        for tab in self.model.tabs() {
            for id in tab.tree().panes() {
                let Some(st) = self.panes.get(&id) else {
                    continue;
                };
                let size = st.pane.lock().size();
                snaps.push(PaneSnapshot {
                    pane: id,
                    tab: tab.id(),
                    window: self.id,
                    title: if st.title.is_empty() {
                        st.program.clone()
                    } else {
                        st.title.clone()
                    },
                    cwd: st.cwd.as_ref().map(|w| w.path.clone()),
                    foreground: None,
                    profile: st.profile.clone(),
                    rows: size.rows,
                    cols: size.cols,
                    focused: self.focused && id == focused,
                    integrated: st.integrated,
                });
            }
        }
        self.publish_session();
        self.publish_window_info();
        if self.plugin.published.as_ref() == Some(&snaps) && !self.plugin.handles_stale {
            return;
        }
        self.plugin.handles_stale = false;
        let old = self.plugin.published.take().unwrap_or_default();
        let handles: Vec<(PaneId, PaneHandle)> = snaps
            .iter()
            .filter_map(|s| {
                let st = self.panes.get(&s.pane)?;
                Some((
                    s.pane,
                    PaneHandle {
                        terminal: st.pane.terminal().clone(),
                        tap: st.pane.tap().clone(),
                        pid: st.pane.process_id(),
                    },
                ))
            })
            .collect();
        self.process
            .plugin_panes()
            .publish(self.id, snaps.clone(), handles);
        // Events for the host (it drops what nobody subscribed to).
        let before: HashMap<PaneId, &PaneSnapshot> = old.iter().map(|s| (s.pane, s)).collect();
        let mut events = Vec::new();
        for s in &snaps {
            match before.get(&s.pane) {
                None => events.push(CoreEvent::PaneOpened {
                    window: s.window,
                    tab: s.tab,
                    pane: s.pane,
                }),
                Some(o) => {
                    if o.title != s.title {
                        events.push(CoreEvent::TitleChanged(s.pane, s.title.clone()));
                    }
                    if o.cwd != s.cwd
                        && let Some(c) = &s.cwd
                    {
                        events.push(CoreEvent::CwdChanged(s.pane, c.clone()));
                    }
                    if s.focused && !o.focused {
                        events.push(CoreEvent::PaneFocused(s.pane));
                    }
                }
            }
            if s.focused && !before.contains_key(&s.pane) {
                events.push(CoreEvent::PaneFocused(s.pane));
            }
        }
        for o in &old {
            if !snaps.iter().any(|s| s.pane == o.pane) {
                events.push(CoreEvent::PaneClosed(o.pane));
            }
        }
        self.plugin.published = Some(snaps);
        if !events.is_empty() {
            self.process.with_plugin_bridge(|b| {
                for e in events {
                    b.core_event(e);
                }
            });
        }
    }

    // ----------------------------------------------------- session windows

    /// The window shows a session (`Some`, on attach and whenever the
    /// link's information changes) or no longer does (`None`: the link
    /// closed, the window detached). Plugins list it with the window's id
    /// as its session id; with `None` its plugin channels end.
    pub fn set_plugin_session(&mut self, session: Option<PluginSession>) {
        if session.is_none() {
            self.end_session_channels();
        }
        // Where its panes run in the service (`sessions3.pane-place`): the
        // link's resolver, asked at each question.
        let place =
            session
                .as_ref()
                .and(self.session.as_ref())
                .map(|s| crate::pane_access::WindowPlace {
                    ids: s.link.service_place(),
                    tmux: s.info.tmux,
                });
        self.process.plugin_panes().publish_place(self.id, place);
        self.plugin.session = session;
        self.publish_session();
    }

    /// What plugins see of this window's session, if it shows one.
    pub fn plugin_session(&self) -> Option<&PluginSession> {
        self.plugin.session.as_ref()
    }

    /// Whether this window's panes feed the process's capture hooks: the
    /// command log that the GUI's audit plugin reads (and local event
    /// capture). Not a session window's: the daemon's instance of the
    /// plugin records its panes (remote-sessions spec 16.5), so a command
    /// is logged once, by the host it ran on.
    pub fn plugin_capture_hooks(&self) -> bool {
        self.plugin.session.is_none()
    }

    /// Whether plugins must not write to this window's panes: a read-only
    /// attachment.
    fn plugin_read_only(&self) -> bool {
        self.plugin.session.as_ref().is_some_and(|s| s.read_only)
    }

    /// A pane's engine was replaced: plugins' handles to it (rows,
    /// output, recording) follow on the next wake.
    pub(super) fn plugin_handles_stale(&mut self) {
        self.plugin.handles_stale = true;
    }

    /// Plugin writes this window refused (read-only attachment).
    pub fn plugin_writes_refused(&self) -> u64 {
        self.plugin.refused_writes
    }

    /// Publishes the session snapshot when it changed: the window's id as
    /// the session id, its panes in tab order and its parked panes last.
    fn publish_session(&mut self) {
        let snap = self.plugin.session.as_ref().map(|s| {
            let mut panes: Vec<PaneId> = self
                .model
                .tabs()
                .iter()
                .flat_map(|t| t.tree().panes())
                .collect();
            for p in self.tray.panes() {
                if !panes.contains(&p) {
                    panes.push(p);
                }
            }
            SessionSnapshot {
                id: self.id.0,
                name: s.name.clone(),
                host: s.host.clone(),
                created_ms: s.created_ms,
                panes,
                clients: s.clients,
            }
        });
        if self.plugin.published_session == snap {
            return;
        }
        let read_only = self.plugin_read_only();
        self.process
            .plugin_panes()
            .publish_session(self.id, snap.clone().map(|s| (s, read_only)));
        self.plugin.published_session = snap;
    }

    /// Ends every plugin channel this window's link carries: the host
    /// tells their plugins they closed, `detached`.
    fn end_session_channels(&self) {
        let chans = self.process.plugin_panes().take_window_chans(self.id);
        if !chans.is_empty() {
            self.process.with_plugin_bridge(|b| {
                for c in chans {
                    b.channel_ended(c, crate::plugins::ChannelEnd::Detached);
                }
            });
        }
    }

    /// Drains the host's remote requests and files them under their
    /// windows (`crate::pane_access::PaneRegistry::route_remote`); with
    /// `take_mine`, returns this window's. Channels naming no session are
    /// closed at once.
    fn route_remote(&self, take_mine: bool) -> crate::pane_access::Routed {
        let mut drained = self
            .process
            .with_plugin_bridge(|b| b.take_remote_requests())
            .unwrap_or_default();
        // `events2.emit` of GUI plugins: a local plugin event for the
        // GUI's rule engine (remote-sessions spec 12.2, 12.3; the bus
        // applies the daemon's name and rate rules and marks every data
        // field untrusted). Not for a window: taken out before routing.
        drained.retain(|r| match r {
            RemoteRequest::Emit {
                plugin,
                event_type,
                data_json,
                ..
            } => {
                let name = event_type
                    .strip_prefix("plugin:")
                    .and_then(|r| r.strip_prefix(plugin.as_str()))
                    .and_then(|r| r.strip_prefix('/'));
                if let Some(name) = name {
                    self.local_plugin_event(plugin.clone(), name.to_owned(), data_json.clone());
                }
                false
            }
            _ => true,
        });
        // Channels to a host (`channels3.open-host`): the process's, not a
        // window's; what their links reported goes to the host here too.
        self.process.host_channel_requests(&mut drained);
        self.process.host_channel_poll();
        let epoch = self.process.plugin_rt().epoch();
        let routed = self
            .process
            .plugin_panes()
            .route_remote(epoch, drained, self.id, take_mine);
        if !routed.refused.is_empty() {
            self.process.with_plugin_bridge(|b| {
                for c in &routed.refused {
                    b.channel_close(*c);
                }
            });
        }
        routed
    }

    /// A session window's plugin work of one wake, with its link: carries
    /// out the channel requests filed for this window (opens through
    /// [`SessionLink::open_channel`], messages through
    /// [`SessionLink::channel_send`]) and applies the link's channel
    /// updates to the host; every other update is returned, in order, for
    /// the window to apply. Never blocks.
    pub fn plugin_session_wake(
        &self,
        link: &dyn SessionLink,
        updates: Vec<SessionUpdate>,
    ) -> Vec<SessionUpdate> {
        let reg = self.process.plugin_panes();
        // Unknown attachment: treated as read-only (refuse when in doubt).
        let read_only = self.plugin.session.as_ref().is_none_or(|s| s.read_only);
        for r in self.route_remote(true).mine {
            match r {
                RemoteRequest::OpenRemoteChannel {
                    chan, plugin, name, ..
                } => {
                    let opened = if self.plugin.session.is_some() {
                        link.open_channel(&plugin, &name)
                    } else {
                        Err("the window shows no session".into())
                    };
                    match opened {
                        Ok(c) => reg.set_chan_link(chan, c),
                        Err(_) => {
                            reg.remove_chan(chan);
                            self.process.with_plugin_bridge(|b| b.channel_close(chan));
                        }
                    }
                }
                RemoteRequest::ChannelData { chan, bytes } => {
                    let route = reg.chan_route(chan);
                    match route {
                        Some(crate::pane_access::ChanRoute {
                            link: Some(c),
                            opened: true,
                            ..
                        }) if !read_only && bytes.len() <= MAX_CHANNEL_MESSAGE => {
                            link.channel_send(c, bytes);
                        }
                        _ => reg.channel_dropped(),
                    }
                }
                RemoteRequest::ChannelClosed { chan, .. } => {
                    // The plugin closed it: the daemon's side is told.
                    if let Some(c) = reg.chan_route(chan).and_then(|r| r.link) {
                        link.close_channel(c);
                    }
                    reg.remove_chan(chan);
                }
                // Channels to a host were taken out in `route_remote`.
                RemoteRequest::ChannelOpened { .. }
                | RemoteRequest::OpenHostChannel { .. }
                | RemoteRequest::Emit { .. } => {}
            }
        }
        let mut rest = Vec::with_capacity(updates.len());
        for u in updates {
            if let SessionUpdate::IntentResult { id, outcome } = &u {
                self.plugin_open_outcome(*id, outcome);
            }
            match u {
                SessionUpdate::ChannelOpened(c) => {
                    let Some(chan) = reg.chan_of_link(self.id, c) else {
                        reg.channel_dropped();
                        continue;
                    };
                    let Some(route) = reg.chan_opened(chan) else {
                        continue;
                    };
                    let open = ChannelOpen {
                        chan,
                        client: 0,
                        read_only,
                        // The local window is an admin peer (mobile spec 9).
                        admin: true,
                        plugin: route.plugin,
                        name: route.name,
                        peer: crate::plugins::ChannelPeer::Local,
                    };
                    let accepted = self
                        .process
                        .with_plugin_bridge(|b| b.channel_open(open))
                        .is_some_and(|r| r.is_ok());
                    if !accepted {
                        // No plugin took it: the daemon's side ends too.
                        reg.remove_chan(chan);
                        link.close_channel(c);
                    }
                }
                SessionUpdate::ChannelData { chan: c, bytes } => {
                    let chan = reg
                        .chan_of_link(self.id, c)
                        .filter(|ch| reg.chan_route(*ch).is_some_and(|r| r.opened));
                    match chan {
                        Some(chan) if bytes.len() <= MAX_CHANNEL_MESSAGE => {
                            self.process
                                .with_plugin_bridge(|b| b.channel_data(chan, bytes));
                        }
                        _ => reg.channel_dropped(),
                    }
                }
                SessionUpdate::ChannelClosed { chan: c, cause, .. } => {
                    if let Some(chan) = reg.chan_of_link(self.id, c) {
                        let opened = reg.chan_route(chan).is_some_and(|r| r.opened);
                        reg.remove_chan(chan);
                        let end = channel_end_of(cause, opened);
                        self.process
                            .with_plugin_bridge(|b| b.channel_ended(chan, end));
                    }
                }
                other => rest.push(other),
            }
        }
        rest
    }

    // ------------------------------------------------------------ requests

    /// Applies one host request (spec 9.1). Returns whether a redraw is
    /// needed.
    fn plugin_request(
        &mut self,
        host: &mut dyn Host,
        request: PluginRequest,
        now: Instant,
    ) -> bool {
        match request {
            PluginRequest::ContributionsChanged => self.plugins_refresh(host, now),
            PluginRequest::Notify {
                plugin,
                title,
                body,
                urgency,
            } => self.plugin_notify(host, &plugin, title, body, urgency, now),
            PluginRequest::Confirm {
                plugin,
                prompt,
                request,
                ..
            } => {
                self.plugin_confirm(host, &plugin, prompt, &request);
                false
            }
            PluginRequest::TextPrompt {
                plugin,
                prompt,
                label,
                initial,
                secret,
                ..
            } => {
                let who = self.plugin_attribution(&plugin);
                let p = PluginPrompt::text(&plugin, prompt, who, &label, &initial, secret);
                self.open_plugin_prompt(host, p);
                true
            }
            PluginRequest::Pick {
                plugin,
                prompt,
                items,
                ..
            } => {
                let who = self.plugin_attribution(&plugin);
                let p = PluginPrompt::pick(&plugin, prompt, who, &items);
                self.open_plugin_prompt(host, p);
                true
            }
            PluginRequest::ClosePrompt { plugin, prompt } => {
                self.close_plugin_prompt(host, &plugin, prompt);
                self.closes.retain(|_, p| {
                    !matches!(p, Pending::PluginConfirm { plugin: pl, prompt: pr } if *pl == plugin && *pr == prompt)
                });
                false
            }
            PluginRequest::ShowPanel(model) => {
                if !host.show_plugin_panel(&model) {
                    let name = self.plugin_name(&model.plugin);
                    self.show_banner(
                        format!(
                            "{name}: this plugin's window is not available on this platform yet"
                        ),
                        BannerKind::Warning,
                    );
                    return true;
                }
                false
            }
            PluginRequest::ClosePanel { plugin, panel } => {
                host.close_plugin_panel(&plugin, &panel);
                false
            }
            PluginRequest::OpenView { plugin, view, .. } if !host.view_tabs() => {
                let name = self.plugin_name(&plugin);
                self.show_banner(
                    format!("{name}: this view is not available on this platform yet"),
                    BannerKind::Warning,
                );
                // Not shown, so not open: the plugin is told, and its host
                // does not keep it loaded for the view.
                self.plugin_view_request(host, &plugin, &view, ViewRequest::Closed);
                true
            }
            r @ (PluginRequest::OpenView { .. }
            | PluginRequest::CloseView { .. }
            | PluginRequest::InvalidateView { .. }
            | PluginRequest::ViewAnswer { .. }) => self.plugin_view_event(host, r),
            PluginRequest::ChooseFile {
                plugin,
                prompt,
                save,
                title,
                suggested,
            } => {
                let title = format!(
                    "{}: {}",
                    self.plugin_name(&plugin),
                    clip_chars(&title, MAX_LABEL_CHARS)
                );
                let suggested = suggested
                    .as_deref()
                    .map(|n| clip_chars(n, 255))
                    .filter(|n| !n.is_empty() && !n.contains(['/', '\\']) && n != "." && n != "..");
                if !host.choose_plugin_file_named(
                    &plugin,
                    prompt,
                    save,
                    &title,
                    suggested.as_deref(),
                ) {
                    self.plugin_ui_event(&plugin, UiEvent::Cancelled(prompt));
                }
                false
            }
            PluginRequest::OpenPane {
                plugin,
                token,
                profile,
                argv,
                cwd,
                placement,
                own,
                ..
            } => {
                let asked = OpenAsked {
                    profile,
                    argv,
                    cwd,
                    placement,
                    remote: None,
                    own,
                };
                // `None`: answered later, with the same token (a shell
                // that opens the new window, or the session's daemon).
                match self.plugin_open_pane(host, &plugin, token, asked, now) {
                    Some(result) => {
                        self.process
                            .with_plugin_bridge(|b| b.pane_opened(&plugin, token, result));
                        true
                    }
                    None => false,
                }
            }
            // A connection a plugin asked for: the same pane as an open,
            // its program built here (never the plugin's), the pane keeping
            // the connection's facts.
            PluginRequest::OpenSsh {
                plugin,
                token,
                launch,
                placement,
                ..
            } => {
                let asked = OpenAsked {
                    profile: None,
                    argv: Some(launch.plain_argv()),
                    cwd: None,
                    placement,
                    remote: Some(Box::new(launch)),
                    own: false,
                };
                match self.plugin_open_pane(host, &plugin, token, asked, now) {
                    Some(result) => {
                        self.process
                            .with_plugin_bridge(|b| b.pane_opened(&plugin, token, result));
                        true
                    }
                    None => false,
                }
            }
            PluginRequest::Focus(pane) => {
                if self.panes.contains_key(&pane) {
                    self.notification_activated(host, pane);
                }
                true
            }
            // A window answers no reply token: only the session daemon's
            // host waits for the outcome of a write.
            PluginRequest::SendText {
                pane, text, paste, ..
            } => {
                self.plugin_send_text(host, pane, text, paste);
                true
            }
            PluginRequest::SetClipboard(text) => {
                host.set_clipboard(ClipboardKind::Clipboard, text);
                false
            }
            PluginRequest::Problem { plugin, message } => {
                let name = self.plugin_name(&plugin);
                self.show_banner(
                    format!("{name} stopped: {}", clip_chars(&message, 160)),
                    BannerKind::Warning,
                );
                true
            }
            PluginRequest::Refused { plugin, message } => {
                let name = self.plugin_name(&plugin);
                self.show_banner(
                    format!("{name}: {}", clip_chars(&message, 200)),
                    BannerKind::Warning,
                );
                true
            }
        }
    }

    // --------------------------------------------------------------- views

    /// Asks `plugin`'s view `view` (plugin API 1.3, spec 25.2) and returns
    /// the request's id, unique in the process. The answer reaches
    /// [`Self::plugin_view_event`] as a [`PluginRequest::ViewAnswer`] with
    /// that id: at once when the host (or the lack of one) answers at once,
    /// else on a later wake. `Closed` is never answered.
    pub fn plugin_view_request(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        view: &str,
        request: ViewRequest,
    ) -> u64 {
        let id = self
            .process
            .plugin_view_id(self.id, !matches!(request, ViewRequest::Closed));
        let failed = crate::plugins::view_failure(&request, NO_PLUGINS);
        let now = self
            .process
            .with_plugin_bridge(|b| b.view_request(plugin, view, id, request))
            .unwrap_or(failed);
        if let Some(answer) = now {
            self.process.plugin_view_answered(id);
            self.plugin_view_event(
                host,
                PluginRequest::ViewAnswer {
                    plugin: plugin.to_owned(),
                    view: view.to_owned(),
                    id,
                    answer,
                },
            );
        }
        id
    }

    /// Where the window's view tabs (`views`) take `OpenView` (on a shell
    /// with view tabs), `CloseView`, `InvalidateView` and `ViewAnswer`.
    /// Returns whether a redraw is needed.
    fn plugin_view_event(&mut self, host: &mut dyn Host, request: PluginRequest) -> bool {
        match request {
            PluginRequest::OpenView {
                plugin,
                view,
                title,
                start,
                ..
            } => self.open_view_tab(host, &plugin, &view, &title, start),
            PluginRequest::CloseView { plugin, view } => {
                self.close_view_tabs_of(host, &plugin, &view)
            }
            PluginRequest::InvalidateView {
                plugin,
                view,
                source,
            } => self.invalidate_view_tabs(host, &plugin, &view, source.as_deref()),
            PluginRequest::ViewAnswer {
                plugin,
                view,
                id,
                answer,
            } => self.view_answered(host, plugin, view, id, answer),
            _ => false,
        }
    }

    /// A plugin notification through the core's policy and limiter (spec
    /// 9.5), attributed to the plugin, about the focused pane.
    fn plugin_notify(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        title: String,
        body: String,
        urgency: u8,
        now: Instant,
    ) -> bool {
        let name = self.plugin_name(plugin);
        let body = if body.trim().is_empty() {
            format!("from {name}")
        } else {
            format!("{body}\nfrom {name}")
        };
        let pane = self.focused_pane();
        let Some(i) = self.tab_index_of_pane(pane) else {
            return false;
        };
        let tab = self.model.tabs()[i].id();
        let title_tab = self.tab_title(tab).unwrap_or_default();
        let visibility = Visibility {
            window_focused: self.focused,
            tab_selected: true,
        };
        // `notifications.osc` gates program notifications only; a plugin's
        // go through every other rule (enabled, when, the limiter).
        let mut config = self.config.notifications.clone();
        config.osc = true;
        let policy = NotifyPolicy { config };
        let trigger = Trigger::Program {
            title: if title.trim().is_empty() { name } else { title },
            body,
            urgency: Some(urgency.min(2)),
        };
        let decision = self.process.with(|u| {
            let d = policy.decide(
                &trigger,
                (self.id, tab, pane),
                &title_tab,
                visibility,
                &mut u.limiter,
                now,
            );
            if let Decision::Show(n) = &d {
                u.activations.record(n);
            }
            d
        });
        if let Decision::Show(n) = decision {
            host.show_notification(&n);
        }
        false
    }

    /// Opens a pane for a plugin: its profile, or its argument vector (the
    /// host checked it against the plugin's `pane.open:` list; it is never
    /// run through a shell), in the folder it asked for or not at all.
    /// `None`: the answer comes later with the same token (the shell that
    /// opens a new window, or a session window once its daemon opened the
    /// pane, [`plugin_opens_check`](Self::plugin_opens_check)).
    ///
    /// The folder is checked where the panes run: here for a new window,
    /// an ordinary window and a session of this computer's own daemon of
    /// this account; a session on another computer (or another account's)
    /// gets the folder as asked, and its daemon starts nothing when the
    /// folder is not there (the pane says why). A tmux session starts its
    /// own shell wherever tmux likes, so a plugin cannot open a pane there.
    ///
    /// A plugin's own program is a file of this computer: a window whose
    /// session is not this computer's own daemon's opens a new window for
    /// it, and the path never leaves this process for another computer,
    /// another account or tmux.
    fn plugin_open_pane(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        token: u64,
        mut asked: OpenAsked,
        now: Instant,
    ) -> Option<Result<PaneId, PaneOpenError>> {
        if asked.own && self.is_session() && !self.session_of_this_machine() {
            asked.placement = 3;
        }
        let new_window = asked.placement == 3;
        if self.plugin_read_only() && !new_window {
            return Some(Err(PaneOpenError::Other(OPEN_READ_ONLY.into())));
        }
        if !new_window && self.session_info().is_some_and(|i| i.tmux) {
            return Some(Err(PaneOpenError::Other(OPEN_TMUX.into())));
        }
        let here = new_window || !self.is_session() || self.session_of_this_machine();
        if let Err(e) = check_plugin_folder(asked.cwd.as_deref(), here) {
            return Some(Err(e));
        }
        if !new_window && self.is_session() {
            return self.plugin_open_in_session(host, plugin, token, asked, now);
        }
        let OpenAsked {
            profile,
            argv,
            cwd,
            placement,
            remote,
            own: _,
        } = asked;
        let cwd = cwd.map(std::path::PathBuf::from);
        // A connection's window is opened here, below: the shell's own
        // open knows nothing of the connection's facts.
        if new_window && remote.is_none() {
            // The shell that can tell which pane opened answers itself.
            let call = crate::plugins::windows::WindowCall::Open {
                profile: profile.clone(),
                argv: argv.clone().unwrap_or_default(),
                session: None,
                cwd: cwd.clone(),
                want: crate::plugins::windows::WindowWant::default(),
            };
            if host.plugin_window_call(plugin, token, call) {
                return None;
            }
        }
        let command: Vec<std::ffi::OsString> = argv
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect();
        let banner_before = self.banner.as_ref().map(|b| b.text.clone());
        let failed = |w: &Self| PaneOpenError::Other(w.open_failure(banner_before.as_deref()));
        Some(match placement {
            1 | 2 => {
                let axis = if placement == 1 {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                };
                match self.split_with(host, axis, profile, command, cwd, remote) {
                    Ok(Some(p)) => Ok(p),
                    Ok(None) => Err(failed(self)),
                    Err(e) => Err(PaneOpenError::Other(e.to_string())),
                }
            }
            3 => {
                host.request_window(crate::instance::WindowRequest {
                    profile,
                    command,
                    working_directory: cwd,
                    remote,
                    ..Default::default()
                });
                Err(PaneOpenError::Other(
                    "opened in a new window, whose pane id is not known yet".into(),
                ))
            }
            _ => {
                let (profile, config) = match self.profile_config(profile.as_deref()) {
                    Ok(p) => p,
                    Err(e) => return Some(Err(PaneOpenError::Other(e.to_string()))),
                };
                let before = self.model.len();
                let req = crate::instance::PaneRequest {
                    profile,
                    config,
                    command,
                    working_directory: cwd,
                    size: self.new_tab_size(),
                    notes: Vec::new(),
                    restored_text: Vec::new(),
                    remote,
                };
                match self.open_tab(host, req) {
                    Err(e) => Err(PaneOpenError::Other(e.to_string())),
                    Ok(_) if self.model.len() == before => Err(failed(self)),
                    Ok(tab) => self
                        .tab_panes(tab)
                        .first()
                        .copied()
                        .ok_or_else(|| failed(self)),
                }
            }
        })
    }

    /// Why a pane of this window did not open: the banner the attempt
    /// put up, when it put one up, else a plain sentence.
    fn open_failure(&self, banner_before: Option<&str>) -> String {
        match self.banner.as_ref().map(|b| b.text.as_str()) {
            Some(t) if Some(t) != banner_before && !t.is_empty() => {
                clip_chars(t, MAX_OPEN_REASON_CHARS)
            }
            _ => OPEN_NOT_OPENED.into(),
        }
    }

    /// A tab or split in a session window: the daemon opens it. The
    /// answer waits for the daemon's outcome and the layout that holds
    /// the new pane ([`plugin_opens_check`](Self::plugin_opens_check)).
    fn plugin_open_in_session(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        token: u64,
        asked: OpenAsked,
        now: Instant,
    ) -> Option<Result<PaneId, PaneOpenError>> {
        let (profile, _) = match self.profile_config(asked.profile.as_deref()) {
            Ok(p) => p,
            Err(e) => return Some(Err(PaneOpenError::Other(e.to_string()))),
        };
        let launch = Launch {
            profile,
            cwd: asked.cwd,
            argv: asked.argv.filter(|a| !a.is_empty()),
        };
        let remote = asked.remote;
        let intent = match asked.placement {
            1 | 2 => Intent::Split {
                pane: super::model::wp(self.focused_pane()),
                axis: super::actions::wire_axis(if asked.placement == 1 {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                }),
                launch,
            },
            _ => Intent::NewTab(launch),
        };
        let before = self.plugin_model_panes().into_iter().collect();
        let sent = match remote.as_deref() {
            Some(r) => self.session_open_remote(intent, r, now),
            None => self.session_intent(intent, now),
        };
        let Some(intent) = sent else {
            return Some(Err(PaneOpenError::Other(OPEN_NO_SESSION.into())));
        };
        let until = now + PLUGIN_OPEN_WAIT;
        lock_opening(&self.plugin.opening).push(PendingOpen {
            plugin: plugin.to_owned(),
            token,
            intent,
            before,
            until,
            outcome: None,
        });
        host.schedule_wake(until);
        None
    }

    /// Sends `intent` (a new tab or a split of this session window) so
    /// that the pane it opens is the connection `remote`: as `IntentSsh`
    /// when the session is this computer's own daemon's and it has
    /// `REMOTE_MARKS` (the daemon builds the program and keeps the facts),
    /// else as the intent itself with the connection's plain program (an
    /// older daemon, a session on another computer, another account's).
    /// Returns the intent's id, `None` when nothing was sent.
    pub(super) fn session_open_remote(
        &mut self,
        intent: Intent,
        remote: &crate::remote_launch::RemoteLaunch,
        now: Instant,
    ) -> Option<IntentId> {
        // Lowered by the person's own configuration only (the daemon
        // lowers by its own as well).
        let remote = &crate::env::effective_remote(&self.config, remote);
        let marks = self.session_of_this_machine()
            && self.session.as_ref().is_some_and(|s| {
                s.end.is_none()
                    && s.link.features() & crabitty_session_proto::features::REMOTE_MARKS != 0
            });
        if marks
            && let Some(s) = self.session.as_ref()
            && let Some(id) = s
                .link
                // The plain program goes with it: what the daemon records
                // and saves as the pane's program (a resurrected pane's
                // "was running" line), never the marks.
                .send_intent_ssh(
                    plain_intent(intent.clone(), remote),
                    crate::launch::remote_to_wire(remote),
                )
        {
            return Some(id);
        }
        self.session_intent(plain_intent(intent, remote), now)
    }

    /// The connection a contributed profile carries (plugin API 1.6,
    /// `profiles2`), for a request that names that profile and no program
    /// of its own: the new-tab menu, the palette and a restored layout open
    /// such a tab as the same kind of pane as the plugin's own open.
    pub(super) fn contributed_remote(
        &self,
        req: &crate::instance::PaneRequest,
    ) -> Option<Box<crate::remote_launch::RemoteLaunch>> {
        if req.remote.is_some() || !req.command.is_empty() {
            return None;
        }
        let id = req.profile.as_deref()?;
        self.plugin
            .contributions
            .profiles
            .iter()
            .find(|p| p.id == id)?
            .ssh
            .clone()
            .map(Box::new)
    }

    /// The connection a pane started again from saved state makes (a
    /// window record or a layout file): the facts of the connection a
    /// plugin contributed as the profile it names or, for a program of its
    /// own, as that exact plain program, as the plugin gives them now.
    /// Always without command marks: those are sent only when the plugin
    /// asks at that moment. `None` for any other pane.
    pub(super) fn restored_remote(
        &self,
        profile: Option<&str>,
        command: &[std::ffi::OsString],
    ) -> Option<Box<crate::remote_launch::RemoteLaunch>> {
        let profiles = &self.plugin.contributions.profiles;
        let found = if command.is_empty() {
            let id = profile?;
            profiles.iter().find(|p| p.id == id)?.ssh.as_ref()?
        } else {
            profiles.iter().filter_map(|p| p.ssh.as_ref()).find(|r| {
                let plain = r.plain_argv();
                plain.len() == command.len()
                    && plain
                        .iter()
                        .zip(command)
                        .all(|(a, b)| b.as_os_str() == std::ffi::OsStr::new(a))
            })?
        };
        let mut r = found.clone();
        r.marks = crate::remote_launch::RemoteMarks::Plain;
        Some(Box::new(r))
    }

    /// The panes of the window's tabs, in tab order.
    fn plugin_model_panes(&self) -> Vec<PaneId> {
        self.model
            .tabs()
            .iter()
            .flat_map(|t| t.tree().panes())
            .collect()
    }

    /// Notes the daemon's outcome of an intent a plugin's open sent
    /// (called with every update of the link, before the window's own
    /// handling, which still shows a refusal in the banner).
    fn plugin_open_outcome(&self, id: IntentId, outcome: &IntentOutcome) {
        let mut opening = lock_opening(&self.plugin.opening);
        let Some(p) = opening.iter_mut().find(|p| p.intent == id) else {
            return;
        };
        p.outcome = Some(match outcome {
            IntentOutcome::Applied { rev } => Ok(*rev),
            IntentOutcome::Failed(t) if !t.trim().is_empty() => {
                Err(clip_chars(t, MAX_OPEN_REASON_CHARS))
            }
            IntentOutcome::Forbidden => Err("this window may not change its session".into()),
            IntentOutcome::Limited => Err("too many changes at once; try again".into()),
            IntentOutcome::Stale => Err("the session changed before the pane opened".into()),
            IntentOutcome::Failed(_) | IntentOutcome::NeedsConfirm(_) => {
                Err(OPEN_NOT_OPENED.into())
            }
        });
    }

    /// Answers the plugins' opens a session window waits for: the new
    /// pane once the layout at the daemon's revision is in, the daemon's
    /// reason when it refused, and a sentence when the session ended or
    /// did not answer in time.
    fn plugin_opens_check(&mut self, host: &mut dyn Host, now: Instant) {
        let pending = std::mem::take(&mut *lock_opening(&self.plugin.opening));
        if pending.is_empty() {
            return;
        }
        let rev = self
            .session
            .as_ref()
            .filter(|s| s.end.is_none())
            .map(|s| s.rev);
        let panes = self.plugin_model_panes();
        let mut taken: Vec<PaneId> = Vec::new();
        let mut keep = Vec::new();
        let mut answers = Vec::new();
        for p in pending {
            let answer = match (&p.outcome, rev) {
                (_, None) => Some(Err(PaneOpenError::Other(OPEN_NO_SESSION.into()))),
                (Some(Err(why)), _) => Some(Err(PaneOpenError::Other(why.clone()))),
                (Some(Ok(at)), Some(rev)) if rev >= *at => Some(
                    panes
                        .iter()
                        .find(|q| !p.before.contains(q) && !taken.contains(q))
                        .copied()
                        .ok_or_else(|| PaneOpenError::Other(OPEN_NOT_OPENED.into())),
                ),
                _ if now >= p.until => Some(Err(PaneOpenError::Other(OPEN_NO_ANSWER.into()))),
                _ => None,
            };
            match answer {
                Some(r) => {
                    if let Ok(pane) = &r {
                        taken.push(*pane);
                    }
                    answers.push((p.plugin, p.token, r));
                }
                None => keep.push(p),
            }
        }
        for p in &mut keep {
            p.before.extend(taken.iter().copied());
        }
        if let Some(next) = keep.iter().map(|p| p.until).min() {
            host.schedule_wake(next);
        }
        lock_opening(&self.plugin.opening).extend(keep);
        for (plugin, token, r) in answers {
            self.process
                .with_plugin_bridge(|b| b.pane_opened(&plugin, token, r));
        }
    }

    /// `SendText` (spec 6.4): typed text is written literally; pasted text
    /// goes through the paste path (bracketed when the program asked), and
    /// text with a line break asks first when
    /// `clipboard.confirm_multiline_paste` is on and the program has not
    /// enabled bracketed paste, as a user's paste would.
    fn plugin_send_text(&mut self, host: &mut dyn Host, pane: PaneId, text: String, paste: bool) {
        if self.plugin_read_only() {
            // A read-only attachment takes no input from anyone (spec 7.3,
            // 10.1); refused before any prompt.
            self.plugin.refused_writes += 1;
            return;
        }
        let Some(st) = self.panes.get(&pane) else {
            return;
        };
        if st.exited.is_some() {
            return;
        }
        let text = crate::plugins::clip_to(&text, MAX_PLUGIN_TEXT);
        if paste && self.config.clipboard.confirm_multiline_paste && text.contains(['\n', '\r']) {
            let bracketed = st.pane.lock().input_modes().bracketed_paste;
            if !bracketed {
                let lines = text.lines().count();
                let id = PromptId(self.next_token);
                self.next_token += 1;
                let request = ConfirmRequest {
                    title: "Paste text from a plugin?".into(),
                    detail: format!(
                        "A plugin wants to paste {lines} lines into this pane. The program runs each line as it arrives."
                    ),
                    accept: "Paste".into(),
                    destructive: false,
                };
                if host.confirm(id, &request) {
                    self.closes.insert(id, Pending::PluginPaste { pane, text });
                }
                return;
            }
        }
        self.plugin_write(host, pane, &text, paste);
    }

    /// Writes a plugin's text to a pane and lights the pane's indicator.
    pub(super) fn plugin_write(
        &mut self,
        host: &mut dyn Host,
        pane: PaneId,
        text: &str,
        paste: bool,
    ) {
        if self.plugin_read_only() {
            // Also for a paste confirmed before the attachment became
            // read-only.
            self.plugin.refused_writes += 1;
            return;
        }
        if paste {
            self.paste(host, pane, text);
        } else if let Some(st) = self.panes.get(&pane) {
            st.write(text.as_bytes().to_vec());
        } else {
            return;
        }
        self.plugin.writes.insert(pane, Instant::now());
        host.request_redraw();
    }
}
