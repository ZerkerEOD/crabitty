//! The attach UI (`docs/specs/remote-sessions.md` 10.1, 10.2): the
//! palette's "Sessions: attach…", "Sessions: new…" and "Sessions on
//! host…", the session picker, the `<scheme>://session/<alias>` link and
//! the reattach banner. The local picker also lists the daemons this
//! desktop paired with (supporter-services 6.5, 15 "Connect"; the local
//! daemon's `KnownDaemons`) with their paths; picking one lists its
//! sessions through the local daemon's `Dial`, and a daemon whose key
//! changed offers only "pair again" (7.7). On Linux the local picker
//! also has "Sessions of another account…" (session sharing): it asks for
//! the account, lists what that account shares with this one through its
//! shared socket, and a pick opens a window as a guest. Every way that
//! fails before the other daemon answers is one sentence.
//!
//! Listing a daemon's sessions blocks (a socket, or `ssh` with its
//! prompts), so it runs on a thread through the installed connector
//! ([`crate::instance::session_connector`]); the answer wakes the window,
//! which then shows the picker. Picking a session asks the shell for a new
//! session window ([`Host::request_window`] with
//! [`WindowRequest::session`]); in a session window the picker also holds
//! detach, kill, follow and the size policy.

use std::sync::mpsc::{self, Receiver, TryRecvError};

use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::intent::SizePolicy;

use super::{BannerKind, Pending, TerminalWindow};
use crate::Host;
use crate::instance::WindowRequest;
use crate::launch::{PairedVia, SessionWindow};
use crate::palette::{Palette, PaletteMode, TextPrompt};
use crate::session::{SessionInfo, ViewMode};

/// The prompt id of the session picker's pick lists.
const PICKER: u64 = 1;

/// Which daemon a picker lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Daemon {
    /// The local daemon.
    Local,
    /// A host over SSH (its alias).
    Ssh(String),
    /// A paired daemon through the local daemon's `Dial`: its key id (32
    /// hex digits), the path and its name (shown).
    Paired {
        sel: String,
        via: PairedVia,
        name: String,
    },
    /// Another account of this machine, through its shared socket: the
    /// account as typed (checked for its form before it got here).
    Account(String),
}

impl Daemon {
    /// The SSH alias, if any.
    fn alias(&self) -> Option<String> {
        match self {
            Self::Ssh(a) => Some(a.clone()),
            _ => None,
        }
    }

    /// A session window on this daemon.
    fn window(&self, session: Option<String>, new: bool) -> SessionWindow {
        let (paired, via) = match self {
            Self::Paired { sel, via, .. } => (Some(sel.clone()), Some(*via)),
            _ => (None, None),
        };
        SessionWindow {
            host: self.alias(),
            session,
            // Another account's sessions are never created from here.
            new: new && !matches!(self, Self::Account(_)),
            paired,
            via,
            of: match self {
                Self::Account(owner) => Some(owner.clone()),
                _ => None,
            },
            ..SessionWindow::default()
        }
    }
}

/// Whether the picker offers another account's sessions: on every system,
/// since Linux and macOS have the shared socket and Windows the shared
/// pipe.
const OTHER_ACCOUNTS: bool = true;

/// The banner for a text in the account field that is not an account's
/// name or number: what one may look like.
#[cfg(not(windows))]
pub(crate) const NOT_AN_ACCOUNT: &str = "That is not an account. Type the account's name (letters, \
     digits, '.', '_' and '-', not starting with '-' and not only digits) or # and its number, \
     such as #1001.";

/// The banner for a text in the account field that is not an account's
/// name on Windows: what one may look like.
#[cfg(windows)]
pub(crate) const NOT_AN_ACCOUNT: &str = "That is not an account. Type the account's name, \
     DOMAIN\\name, name@domain, or its security identifier, such as S-1-5-21-…-1001.";

/// The banner for root in the account field.
pub(crate) const ROOT_ACCOUNT: &str =
    "The sessions of root cannot be reached from another account.";

/// The banner for SYSTEM in the account field on Windows.
pub(crate) const SYSTEM_ACCOUNT: &str =
    "The sessions of SYSTEM cannot be reached from another account.";

/// Why a listing runs.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Purpose {
    /// The picker for a daemon.
    Picker(Daemon),
    /// The reattach banner (spec 10.2).
    Reattach,
    /// "End Idle Sessions…" from the palette: the local daemon's idle
    /// detached sessions, then the question.
    EndIdle,
}

