//! What a window says about this account's own session daemon on this
//! machine, and about this program's own file.
//!
//! - **An older daemon.** The link says the daemon's build stamp after
//!   every greeting ([`SessionLink::local_daemon`](crate::session::SessionLink::local_daemon));
//!   the window compares it with its own (`crabitty_brand::compare_builds`).
//!   An older or another build: one notice per daemon start in the process
//!   (the first window that hears of it), a bar with a button that updates
//!   the daemon by a hand-over on a worker thread
//!   ([`SessionConnector::update_daemon`](crate::session::SessionConnector::update_daemon):
//!   the connector runs its own session program with fixed arguments;
//!   nothing the daemon said goes into that command). A newer daemon: a
//!   notice that this window is the older one, with no button. When the
//!   daemon behind a bar that still shows is no longer an older one (it
//!   was updated from somewhere else), the bar goes.
//! - **The config file.** When the daemon says it could not read the
//!   config file, the window shows that sentence (as text, cleaned and
//!   bounded) once, and again when it changes; the settings model reads it
//!   through [`TerminalWindow::session_daemon_state`].
//! - **This program's file.** When an install replaced the program file
//!   since this program started, each window says so once when it opens.
//!
//! Only a session window of this machine's own daemon of this account
//! hears of a daemon here: never one over SSH, a paired device's, another
//! account's or a tmux session.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

use crabitty_brand::{BINARY_NAME, BuildOrder, PRODUCT_NAME, VERSION_TEXT, compare_builds};

use super::super::{BannerKind, TerminalWindow};
use crate::session::{LocalDaemon, UPDATE_NO_PROGRAM, UPDATE_UNAVAILABLE};
use crate::{Host, PromptId};

/// The older daemon's notice: the bar's one line.
pub(crate) const DAEMON_OLDER: &str =
    "The session daemon is from an older build. Update it now? Your sessions keep running.";

/// The bar's button that updates the daemon.
pub(crate) const UPDATE_NOW: &str = "Update now";

/// The bar's button that leaves it.
pub(crate) const NOT_NOW: &str = "Not now";

/// Said while the update runs.
pub(crate) const UPDATING: &str = "Updating the session daemon\u{2026}";

/// Said when the update worked.
pub(crate) const UPDATED: &str = "Session daemon updated.";

/// The most characters of a sentence of the daemon or of the update shown.
pub(crate) const SENTENCE_MAX: usize = 1000;

/// Daemon starts remembered as noticed (bounded; the oldest goes).
const NOTICED_MAX: usize = 64;

/// The daemon starts (epoch and build) some window of this process gave
/// its notice for: one notice per daemon start, not one per window.
static NOTICED: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());

/// Said by a window whose build is older than the daemon's.
pub(crate) fn window_older() -> String {
    format!(
        "This window is from an older build than the session daemon. Restart {PRODUCT_NAME} to \
         use the update."
    )
}

/// Said by a window whose program file was replaced by an install.
pub(crate) fn program_replaced() -> String {
    format!("Restart {PRODUCT_NAME} to use the update.")
}

/// The older daemon's notice where the shell shows no bar.
pub(crate) fn daemon_older_no_bar() -> String {
    format!(
        "The session daemon is from an older build. To update it while your sessions keep \
         running, run `{BINARY_NAME} sessiond --upgrade` in a terminal."
    )
}

/// What a person can do when the running daemon cannot be updated while
/// it runs: stop it themselves (quitting the application does not stop a
/// daemon that keeps sessions); the next window starts the installed one.
pub(crate) fn restart_advice() -> String {
    format!(
        "To restart the daemon, run `{BINARY_NAME} kill-server` in a terminal, then open a new \
         window. This ends every session of the daemon."
    )
}

/// The refusals after which restarting the daemon is the only way: a
/// daemon that takes no update request, or not this one, and the window
/// that cannot run the update at all.
const RESTART_ONLY: [&str; 5] = [
    "no running daemon accepts upgrades",
    "not an upgrade request of this version",
    "the daemon closed the request without an answer",
    UPDATE_UNAVAILABLE,
    UPDATE_NO_PROGRAM,
];

/// Whether this window is the first of the process to hear of the daemon
/// start `(epoch, version)`; remembers it.
fn first_notice(epoch: u64, version: &str) -> bool {
    let mut n = NOTICED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if n.iter().any(|(e, v)| *e == epoch && v == version) {
        return false;
    }
    if n.len() >= NOTICED_MAX {
        n.remove(0);
    }
    n.push((epoch, version.to_owned()));
    true
}

