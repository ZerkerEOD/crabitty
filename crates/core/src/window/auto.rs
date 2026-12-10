//! A window that is a session only because new windows are kept running
//! (`[sessiond] default_persistent`; `SessionWindow::auto`): the person
//! did not ask for a session, so the window behaves as an ordinary window
//! wherever a session would behave differently.
//!
//! - **Never a dead window.** When the session cannot be made (the
//!   session daemon does not start, refuses, or is too old)
//!   the window becomes an ordinary window with its first shell running
//!   and one notice that says why ([`TerminalWindow::fall_back_to_plain`]).
//!   A session the person asked for keeps its banner instead.
//! - **The last shell exits.** The session's end does what `shell.on_exit`
//!   does in an ordinary window: close, hold, or hold on an error.
//! - **Closing while nothing runs** follows `sessions.on_idle_close`
//!   (`close`), as long as the session is still the window's own: the
//!   window records here when it stopped being so ([`Kept`]).
//! - **A tab leaves.** A tab of any session window moves to a new window
//!   as a session of its own (`BreakTab`); the new window attaches to it.

use crabitty_config::model::OnExit;
use crabitty_pty::ExitStatus;

use super::session::{SessionEnd, SessionView};
use super::{BannerKind, TerminalWindow};
use crate::Host;
use crate::action::ActionError;
use crate::instance::{Birth, PaneRequest, WindowRequest, window_birth};
use crate::layout::TabId;
use crate::session::{BrokenTab, ConnectionState, LayoutSession, SessionLink};
use crate::window_registry::{WindowKind, WindowRecord};

/// Why a session window's session is not ended when the window closes
/// while nothing runs in it: the session is the person's, not only the
/// window's. Once set it stays for the window's life (reconnects
/// included). When it is lost with the window, any later window reaches
/// the session by its name, and such a window never ends it this way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
    /// The person asked for this session: by its name, a profile that
    /// keeps its windows, the session picker, a restore of a window that
    /// showed a session by name (`WindowKind::Session`), a layout that
    /// names it, or another program.
    AskedFor,
    /// The session was renamed while the window showed it.
    Renamed,
    /// The person detached the window from it by hand.
    Detached,
    /// A restored window attached a session that is not the one its
    /// record named (another id, or the same id made at another time):
    /// it may be someone else's.
    Stranger,
}

/// What an `auto` window starts as an ordinary window when its session
/// cannot be made.
#[derive(Debug)]
pub(super) enum Fallback {
    /// The first pane of the request the window was opened for.
    First(Box<WindowRequest>),
    /// The window a record describes (a restored window), built as a
    /// plain window is restored. `preludes`: what its panes were to show
    /// above their prompts in the session (the record's pane id and the
    /// bytes: kept text taken from its files already, and the lines about
    /// a program or a folder), shown in their place; empty: the window is
    /// restored as any plain window is, its kept text read from its files.
    Record {
        /// The record.
        record: Box<WindowRecord>,
        /// What each pane shows first, by the record's pane id.
        preludes: Vec<(u64, Vec<u8>)>,
    },
}

/// The sentence shown when a tab of a session window cannot move to a new
/// window (the link cannot ask for it), and for a tab moved between two
/// windows that both show sessions, which is not done.
pub const SESSION_TAB_MOVE_REFUSED: &str = "a session window's tabs cannot move to another window";

/// Why a window that was to be a session is an ordinary window, as a
/// person can meet it ([`fell_back_reason`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FellBack {
    /// The session daemon is not running and could not be
    /// started, or stopped while it started.
    NotStarted,
    /// The service that runs is older than this window: it cannot take a
    /// window's environment or layout.
    Older,
    /// The service that runs speaks another version of the protocol (or
    /// keeps its saved state in a newer one).
    OtherVersion,
    /// The service refused the window.
    Refused,
    /// A folder (or the socket) the service is reached through is not
    /// safe to use: the path, cleaned for showing.
    Unsafe(String),
    /// Anything else: the reason as it came, cleaned for showing.
    Other(String),
}