/// One row of the picker.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Attach {
        daemon: Daemon,
        name: String,
    },
    New {
        daemon: Daemon,
    },
    /// An open window of this process that is not a session yet: picking
    /// it makes it one, in place (`reach`).
    Window(crate::layout::WindowId),
    /// A paired daemon's sessions (a further listing).
    Paired(Daemon),
    /// A paired daemon whose key changed: the failure and "pair again".
    KeyChanged(super::session_picker::KnownDaemon),
    /// "Sessions of another account…": asks for the account.
    OtherAccount,
    /// The programs that control this session (`controls`).
    Programs,
    /// "End Idle Sessions…": the listed idle detached sessions of a daemon
    /// (its SSH alias; `None` the local one).
    EndIdle {
        host: Option<String>,
        sessions: Vec<(SessionId, String)>,
    },
    Detach,
    Kill,
    View(ViewMode),
    Policy(SizePolicy),
}

/// A daemon's sessions, or why they could not be listed, and (for the
/// local picker) the paired daemons.
type Listed = (
    Result<Vec<SessionInfo>, String>,
    Vec<super::session_picker::KnownDaemon>,
);

/// What ending idle sessions came to: the sessions asked for, and per
/// session whether it was ended (or why it was kept), or why nothing could
/// be asked.
type Ended = (
    Vec<(SessionId, String)>,
    Result<Vec<Result<(), String>>, String>,
);

/// The attach UI's state in one window.
#[derive(Default)]
pub(super) struct SessionsUi {
    listing: Option<(Purpose, Receiver<Listed>)>,
    rows: Vec<Row>,
    /// Idle sessions being ended on a thread.
    ending: Option<Receiver<Ended>>,
    /// What the window said about this account's own session daemon and
    /// about this program's file (`daemon_notice`).
    pub(super) daemon: daemon_notice::DaemonUi,
}

/// The older daemon's notice and its update, the daemon's word on the
/// config file, this program's file replaced by an install.
#[path = "daemon_notice.rs"]
pub(super) mod daemon_notice;

#[cfg(test)]
#[path = "daemon_notice_tests.rs"]
mod daemon_notice_tests;

impl std::fmt::Debug for SessionsUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionsUi")
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

use crate::links::{alias_ok, session_link_alias};

/// A session name as `new -s` takes it (spec 8.2): 1 to 64 of
/// `[A-Za-z0-9._-]`.
fn name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// How many session names a confirmation names before "and N more".
const NAMES_SHOWN: usize = 5;

/// Whether "End Idle Sessions…" would end a session, as the list says
/// (the daemon checks again): live, not a tmux mirror, no client, no
/// running program.
fn idle_detached(s: &SessionInfo) -> bool {
    !s.dormant && !s.tmux && s.clients == 0 && !s.running
}

/// The wall clock now, in milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// "idle for 3 hours" from `then` to `now` (wall clock milliseconds);
/// `None` for a time in the future beyond a minute of clock skew.
pub(super) fn idle_words(now: u64, then: u64) -> Option<String> {
    if then > now.saturating_add(60_000) {
        return None;
    }
    let s = now.saturating_sub(then) / 1000;
    let (n, unit) = match s {
        0..60 => return Some("idle for less than a minute".into()),
        60..3600 => (s / 60, "minute"),
        3600..86_400 => (s / 3600, "hour"),
        _ => (s / 86_400, "day"),
    };
    Some(format!(
        "idle for {n} {unit}{}",
        if n == 1 { "" } else { "s" }
    ))
}

/// Names for a sentence: "a", "a and b", "a, b and c", and after
/// [`NAMES_SHOWN`] of them "and N more".
fn name_list(names: &[&str]) -> String {
    let shown = &names[..names.len().min(NAMES_SHOWN)];
    let more = names.len() - shown.len();
    match (shown, more) {
        ([], _) => String::new(),
        ([one], 0) => (*one).to_owned(),
        (_, 0) => format!(
            "{} and {}",
            shown[..shown.len() - 1].join(", "),
            shown[shown.len() - 1]
        ),
        (_, n) => format!("{} and {n} more", shown.join(", ")),
    }
}