/// A sentence of the daemon or of the update as the window shows it: text
/// only, without control or direction characters, at most
/// [`SENTENCE_MAX`] characters.
pub(crate) fn shown(text: &str) -> String {
    crate::notify::sanitize(text, SENTENCE_MAX)
}

/// What the window says when the update did not happen: the refusal as it
/// came (the session program's sentences end with a full stop, or start
/// with a capital; a fragment is put into a sentence), and where
/// restarting the daemon is the only way, how.
pub(crate) fn update_refusal_text(why: &str) -> String {
    let why = shown(why);
    let whole =
        why.ends_with(['.', '!', '?']) || why.chars().next().is_some_and(char::is_uppercase);
    let mut s = if why.is_empty() {
        "The session daemon was not updated.".to_owned()
    } else if whole {
        why.clone()
    } else {
        format!("The session daemon was not updated: {why}")
    };
    if !s.ends_with(['.', '!', '?']) {
        s.push('.');
    }
    if RESTART_ONLY.iter().any(|w| why.contains(w)) {
        s.push(' ');
        s.push_str(&restart_advice());
    }
    s
}

/// What runs the update (tests give their own).
type Updater = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;

/// The window's part of this module.
#[derive(Default)]
pub(in crate::window) struct DaemonUi {
    /// The bar of the older daemon's notice, while it shows.
    offer: Option<PromptId>,
    /// The update running on its worker thread.
    updating: Option<Receiver<Result<String, String>>>,
    /// The daemon's sentence on the config file this window showed last.
    problem: Option<String>,
    /// Whether the program file was looked at (once per window).
    program_checked: bool,
    /// Runs the update instead of the installed connector: only tests
    /// set it.
    pub(super) updater: Option<Updater>,
    /// Whether the program file counts as replaced instead of looking:
    /// only tests set it.
    pub(super) program_replaced: Option<bool>,
    /// This window's build stamp instead of `VERSION_TEXT`: only tests set
    /// it (a build from a tree without its history has no time, and then
    /// no daemon counts as newer).
    pub(super) ours: Option<String>,
}

impl DaemonUi {
    /// This window's build stamp.
    fn ours(&self) -> &str {
        self.ours.as_deref().unwrap_or(VERSION_TEXT)
    }
}

impl TerminalWindow {
    /// The session daemon as the window last heard it, for the settings
    /// model: how its build stands to this window's, and its sentence on
    /// the config file (`None`: it could read it, it did not say yet, or it
    /// is too old to say). `None` for a window that is not a session window
    /// of this account's own daemon on this machine, and before its link
    /// said.
    pub fn session_daemon_state(&self) -> Option<(BuildOrder, Option<String>)> {
        if !self.session_of_this_machine() {
            return None;
        }
        let d = self.session.as_ref()?.daemon.as_ref()?;
        Some((
            compare_builds(self.sessions_ui.daemon.ours(), &d.version),
            d.config_problem.as_deref().map(shown),
        ))
    }

    /// The problems in the notification rules, channels and triggers of
    /// this window's config file (`[notify]`), one sentence each, as the
    /// local event bus notes them when it starts; empty without a bus or
    /// without a problem. For the settings model's rows of rules, channels
    /// and triggers.
    pub fn notify_problems(&self) -> Vec<String> {
        crate::notify::local_events()
            .map(|e| e.notify_problems(&self.file_config))
            .unwrap_or_default()
    }

    /// The link said something new of the daemon (`None`: nothing, or not
    /// a daemon of this machine). Gives the older or newer build's notice
    /// once per daemon start, and the config file's sentence when it
    /// changed. Returns whether to redraw.
    pub(in crate::window) fn daemon_learned(
        &mut self,
        host: &mut dyn Host,
        d: Option<LocalDaemon>,
    ) -> bool {
        let Some(d) = d else {
            return false;
        };
        if !self.session_of_this_machine() {
            return false;
        }
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        if s.daemon.as_ref() == Some(&d) {
            return false;
        }
        let old = s.daemon.replace(d.clone());
        let mut redraw = false;
        // The daemon is no longer one to update (it was updated from
        // somewhere else: the command, an install): the bar that offers
        // the update goes.
        if let Some(id) = self.sessions_ui.daemon.offer
            && matches!(
                compare_builds(self.sessions_ui.daemon.ours(), &d.version),
                BuildOrder::Same | BuildOrder::TheirsNewer
            )
        {
            self.sessions_ui.daemon.offer = None;
            host.hide_offer(id);
            redraw = true;
        }
        if old
            .as_ref()
            .is_none_or(|o| o.epoch != d.epoch || o.version != d.version)
        {
            redraw |= self.daemon_build_notice(host, &d);
        }
        match d.config_problem.as_deref().map(shown) {
            Some(p) if self.sessions_ui.daemon.problem.as_ref() != Some(&p) => {
                self.sessions_ui.daemon.problem = Some(p.clone());
                self.show_banner(p, BannerKind::Warning);
                redraw = true;
            }
            Some(_) => {}
            None => self.sessions_ui.daemon.problem = None,
        }
        if redraw {
            host.request_redraw();
        }
        redraw
    }