/// The words the link and the connector use for the reasons
/// [`fell_back_reason`] maps; a test of the GUI crate checks them against
/// the client's own texts.
const UNSAFE_PATH: &str = "refusing unsafe path ";
const NOT_RUNNING: &str = "the session daemon is not running";
const STOPPED_STARTING: &str = "the session daemon stopped while starting";
const OLDER: &str = "the session daemon is older";
const REFUSED: &str = "the session daemon refused";
const NO_COMMON_VERSION: &str = "no common protocol version";
const SAVED_STATE_NEWER: &str = "saved-state version of the session daemon is newer";

/// The words of the client's refusal to ask a service that cannot show a
/// restored window's kept text (`window_session::NO_KEPT_TEXT`); a test
/// of the GUI crate checks them against the client's own text.
const NO_KEPT_TEXT: &str = "cannot show a restored window's kept text";

/// Whether a window that was to be a session becomes an ordinary window
/// without a notice when the reason is `why`: a restored window whose
/// kept text the running service cannot show stays ordinary, as such a
/// window always did, so that its text is shown.
#[must_use]
pub fn fell_back_quietly(why: &str) -> bool {
    why.contains(NO_KEPT_TEXT)
}

/// Which of the reasons a person can meet `why` (the link's or the
/// connector's text of the failure) is. The transport's own text is kept
/// only when it is none of them.
#[must_use]
pub fn fell_back_reason(why: &str) -> FellBack {
    let why = crate::notify::sanitize(why.trim(), 300);
    if let Some(at) = why.find(UNSAFE_PATH) {
        let path = why[at + UNSAFE_PATH.len()..].trim().trim_end_matches('.');
        return FellBack::Unsafe(path.to_owned());
    }
    if why.contains(NOT_RUNNING) || why.contains(STOPPED_STARTING) {
        return FellBack::NotStarted;
    }
    if why.contains(OLDER) {
        return FellBack::Older;
    }
    if why.contains(REFUSED) {
        if why.contains(NO_COMMON_VERSION) || why.contains(SAVED_STATE_NEWER) {
            return FellBack::OtherVersion;
        }
        return FellBack::Refused;
    }
    if why.starts_with("Forbidden:") {
        return FellBack::Refused;
    }
    FellBack::Other(why.trim_end_matches('.').to_owned())
}

/// The second sentence of every notice of [`fell_back_text`].
const ORDINARY: &str = "This window is an ordinary window: closing it ends its programs.";

/// The notice of a window that was to be a session and is an ordinary
/// window: why, in plain words where the reason is one a person can meet
/// ([`fell_back_reason`]), and what that means for closing it.
#[must_use]
pub fn fell_back_text(why: &str) -> String {
    let first = match fell_back_reason(why) {
        FellBack::NotStarted => "The session daemon could not be started.".to_owned(),
        FellBack::Older => "The session daemon that is running is older than this window and \
             cannot keep it."
            .to_owned(),
        FellBack::OtherVersion => {
            "The session daemon that is running is a different version from this \
             window and cannot keep it."
                .to_owned()
        }
        FellBack::Refused => "The session daemon refused to keep this window.".to_owned(),
        FellBack::Unsafe(path) => format!(
            "The session daemon was not used because {path} is not safe: it must be \
             a folder of your own that other users cannot open."
        ),
        FellBack::Other(why) => {
            format!("The session daemon could not keep this window ({why}).")
        }
    };
    format!("{first} {ORDINARY}")
}

/// Notes the session's name from a layout: the first one is the name it
/// was made with; another one later means it was renamed, and it is the
/// window's own no longer.
pub(super) fn note_name(s: &mut SessionView, name: &str) {
    if !s.auto {
        return;
    }
    match &s.made_as {
        None => s.made_as = Some(name.to_owned()),
        Some(first) if first != name => {
            s.kept.get_or_insert(Kept::Renamed);
        }
        Some(_) => {}
    }
}