fn row_title(s: &SessionInfo, now: u64) -> (String, String) {
    let name = crate::notify::sanitize(&s.name, 64);
    let mut detail = format!(
        "{} tab{}, {} pane{}, {}\u{d7}{}",
        s.tabs,
        if s.tabs == 1 { "" } else { "s" },
        s.panes,
        if s.panes == 1 { "" } else { "s" },
        s.cols,
        s.rows
    );
    if s.clients == 0 {
        detail.push_str(", detached");
    } else {
        detail.push_str(&format!(", {} attached", s.clients));
    }
    if s.dormant {
        detail.push_str(", dormant");
    }
    if s.running {
        detail.push_str(", running");
    } else if let Some(words) = s.last_active_ms.and_then(|t| idle_words(now, t)) {
        detail.push_str(", ");
        detail.push_str(&words);
    }
    (format!("{name}  \u{b7}  {detail}"), name)
}

/// The banner after ending idle sessions: how many were ended, which
/// were kept and why, and how many were not tried.
fn end_idle_text(
    sessions: &[(SessionId, String)],
    r: &Result<Vec<Result<(), String>>, String>,
) -> String {
    let outcomes = match r {
        Ok(o) => o,
        Err(e) => {
            return format!("Cannot end idle sessions: {}", super::strip_controls(e));
        }
    };
    let ended = outcomes.iter().filter(|o| o.is_ok()).count();
    let mut text = match ended {
        0 => "No session was ended.".to_owned(),
        1 => "Ended 1 idle session.".to_owned(),
        n => format!("Ended {n} idle sessions."),
    };
    let kept: Vec<String> = sessions
        .iter()
        .zip(outcomes)
        .filter_map(|((_, name), o)| {
            o.as_ref().err().map(|why| {
                format!(
                    "{}: {}",
                    crate::notify::sanitize(name, 64),
                    super::strip_controls(why)
                )
            })
        })
        .collect();
    if !kept.is_empty() {
        let shown: Vec<&str> = kept.iter().map(String::as_str).collect();
        let more = shown.len().saturating_sub(NAMES_SHOWN);
        text.push_str(" Kept ");
        text.push_str(&shown[..shown.len().min(NAMES_SHOWN)].join("; "));
        if more > 0 {
            text.push_str(&format!("; and {more} more"));
        }
        text.push('.');
    }
    let untried = sessions.len().saturating_sub(outcomes.len());
    if untried > 0 {
        text.push_str(&format!(
            " {untried} other{} not tried.",
            if untried == 1 { " was" } else { "s were" }
        ));
    }
    text
}

/// The row of an open window that is not a session yet.
fn window_title(w: &super::reach::Line, this: bool) -> String {
    format!(
        "{}  \u{b7}  {}, not a session yet, {} tab{}, {} pane{}",
        w.name,
        if this { "this window" } else { "open window" },
        w.tabs,
        if w.tabs == 1 { "" } else { "s" },
        w.panes,
        if w.panes == 1 { "" } else { "s" },
    )
}

impl TerminalWindow {
    /// `open_palette:sessions`, `:session_hosts`, `:session_new`.
    pub(super) fn open_sessions_palette(&mut self, host: &mut dyn Host, mode: PaletteMode) {
        if crate::instance::session_connector().is_none() {
            self.show_banner(
                "Sessions are not available in this build".into(),
                BannerKind::Warning,
            );
            host.request_redraw();
            return;
        }
        match mode {
            PaletteMode::SessionHosts => self.open_text(host, TextPrompt::SessionHost),
            PaletteMode::SessionNew => {
                self.open_text(
                    host,
                    TextPrompt::SessionName {
                        host: None,
                        paired: None,
                    },
                );
            }
            _ => self.start_listing(Purpose::Picker(Daemon::Local)),
        }
        host.request_redraw();
    }

    fn open_text(&mut self, host: &mut dyn Host, p: TextPrompt) {
        self.palette = Some(super::PaletteState {
            palette: Palette::text_prompt(p, ""),
            previewing: false,
        });
        self.preedit = None;
        host.request_redraw();
    }

    /// Lists `purpose`'s daemon on a thread; the answer wakes the window.
    fn start_listing(&mut self, purpose: Purpose) {
        let Some(c) = crate::instance::session_connector() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let daemon = match &purpose {
            Purpose::Picker(d) => d.clone(),
            Purpose::Reattach | Purpose::EndIdle => Daemon::Local,
        };
        let with_paired = purpose == Purpose::Picker(Daemon::Local);
        let waker = self.pane().waker().clone();
        let spawned = std::thread::Builder::new()
            .name("session-list".into())
            .spawn(move || {
                let listed = match &daemon {
                    Daemon::Local => c.list(None),
                    Daemon::Ssh(a) => c.list(Some(a)),
                    Daemon::Paired { sel, via, .. } => c.list_paired(sel, Some(*via)),
                    Daemon::Account(owner) => c.list_of(owner),
                };
                // The paired daemons come from the local daemon, which is
                // not started for them; a failure leaves the list empty.
                let paired = if with_paired {
                    c.known_daemons().unwrap_or_default()
                } else {
                    Vec::new()
                };
                let _ = tx.send((listed, paired));
                waker.wake();
            });
        if spawned.is_ok() {
            self.sessions_ui.listing = Some((purpose, rx));
        }
    }