    /// The notice for a daemon start of another build than this window's,
    /// once per daemon start in the process.
    fn daemon_build_notice(&mut self, host: &mut dyn Host, d: &LocalDaemon) -> bool {
        let order = compare_builds(self.sessions_ui.daemon.ours(), &d.version);
        if order == BuildOrder::Same || !first_notice(d.epoch, &d.version) {
            return false;
        }
        if order == BuildOrder::TheirsNewer {
            self.show_banner(window_older(), BannerKind::Warning);
            return true;
        }
        let id = PromptId(self.next_token);
        self.next_token += 1;
        let lines = [DAEMON_OLDER.to_owned()];
        let buttons = [UPDATE_NOW.to_owned(), NOT_NOW.to_owned()];
        if host.show_offer(id, &lines, &buttons) {
            self.sessions_ui.daemon.offer = Some(id);
        } else {
            self.show_banner(daemon_older_no_bar(), BannerKind::Warning);
        }
        true
    }

    /// The shell's answer to a bar: `true` when it was the older daemon's
    /// notice (its first button starts the update), `false` for any other
    /// bar.
    pub(in crate::window) fn daemon_offer_answered(
        &mut self,
        host: &mut dyn Host,
        id: PromptId,
        button: Option<usize>,
    ) -> bool {
        if self.sessions_ui.daemon.offer != Some(id) {
            return false;
        }
        self.sessions_ui.daemon.offer = None;
        if button == Some(0) {
            self.start_daemon_update(host);
        }
        true
    }

    /// Runs the update on a worker thread (one at a time); the answer
    /// wakes the window.
    fn start_daemon_update(&mut self, host: &mut dyn Host) {
        if self.sessions_ui.daemon.updating.is_some() {
            return;
        }
        let connector = crate::instance::session_connector();
        let given = self.sessions_ui.daemon.updater.clone();
        let run = move || -> Result<String, String> {
            match (given, connector) {
                (Some(u), _) => u(),
                (None, Some(c)) => c.update_daemon(),
                (None, None) => Err(UPDATE_UNAVAILABLE.to_owned()),
            }
        };
        let (tx, rx) = mpsc::channel();
        let waker = self.pane().waker().clone();
        let spawned = std::thread::Builder::new()
            .name("daemon-update".into())
            .spawn(move || {
                let _ = tx.send(run());
                waker.wake();
            });
        match spawned {
            Ok(_) => {
                self.sessions_ui.daemon.updating = Some(rx);
                self.show_banner(UPDATING.to_owned(), BannerKind::Warning);
            }
            Err(e) => self.show_banner(update_refusal_text(&e.to_string()), BannerKind::Warning),
        }
        host.request_redraw();
    }

    /// Takes the update's answer once it came; returns whether to redraw.
    pub(in crate::window) fn daemon_update_wake(&mut self, host: &mut dyn Host) -> bool {
        let Some(rx) = self.sessions_ui.daemon.updating.take() else {
            return false;
        };
        let r = match rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => {
                self.sessions_ui.daemon.updating = Some(rx);
                return false;
            }
            Err(TryRecvError::Disconnected) => Err("the update stopped without an answer".into()),
        };
        let text = match r {
            Ok(_) => UPDATED.to_owned(),
            Err(why) => update_refusal_text(&why),
        };
        self.show_banner(text, BannerKind::Warning);
        host.request_redraw();
        true
    }

    /// When the window opens (after its first frame), once: whether an
    /// install replaced this program's file since it started.
    pub(in crate::window) fn check_program_replaced(&mut self) {
        if std::mem::replace(&mut self.sessions_ui.daemon.program_checked, true) {
            return;
        }
        let replaced = self
            .sessions_ui
            .daemon
            .program_replaced
            .unwrap_or_else(crate::session::program_file::replaced_since_start);
        if replaced {
            self.show_banner(program_replaced(), BannerKind::Warning);
        }
    }

    /// A reload reached this window: the session connector's next
    /// connection reads `[session]` from it.
    pub(in crate::window) fn session_config_reloaded(&self) {
        if let Some(c) = crate::instance::session_connector() {
            c.configure(&self.file_config);
        }
    }
}