impl TerminalWindow {
    /// Binds this window to a session as [`attach_session`] does, for
    /// `request`: what it attached for (the overview's daemon and focus),
    /// and whether the window is a session only because new windows are
    /// kept running (`request.session.auto`). For such a window the
    /// request is kept: it is what the window starts when the session
    /// cannot be made.
    ///
    /// [`attach_session`]: Self::attach_session
    pub fn attach_session_for(
        &mut self,
        host: &mut dyn Host,
        link: Box<dyn SessionLink>,
        request: &WindowRequest,
    ) {
        self.attach_session(host, link);
        let auto = request.session.as_ref().is_some_and(|w| w.auto);
        if let Some(s) = self.session.as_mut() {
            s.focus_hint = request
                .session
                .as_ref()
                .and_then(|w| w.focus.as_deref().copied());
            s.target = request.session.clone();
            s.auto = auto;
            s.kept = (!auto).then_some(Kept::AskedFor);
            // Only a session the window was to make falls back to its
            // first shell: one that exists already (a tab that moved out)
            // keeps its banner, so that it can be found.
            let new = request.session.as_ref().is_some_and(|w| w.new);
            s.fallback = (auto && new).then(|| Fallback::First(Box::new(request.clone())));
        }
        if auto {
            self.record_sync();
        }
    }