    /// Takes a finished listing; returns whether to redraw.
    pub(super) fn sessions_ui_wake(&mut self, host: &mut dyn Host) -> bool {
        let ended = self.end_idle_wake(host) | self.daemon_update_wake(host);
        let Some((purpose, rx)) = self.sessions_ui.listing.take() else {
            return ended;
        };
        let r = match rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => {
                self.sessions_ui.listing = Some((purpose, rx));
                return ended;
            }
            Err(TryRecvError::Disconnected) => (Err("the listing failed".into()), Vec::new()),
        };
        match purpose {
            Purpose::Picker(d) => self.sessions_listed_with(host, d, r.0, &r.1),
            Purpose::Reattach => self.reattach_listed(r.0),
            Purpose::EndIdle => self.end_idle_listed(host, r.0),
        }
        true
    }

    /// Shows the picker for `alias`'s sessions (`None`: the local daemon).
    pub(super) fn sessions_listed(
        &mut self,
        host: &mut dyn Host,
        alias: Option<String>,
        r: Result<Vec<SessionInfo>, String>,
    ) {
        let d = alias.map_or(Daemon::Local, Daemon::Ssh);
        self.sessions_listed_with(host, d, r, &[]);
    }

    /// Shows the picker for `daemon`'s sessions, and for the local daemon
    /// the paired daemons with their paths after them.
    pub(super) fn sessions_listed_with(
        &mut self,
        host: &mut dyn Host,
        daemon: Daemon,
        r: Result<Vec<SessionInfo>, String>,
        paired: &[super::session_picker::KnownDaemon],
    ) {
        // A local daemon that does not run still lists its paired daemons
        // and the way to another account's sessions (the list then is
        // empty: it is never started for a listing).
        let list = match r {
            Ok(l) => l,
            Err(_) if daemon == Daemon::Local && (!paired.is_empty() || OTHER_ACCOUNTS) => {
                Vec::new()
            }
            // Another account: the one sentence, nothing more precise.
            Err(e) if matches!(daemon, Daemon::Account(_)) => {
                self.show_banner(super::strip_controls(&e), BannerKind::Warning);
                host.request_redraw();
                return;
            }
            Err(e) => {
                self.show_banner(
                    format!("Cannot list sessions: {}", super::strip_controls(&e)),
                    BannerKind::Warning,
                );
                host.request_redraw();
                return;
            }
        };
        let mut rows = Vec::new();
        let mut titles = Vec::new();
        let now = now_ms();
        let mut idle = Vec::new();
        for s in &list {
            let (title, name) = row_title(s, now);
            if !name_ok(name.trim_start_matches("tmux:")) {
                continue;
            }
            // Another account shares its daemon's sessions only: a name
            // in tmux's form is not one of those.
            if matches!(daemon, Daemon::Account(_)) && !name_ok(&name) {
                continue;
            }
            if idle_detached(s) {
                idle.push((s.id, name.clone()));
            }
            titles.push((title, name.clone()));
            rows.push(Row::Attach {
                daemon: daemon.clone(),
                name,
            });
        }
        // The open windows that are not sessions yet, after the sessions:
        // their names are the names the sessions would have.
        if daemon == Daemon::Local {
            let me = self.id();
            for w in self.reach_plain_windows() {
                titles.push((window_title(&w, w.id == me), format!("{} window", w.name)));
                rows.push(Row::Window(w.id));
            }
        }
        if let Daemon::Account(owner) = &daemon {
            // What the other account shares, and nothing to create there.
            if rows.is_empty() {
                self.show_banner(
                    format!("{owner} shares no running session with this account."),
                    BannerKind::Warning,
                );
                host.request_redraw();
                return;
            }
        } else {
            titles.push(("New session\u{2026}".into(), "new create".into()));
            rows.push(Row::New {
                daemon: daemon.clone(),
            });
            // Ending them is for this account's own daemons, here or over
            // SSH, and only when the list holds one.
            if !idle.is_empty() && matches!(daemon, Daemon::Local | Daemon::Ssh(_)) {
                titles.push((
                    "End Idle Sessions\u{2026}".into(),
                    "end idle sessions clear detached".into(),
                ));
                rows.push(Row::EndIdle {
                    host: daemon.alias(),
                    sessions: idle,
                });
            }
        }
        if daemon == Daemon::Local && OTHER_ACCOUNTS {
            titles.push((
                "Sessions of another account\u{2026}".into(),
                "other account shared user".into(),
            ));
            rows.push(Row::OtherAccount);
        }
        for e in super::session_picker::entries(paired) {
            let Some(d) = paired.iter().find(|d| d.key_id == e.key_id) else {
                continue;
            };
            titles.push((
                format!("{}  \u{b7}  {}", e.title, e.detail),
                format!("paired host {}", e.title),
            ));
            rows.push(if e.key_changed {
                Row::KeyChanged(d.clone())
            } else {
                Row::Paired(Daemon::Paired {
                    sel: d.selector(),
                    via: match e.via {
                        super::session_picker::Via::Direct => PairedVia::Direct,
                        super::session_picker::Via::Hosted => PairedVia::Hosted,
                    },
                    name: e.title.clone(),
                })
            });
        }
        if self.session.is_some() && !self.controls().is_empty() {
            titles.push((
                "Programs controlling this session\u{2026}".to_owned(),
                "programs control controlling disconnect".to_owned(),
            ));
            rows.push(Row::Programs);
        }
        if let Some(s) = &self.session {
            let follow = s.info.view == ViewMode::Independent;
            // Ending the session and its size policy are for the owner
            // and admin devices; the rows are left out for anybody else.
            let manage = s.may_manage();
            for (title, row) in [
                ("Detach this window".to_owned(), Row::Detach),
                ("Kill this session\u{2026}".to_owned(), Row::Kill),
                (
                    if follow {
                        "Follow the session's view".to_owned()
                    } else {
                        "Unfollow (independent view)".to_owned()
                    },
                    Row::View(if follow {
                        ViewMode::Follow
                    } else {
                        ViewMode::Independent
                    }),
                ),
                (
                    "Size policy: smallest".to_owned(),
                    Row::Policy(SizePolicy::Smallest),
                ),
                (
                    "Size policy: active".to_owned(),
                    Row::Policy(SizePolicy::Active),
                ),
                (
                    "Size policy: largest".to_owned(),
                    Row::Policy(SizePolicy::Largest),
                ),
            ] {
                if !manage && matches!(row, Row::Kill | Row::Policy(_)) {
                    continue;
                }
                titles.push((title, String::new()));
                rows.push(row);
            }
        }
        let header = match &daemon {
            Daemon::Ssh(a) => format!("Sessions on {a}"),
            Daemon::Paired { name, .. } => format!("Sessions on {name}"),
            Daemon::Account(owner) => format!("Sessions of {owner}"),
            Daemon::Local => "Sessions".to_owned(),
        };
        self.sessions_ui.rows = rows;
        self.palette = Some(super::PaletteState {
            palette: Palette::core_pick(&header, PICKER, &titles),
            previewing: false,
        });
        self.preedit = None;
        host.request_redraw();
    }

    /// Asks whether to kill the window's session (spec 10.1); the answer
    /// kills it.
    pub(super) fn ask_kill_session(&mut self, host: &mut dyn Host) {
        let pid = crate::PromptId(self.next_token);
        self.next_token += 1;
        let request = crate::ConfirmRequest {
            title: "Kill this session?".into(),
            detail: "Every program in the session ends.".into(),
            accept: "Kill".into(),
            destructive: true,
        };
        if host.confirm(pid, &request) {
            self.closes.insert(pid, Pending::KillSession);
        }
    }

    /// `session_end_idle`: lists the local daemon's sessions, then asks.
    pub(super) fn end_idle_sessions_action(&mut self, host: &mut dyn Host) {
        if crate::instance::session_connector().is_none() {
            self.show_banner(
                "Sessions are not available in this build".into(),
                BannerKind::Warning,
            );
            host.request_redraw();
            return;
        }
        self.start_listing(Purpose::EndIdle);
    }

    /// The local daemon's list for `session_end_idle`.
    fn end_idle_listed(&mut self, host: &mut dyn Host, r: Result<Vec<SessionInfo>, String>) {
        let list = match r {
            Ok(l) => l,
            Err(e) => {
                self.show_banner(
                    format!("Cannot list sessions: {}", super::strip_controls(&e)),
                    BannerKind::Warning,
                );
                host.request_redraw();
                return;
            }
        };
        let idle: Vec<(SessionId, String)> = list
            .iter()
            .filter(|s| idle_detached(s) && name_ok(&s.name))
            .map(|s| (s.id, s.name.clone()))
            .collect();
        if idle.is_empty() {
            self.show_banner(
                "No session is idle and detached, so there is nothing to end.".into(),
                BannerKind::Warning,
            );
            host.request_redraw();
            return;
        }
        self.ask_end_idle(host, None, idle);
    }

    /// Asks once whether to end these idle detached sessions; the answer
    /// ends them (Cancel is the default: the answer is destructive).
    fn ask_end_idle(
        &mut self,
        host: &mut dyn Host,
        alias: Option<String>,
        sessions: Vec<(SessionId, String)>,
    ) {
        let names: Vec<&str> = sessions.iter().map(|(_, n)| n.as_str()).collect();
        let one = sessions.len() == 1;
        let request = crate::ConfirmRequest {
            title: if one {
                "End 1 idle session?".into()
            } else {
                format!("End {} idle sessions?", sessions.len())
            },
            detail: if one {
                format!(
                    "{} is detached and runs no program. Every shell in it ends.",
                    name_list(&names)
                )
            } else {
                format!(
                    "{} are detached and run no program. Every shell in them ends.",
                    name_list(&names)
                )
            },
            accept: if one {
                "End session".into()
            } else {
                "End sessions".into()
            },
            destructive: true,
        };
        let pid = crate::PromptId(self.next_token);
        self.next_token += 1;
        if host.confirm(pid, &request) {
            self.closes.insert(
                pid,
                Pending::EndIdle {
                    host: alias,
                    sessions,
                },
            );
        }
    }

    /// The person said yes: ends the sessions on a thread (the daemon
    /// checks each again); the answer wakes the window.
    pub(super) fn end_idle(&mut self, alias: Option<String>, sessions: Vec<(SessionId, String)>) {
        let Some(c) = crate::instance::session_connector() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let waker = self.pane().waker().clone();
        let spawned = std::thread::Builder::new()
            .name("session-end-idle".into())
            .spawn(move || {
                let ids: Vec<SessionId> = sessions.iter().map(|(id, _)| *id).collect();
                let r = c.kill_idle(alias.as_deref(), &ids);
                let _ = tx.send((sessions, r));
                waker.wake();
            });
        if spawned.is_ok() {
            self.sessions_ui.ending = Some(rx);
        }
    }

    /// Shows what ending idle sessions came to; returns whether to redraw.
    fn end_idle_wake(&mut self, host: &mut dyn Host) -> bool {
        let Some(rx) = self.sessions_ui.ending.take() else {
            return false;
        };
        let (sessions, r) = match rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => {
                self.sessions_ui.ending = Some(rx);
                return false;
            }
            Err(TryRecvError::Disconnected) => (Vec::new(), Err("it stopped".into())),
        };
        self.show_banner(end_idle_text(&sessions, &r), BannerKind::Warning);
        host.request_redraw();
        true
    }

    /// A picker row was chosen.
    pub(super) fn session_picked(&mut self, host: &mut dyn Host, prompt: u64, id: &str) {
        if prompt == super::controls::PROGRAMS {
            self.program_picked(host, id);
            return;
        }
        if prompt == super::moves::MOVE_PICK {
            self.move_picked(host, id);
            return;
        }
        if prompt != PICKER {
            return;
        }
        let Some(row) = id
            .parse::<usize>()
            .ok()
            .and_then(|i| self.sessions_ui.rows.get(i))
            .cloned()
        else {
            return;
        };
        match row {
            Row::Attach { daemon, name } => {
                self.request_session(host, daemon.window(Some(name), false));
            }
            Row::New { daemon } => {
                let paired = match &daemon {
                    Daemon::Paired { sel, via, name } => Some((sel.clone(), *via, name.clone())),
                    _ => None,
                };
                self.open_text(
                    host,
                    TextPrompt::SessionName {
                        host: daemon.alias(),
                        paired,
                    },
                );
            }
            Row::Window(id) => self.reach_pick(host, id),
            Row::Paired(d) => {
                self.start_listing(Purpose::Picker(d));
                host.request_redraw();
            }
            Row::KeyChanged(d) => self.show_key_changed(host, &d),
            Row::OtherAccount => self.open_text(host, TextPrompt::SessionAccount),
            Row::Programs => self.open_programs(host),
            Row::EndIdle {
                host: alias,
                sessions,
            } => self.ask_end_idle(host, alias, sessions),
            Row::Detach => {
                self.detach_session();
                host.close(None);
            }
            Row::Kill => self.ask_kill_session(host),
            Row::View(v) => {
                self.set_session_view(v);
                host.request_redraw();
            }
            Row::Policy(p) => {
                self.session_intent(
                    crabitty_session_proto::intent::Intent::SetSizePolicy { policy: p },
                    std::time::Instant::now(),
                );
            }
        }
    }

    /// A session text prompt was confirmed.
    pub(super) fn session_prompt_answered(
        &mut self,
        host: &mut dyn Host,
        prompt: TextPrompt,
        text: &str,
    ) {
        let text = text.trim();
        match prompt {
            TextPrompt::SessionHost => {
                if !alias_ok(text) {
                    self.show_banner(
                        "Not an SSH alias (letters, digits, '.', '_', '-', optionally user@)"
                            .into(),
                        BannerKind::Warning,
                    );
                    host.request_redraw();
                    return;
                }
                // The overview asked: the host joins its tree instead.
                let to = crate::session::OverviewTarget::Ssh(text.to_owned());
                if !self.overview_daemon_chosen(host, to) {
                    self.start_listing(Purpose::Picker(Daemon::Ssh(text.to_owned())));
                }
            }
            TextPrompt::SessionAccount => {
                // The form first: nothing is looked up or connected for a
                // text that cannot be an account (and none is shown back).
                use crabitty_config::sharing::{AccountRef, account_ref};
                let said = match account_ref(text) {
                    Err(_) => Some(NOT_AN_ACCOUNT),
                    Ok(AccountRef::Uid(0) | AccountRef::Name("root")) if !cfg!(windows) => {
                        Some(ROOT_ACCOUNT)
                    }
                    // Windows: SYSTEM by any of its forms.
                    Ok(_)
                        if cfg!(windows)
                            && crabitty_config::sharing::guest_account_error(text).is_some() =>
                    {
                        Some(SYSTEM_ACCOUNT)
                    }
                    Ok(_) => None,
                };
                if let Some(said) = said {
                    self.show_banner(said.into(), BannerKind::Warning);
                    host.request_redraw();
                    return;
                }
                let to = crate::session::OverviewTarget::Account(text.to_owned());
                if !self.overview_daemon_chosen(host, to) {
                    self.start_listing(Purpose::Picker(Daemon::Account(text.to_owned())));
                }
            }
            TextPrompt::SessionName { host: h, paired } => {
                if !text.is_empty() && !name_ok(text) {
                    self.show_banner(
                        "A session name is 1 to 64 letters, digits, '.', '_' or '-'".into(),
                        BannerKind::Warning,
                    );
                    host.request_redraw();
                    return;
                }
                let daemon = match (paired, h) {
                    (Some((sel, via, name)), _) => Daemon::Paired { sel, via, name },
                    (None, Some(a)) => Daemon::Ssh(a),
                    (None, None) => Daemon::Local,
                };
                self.request_session(
                    host,
                    daemon.window((!text.is_empty()).then(|| text.to_owned()), true),
                );
            }
            _ => {}
        }
    }

    /// A paired daemon whose key changed (7.7): both fingerprints and the
    /// one action, "pair again", which opens the pairing dialog; nothing
    /// is dialled and the new key is never accepted here.
    fn show_key_changed(&mut self, host: &mut dyn Host, d: &super::session_picker::KnownDaemon) {
        let Some(f) = super::session_picker::key_changed_failure(d) else {
            return;
        };
        let (title, lines, action) = super::session_picker::failure_view(&f);
        let pid = crate::PromptId(self.next_token);
        self.next_token += 1;
        let request = crate::ConfirmRequest {
            title,
            detail: lines.join("\n"),
            accept: action.unwrap_or("Close").to_owned(),
            destructive: false,
        };
        if host.confirm(pid, &request) {
            self.closes.insert(pid, super::Pending::PairAgain);
        }
    }

    /// Asks the shell for a session window.
    fn request_session(&mut self, host: &mut dyn Host, w: SessionWindow) {
        host.request_window(WindowRequest {
            session: Some(w),
            ..WindowRequest::default()
        });
    }

    /// A `<scheme>://session/<alias>` link (spec 10.1): shows `alias`'s
    /// sessions; returns whether `uri` was such a link (its alias passes
    /// the whitelist, [`alias_ok`]). A link clicked in pane output comes
    /// here only after the user confirmed a question that names the host
    /// (`links::decide_on` always asks for this scheme), so a program
    /// printing a link cannot make the window dial a host; attaching is a
    /// further pick in the picker.
    pub fn open_session_link(&mut self, host: &mut dyn Host, uri: &str) -> bool {
        let Some(alias) = session_link_alias(uri) else {
            return false;
        };
        if crate::instance::session_connector().is_none() {
            self.show_banner(
                "Sessions are not available in this build".into(),
                BannerKind::Warning,
            );
        } else {
            self.start_listing(Purpose::Picker(Daemon::Ssh(alias)));
        }
        host.request_redraw();
        true
    }

    // ------------------------------------------------------------- askpass

    /// Shows a waiting SSH prompt (spec 7.2): in the focused window, or in
    /// a session window that is connecting, and only while no palette is
    /// open. Returns whether to redraw.
    pub(super) fn askpass_wake(&mut self, host: &mut dyn Host) -> bool {
        let connecting = self.session.as_ref().is_some_and(|s| {
            matches!(
                s.info.state,
                crate::session::ConnectionState::Connecting
                    | crate::session::ConnectionState::Prompting
            )
        });
        if self.palette.is_some() || !(self.focused || connecting) {
            return false;
        }
        let Some(p) = crate::instance::askpass_next() else {
            return false;
        };
        use crate::instance::AskpassKind;
        match p.kind {
            AskpassKind::Text { secret } => {
                self.palette = Some(super::PaletteState {
                    palette: Palette::askpass_prompt(p.id, &p.text, secret),
                    previewing: false,
                });
                self.preedit = None;
            }
            AskpassKind::Confirm => {
                let pid = crate::PromptId(self.next_token);
                self.next_token += 1;
                let request = crate::ConfirmRequest {
                    title: "SSH asks".into(),
                    detail: p.text,
                    accept: "Yes".into(),
                    destructive: false,
                };
                if host.confirm(pid, &request) {
                    self.closes.insert(pid, Pending::Askpass(p.id));
                } else {
                    crate::instance::askpass_answer(p.id, None);
                }
            }
            AskpassKind::Notice => {
                self.show_banner(format!("SSH: {}", p.text), BannerKind::Warning);
                crate::instance::askpass_answer(p.id, Some(String::new()));
            }
        }
        host.request_redraw();
        true
    }

    // ------------------------------------------------------------ reattach

    /// After the first frame of the process's first local window: when the
    /// local daemon has detached sessions, a banner offers them (spec 10.2,
    /// `session.reattach_banner`). Before that, in every window: whether an
    /// install replaced this program's file since it started.
    pub(super) fn start_reattach_check(&mut self) {
        self.check_program_replaced();
        if self.session.is_some()
            || !self.config.session.reattach_banner
            || crate::instance::session_connector().is_none()
            || !self.process.reattach_check_once()
        {
            return;
        }
        self.start_listing(Purpose::Reattach);
    }

    fn reattach_listed(&mut self, r: Result<Vec<SessionInfo>, String>) {
        let Ok(list) = r else {
            return;
        };
        let n = list.iter().filter(|s| s.clients == 0).count();
        if n == 0 {
            return;
        }
        let what = if n == 1 {
            "1 detached session".to_owned()
        } else {
            format!("{n} detached sessions")
        };
        self.show_banner(
            format!("You have {what}. To reattach, choose Sessions\u{2026} in the new-tab menu."),
            BannerKind::Warning,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_links_take_only_valid_aliases() {
        let s = crabitty_brand::BINARY_NAME;
        assert_eq!(
            session_link_alias(&format!("{s}://session/build-01")),
            Some("build-01".into())
        );
        assert_eq!(
            session_link_alias(&format!("{s}://session/me@host.example/")),
            Some("me@host.example".into())
        );
        assert_eq!(
            session_link_alias(&format!("{s}://session/[::1]")),
            Some("[::1]".into())
        );
        for bad in [
            "-oProxyCommand=x",
            "a b",
            "host;rm",
            "%h",
            "a@@b",
            "@host",
            "[fe80::1%eth0]",
            "",
            "h\u{e9}",
        ] {
            assert_eq!(
                session_link_alias(&format!("{s}://session/{bad}")),
                None,
                "{bad:?}"
            );
        }
        assert_eq!(session_link_alias("https://session/host"), None);
        assert_eq!(session_link_alias(&format!("{s}://other/host")), None);
    }

    #[test]
    fn names_follow_spec_8_2() {
        assert!(name_ok("work-1.a_b"));
        assert!(!name_ok(""));
        assert!(!name_ok("a b"));
        assert!(!name_ok(&"x".repeat(65)));
    }
}