    /// Whether this window shows a session only because new windows are
    /// kept running, and the session is still the window's own (no
    /// [`Kept`] reason). `false` for an ordinary window.
    #[must_use]
    pub fn session_auto(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.auto && s.kept.is_none())
    }

    /// Why this window's session is kept when the window closes while
    /// nothing runs in it; `None` while it is the window's own, and for an
    /// ordinary window.
    #[must_use]
    pub fn session_kept(&self) -> Option<Kept> {
        self.session.as_ref().and_then(|s| s.kept)
    }

    /// Records that the session is the person's from now on. The first
    /// reason stays.
    pub(super) fn keep_session(&mut self, why: Kept) {
        if let Some(s) = self.session.as_mut() {
            s.kept.get_or_insert(why);
        }
    }

    /// The link said which session the window shows ([`SessionLink::made`]):
    /// a restored window that expected another one (its record's) keeps the
    /// session as not its own, so that closing the window never ends it.
    pub(super) fn session_made_learned(&mut self) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if let (Some(expect), Some(made)) = (s.expect, s.made)
            && expect != made
        {
            s.kept.get_or_insert(Kept::Stranger);
        }
    }

    /// Why this window became an ordinary window in place of a session, in
    /// the words of the link or the connector (cleaned): the notice gives
    /// the reason in plain words, this keeps the words for logs and tests.
    /// `None` for a window that did not fall back.
    #[must_use]
    pub fn fell_back_why(&self) -> Option<&str> {
        self.fell_back_why.as_deref()
    }

    /// Makes an `auto` window whose session could not be made an ordinary
    /// window: the link is let go, the window's first pane starts here as
    /// its request asked (profile, folder, command), and one notice says
    /// why. `false`, and no change, for any other window: an ordinary one,
    /// a session the person asked for (it keeps its banner), or an `auto`
    /// session that was made (its first layout arrived) or whose link has
    /// not closed. Called by the window itself after each wake.
    pub fn fall_back_to_plain(&mut self, host: &mut dyn Host) -> bool {
        let Some(s) = self.session.as_ref() else {
            return false;
        };
        if !s.auto || s.laid_out || s.fallback.is_none() {
            return false;
        }
        let why = match (&s.end, &s.info.state) {
            (Some(SessionEnd::Closed(why)), _) | (None, ConnectionState::Closed(why)) => {
                why.clone()
            }
            _ => return false,
        };
        self.fell_back_why = Some(crate::notify::sanitize(&why, 300));
        let mut fallback = None;
        if let Some(mut s) = self.session.take() {
            fallback = s.fallback.take();
            s.link.detach();
        }
        self.session_state_banner_shown = false;
        self.banner = None;
        self.sync_plugin_session();
        let request = match fallback {
            // A restored window: built as a plain window is restored.
            Some(Fallback::Record { record, preludes })
                if self.restore_plain_with(
                    host,
                    &record,
                    (!preludes.is_empty()).then_some(preludes.as_slice()),
                ) =>
            {
                if !fell_back_quietly(&why) {
                    self.show_banner(fell_back_text(&why), BannerKind::Error);
                }
                host.request_redraw();
                return true;
            }
            Some(Fallback::First(request)) => *request,
            _ => WindowRequest::default(),
        };
        let (profile, config) = self
            .profile_config(request.profile.as_deref())
            .or_else(|_| self.profile_config(None))
            .unwrap_or_else(|_| (None, self.config.clone()));
        let req = PaneRequest {
            profile,
            config,
            command: request.command.clone(),
            working_directory: request.working_directory.clone(),
            size: self.new_tab_size(),
            notes: Vec::new(),
            restored_text: Vec::new(),
            remote: None,
        };
        let waker = self.pane().waker().clone();
        let pane = match self.spawn(&req) {
            Ok(p) => p,
            Err(e) => super::restored::unstarted(&req, &e, waker),
        };
        // The window shows its one placeholder pane: the shell takes its
        // place.
        let id = self.focused_pane();
        if let Some(old) = self.panes.remove(&id) {
            old.pane.terminate();
        }
        self.place_pane(id, pane, &req);
        self.show_banner(fell_back_text(&why), BannerKind::Error);
        if self.focused {
            self.send_focus(id, true);
        }
        self.chrome_update(host);
        self.record_window();
        host.request_redraw();
        true
    }

    /// Binds this window to the living session a restored window had as
    /// its own (`request` from [`Birth::RestoreOwn`]), as
    /// [`open_session_window`](Self::open_session_window) does; when that
    /// attach fails before the first layout, the window becomes the plain
    /// window `record` describes, with the notice of
    /// [`fall_back_to_plain`](Self::fall_back_to_plain). The record's stamp
    /// is the session the window expects: when the link says it attached
    /// another ([`SessionLink::made`]), or the record has none, the session
    /// is not the window's own ([`Kept::Stranger`]) and closing the window
    /// never ends it.
    pub fn open_restored_session(
        &mut self,
        host: &mut dyn Host,
        request: &WindowRequest,
        record: &WindowRecord,
    ) {
        self.open_session_window(host, request);
        self.restored_from(record);
    }

    /// What a window attached to its own session again keeps of `record`:
    /// the plain window to fall back to, and the session it expects. A
    /// record without its stamp is never attached as the window's own
    /// (`window_restore::own_session`); one that got here all the same is
    /// not the window's own either.
    pub(super) fn restored_from(&mut self, record: &WindowRecord) {
        if let Some(s) = self.session.as_mut()
            && s.auto
        {
            s.fallback = Some(Fallback::Record {
                record: Box::new(record.clone()),
                preludes: Vec::new(),
            });
            match &record.kind {
                WindowKind::DefaultSession {
                    stamp: Some(stamp), ..
                } => s.expect = Some(*stamp),
                _ => {
                    s.kept.get_or_insert(Kept::Stranger);
                }
            }
        }
        self.session_made_learned();
    }

    /// Binds this window, built around a
    /// [`session_placeholder`](Self::session_placeholder) pane, to a new
    /// session of the local service made from a whole layout
    /// (`NewSessionLayout` through [`crate::session::SessionConnector::attach_layout`]):
    /// a restored window or a layout file's window with every tab and
    /// split at once. `auto`: the window is a session only because new
    /// windows are kept running ([`window_birth`] said so); when the
    /// session cannot be made, such a window becomes the plain window
    /// `record` describes (or a window of one shell without a record),
    /// with the notice of [`fall_back_to_plain`](Self::fall_back_to_plain).
    pub fn open_layout_session(
        &mut self,
        host: &mut dyn Host,
        mut session: LayoutSession,
        auto: bool,
        record: Option<&WindowRecord>,
    ) {
        // A pane whose saved profile or program is a connection a plugin
        // contributes starts as it, with its facts and without command
        // marks (as a plain window's restored pane does).
        session.remotes = self.layout_remotes(&session.launches);
        let request = WindowRequest {
            session: Some(crate::launch::SessionWindow {
                session: session.name.clone(),
                new: true,
                auto,
                ..crate::launch::SessionWindow::default()
            }),
            ..WindowRequest::default()
        };
        // What the panes were to show goes back to them in an ordinary
        // window: kept text is read from its file only once.
        let preludes: Vec<(u64, Vec<u8>)> = session
            .layout
            .panes
            .iter()
            .zip(&session.preludes)
            .map(|(f, b)| (f.pane.0, b.clone()))
            .collect();
        let waker = self.pane().waker().clone();
        let link = match crate::instance::session_connector() {
            Some(c) => c.attach_layout(session, waker),
            None => Err("sessions are not available in this build".into()),
        };
        let link: Box<dyn SessionLink> = match link {
            Ok(l) => l,
            Err(why) => Box::new(super::session::FailedLink::new(&request, why)),
        };
        self.attach_session_for(host, link, &request);
        if let (true, Some(record), Some(s)) = (auto, record, self.session.as_mut()) {
            s.fallback = Some(Fallback::Record {
                record: Box::new(record.clone()),
                preludes,
            });
        }
    }

    /// The connections of a session layout's panes: `(i, facts)` for each
    /// launch whose profile, or whose exact program, is a connection a
    /// plugin contributes ([`restored_remote`](Self::restored_remote)),
    /// without command marks.
    pub(super) fn layout_remotes(
        &self,
        launches: &[crabitty_session_proto::intent::Launch],
    ) -> Vec<(u32, crabitty_session_proto::remote::RemoteSpawn)> {
        launches
            .iter()
            .enumerate()
            .filter_map(|(i, l)| {
                let argv: Vec<std::ffi::OsString> = l
                    .argv
                    .iter()
                    .flatten()
                    .map(std::ffi::OsString::from)
                    .collect();
                let r = self.restored_remote(l.profile.as_deref(), &argv)?;
                Some((u32::try_from(i).ok()?, crate::launch::remote_to_wire(&r)))
            })
            .collect()
    }

    /// The new session a restored window becomes ([`open_layout_session`]):
    /// its tabs and splits, each pane with its profile and folder checked
    /// again now as a restore of a plain window checks them, never a
    /// command. The session is named after the window (a window that was a
    /// session: after that session), the next free name when it is taken.
    /// `None` for a record that is neither a plain window nor one that was
    /// a session only because new windows were kept running, or that does
    /// not hold together. What a restored plain window shows above a
    /// pane's prompt travels with it (`LayoutSession::preludes`): its kept
    /// text, taken from its file here (which removes the file, as a restore
    /// of a plain window does), and the lines about a program that is not
    /// started again or a folder that is gone.
    ///
    /// [`open_layout_session`]: Self::open_layout_session
    #[must_use]
    pub fn layout_session_of(&self, record: &WindowRecord) -> Option<LayoutSession> {
        let (name, layout, records) = match &record.kind {
            WindowKind::Plain {
                name,
                layout,
                panes,
            } => (name, layout, panes),
            WindowKind::DefaultSession {
                session,
                layout,
                panes,
                ..
            } => (session, layout, panes),
            _ => return None,
        };
        if !crate::window_restore::holds_together(layout, records) {
            return None;
        }
        let detected = self.process.detected();
        let home = super::actions::home_dir();
        let starts = layout
            .panes
            .iter()
            .map(|f| {
                let r = records.iter().find(|r| r.pane == f.pane.0)?;
                Some(crate::window_restore::pane_start(
                    r,
                    &|n| crate::profile::exists(&self.config, n, &detected),
                    &crate::instance::working_directory_is_acceptable,
                    home.as_deref(),
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        // Taken only once the record is known to hold together.
        let kept = self.process.kept_text();
        let mut kept_text = false;
        let mut launches = Vec::with_capacity(starts.len());
        let mut preludes = Vec::with_capacity(starts.len());
        for (f, start) in layout.panes.iter().zip(starts) {
            let mut prelude = kept.take(record, f.pane.0);
            kept_text |= !prelude.is_empty();
            prelude.extend_from_slice(&crate::window_restore::notes_prelude(&start.notes));
            preludes.push(prelude);
            launches.push(crabitty_session_proto::intent::Launch {
                profile: start.profile,
                cwd: start
                    .folder
                    .and_then(|p| p.into_os_string().into_string().ok()),
                argv: None,
            });
        }
        Some(LayoutSession {
            layout: layout.clone(),
            launches,
            name: Some(name.clone()),
            free_name: true,
            preludes,
            kept_text,
            // Named when the window opens it (`open_layout_session`).
            remotes: Vec::new(),
        })
    }

    /// The session of an `auto` window ended (its last shell exited, or it
    /// was ended from elsewhere): as an ordinary window does when its last
    /// shell exits, by `shell.on_exit`. A window that is closing because it
    /// ended its session closes by that path; a session the person asked
    /// for keeps "The session ended".
    pub(super) fn auto_ended(&mut self, host: &mut dyn Host, code: Option<i32>) {
        if self.closing_ends_session() {
            return;
        }
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if !s.auto {
            return;
        }
        let status = code.map(|c| ExitStatus {
            code: Some(c),
            signal: None,
        });
        let close = match self.config.shell.on_exit {
            OnExit::Close => true,
            OnExit::Hold => false,
            OnExit::HoldOnError => code == Some(0),
        };
        if close {
            host.close(status);
            return;
        }
        s.held = Some(status);
        let focused = self.focused_pane();
        if let Some(st) = self.panes.get_mut(&focused) {
            st.exit_banner = Some(super::events::exit_text(status));
        }
    }

    /// An `auto` window that holds after its session ended: the status it
    /// ended with, for the key that closes the window.
    pub(super) fn session_held(&self) -> Option<Option<ExitStatus>> {
        self.session.as_ref().and_then(|s| s.held)
    }

    /// `move_tab_to_new_window` in a session window: the selected tab
    /// leaves the session for a session of its own, which a new window
    /// shows ([`move_tab_out_of_session`](Self::move_tab_out_of_session)).
    pub(super) fn break_tab_out(&mut self, host: &mut dyn Host) -> Result<(), ActionError> {
        let tab = self.active_tab();
        self.move_tab_out_of_session(host, tab)
    }

    /// A tab of this session window moves to a new window: the service
    /// makes it a session of its own (its programs keep running), named as
    /// a new window's session is ([`crate::instance::session_stem`] and the
    /// first free number), and once it says which, the window asks the
    /// shell for a new window attached to it ([`Host::request_window`]). The new session is the new
    /// window's own when this window's session was its own.
    ///
    /// # Errors
    /// Not a session window, one tab only, a tab that is not this
    /// window's, or a link that cannot ask (an older service, a read-only
    /// window, another account's session, a link that ended):
    /// [`SESSION_TAB_MOVE_REFUSED`] for the last.
    pub fn move_tab_out_of_session(
        &mut self,
        host: &mut dyn Host,
        tab: TabId,
    ) -> Result<(), ActionError> {
        let Some(s) = self.session.as_ref() else {
            return Err(ActionError::Unavailable(
                "this window does not show a session",
            ));
        };
        if self.model.len() < 2 {
            return Err(ActionError::Unavailable("the window has one tab"));
        }
        if self.model.index_of(tab).is_none() {
            return Err(ActionError::Unavailable("the tab is not in this window"));
        }
        let stem = crate::instance::session_stem(&self.config);
        if s.end.is_some() || !s.link.break_tab(tab, &stem) {
            return Err(ActionError::Unavailable(SESSION_TAB_MOVE_REFUSED));
        }
        host.request_redraw();
        Ok(())
    }

    /// The service's answer to a tab that left the session: a new window
    /// attached to the new session, or a banner that says why not. A tab
    /// this window detached (`detach_tab`, the tab's Detach) gets no
    /// window: a toast says where it went (`close`).
    pub(super) fn tab_broken(
        &mut self,
        host: &mut dyn Host,
        tab: TabId,
        result: Result<BrokenTab, String>,
    ) -> bool {
        if self.tab_detach_awaited(tab) {
            self.tab_detach_answered(host, tab, result, std::time::Instant::now());
            return true;
        }
        match result {
            Ok(b) => {
                let (target, own) = match self.session.as_ref() {
                    Some(s) => (
                        s.target.clone().unwrap_or_default(),
                        s.auto && s.kept.is_none(),
                    ),
                    None => Default::default(),
                };
                // Only a session of this computer's service is a window's
                // own: elsewhere there is no ordinary window to fall back
                // to.
                let local = target.host.is_none() && target.paired.is_none() && target.of.is_none();
                let mut w = window_birth(
                    &self.config,
                    &Birth::TabMove {
                        from_session: Some(own && local),
                    },
                )
                .unwrap_or_default();
                w.host = target.host;
                w.paired = target.paired;
                w.via = target.via;
                w.session = Some(format!("${}", b.session.0));
                w.new = false;
                host.request_window(WindowRequest {
                    session: Some(w),
                    ..WindowRequest::default()
                });
            }
            Err(why) => {
                let why = why.trim().trim_end_matches('.').to_owned();
                self.show_banner(
                    format!("The tab could not move to a new window: {why}."),
                    BannerKind::Warning,
                );
            }
        }
        host.request_redraw();
        true
    }
}

#[cfg(test)]
#[path = "auto_tests.rs"]
mod tests;
