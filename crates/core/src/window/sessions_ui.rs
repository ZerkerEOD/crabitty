//! The attach UI (`docs/specs/remote-sessions.md` 10.1, 10.2): the
//! palette's "Sessions: attach…", "Sessions: new…" and "Sessions on
//! host…", the session picker, the `<scheme>://session/<alias>` link and
//! the reattach banner.
//!
//! Listing a daemon's sessions blocks (a socket, or `ssh` with its
//! prompts), so it runs on a thread through the installed connector
//! ([`crate::instance::session_connector`]); the answer wakes the window,
//! which then shows the picker. Picking a session asks the shell for a new
//! session window ([`Host::request_window`] with
//! [`WindowRequest::session`]); in a session window the picker also holds
//! detach, kill, follow and the size policy.

use std::sync::mpsc::{self, Receiver, TryRecvError};

use hermitty_session_proto::intent::SizePolicy;

use super::{BannerKind, Pending, TerminalWindow};
use crate::Host;
use crate::instance::WindowRequest;
use crate::launch::SessionWindow;
use crate::palette::{Palette, PaletteMode, TextPrompt};
use crate::session::{SessionInfo, ViewMode};

/// The prompt id of the session picker's pick lists.
const PICKER: u64 = 1;

/// Why a listing runs.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Purpose {
    /// The picker for `host` (`None`: the local daemon).
    Picker(Option<String>),
    /// The reattach banner (spec 10.2).
    Reattach,
}

/// One row of the picker.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Attach { host: Option<String>, name: String },
    New { host: Option<String> },
    Detach,
    Kill,
    View(ViewMode),
    Policy(SizePolicy),
}

/// A daemon's sessions, or why they could not be listed.
type Listed = Result<Vec<SessionInfo>, String>;

/// The attach UI's state in one window.
#[derive(Default)]
pub(super) struct SessionsUi {
    listing: Option<(Purpose, Receiver<Listed>)>,
    rows: Vec<Row>,
}

impl std::fmt::Debug for SessionsUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionsUi")
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

/// The SSH alias of a `<BINARY_NAME>://session/<alias>` link (spec 10.1),
/// checked with the alias rule of spec 7.2.
pub fn session_link_alias(uri: &str) -> Option<String> {
    let scheme = hermitty_brand::BINARY_NAME;
    let rest = uri
        .get(..scheme.len())
        .filter(|s| s.eq_ignore_ascii_case(scheme))
        .and_then(|_| uri[scheme.len()..].strip_prefix("://session/"))?;
    let alias = rest.strip_suffix('/').unwrap_or(rest);
    alias_ok(alias).then(|| alias.to_owned())
}

/// The alias rule of spec 7.2 (a whitelist): 1 to 255 bytes of
/// `[user@]host`, each part an ASCII letter or digit followed by letters,
/// digits, `.`, `_` or `-`; or a bracketed IPv6 literal host.
pub fn alias_ok(a: &str) -> bool {
    if a.is_empty() || a.len() > 255 {
        return false;
    }
    let part = |p: &str| {
        let mut c = p.chars();
        c.next().is_some_and(|f| f.is_ascii_alphanumeric())
            && c.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    };
    let (user, host) = match a.split_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, a),
    };
    if user.is_some_and(|u| !part(u)) {
        return false;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return inner.parse::<std::net::Ipv6Addr>().is_ok();
    }
    part(host)
}

/// A session name as `new -s` takes it (spec 8.2): 1 to 64 of
/// `[A-Za-z0-9._-]`.
fn name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn row_title(s: &SessionInfo) -> (String, String) {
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
    (format!("{name}  \u{b7}  {detail}"), name)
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
                self.open_text(host, TextPrompt::SessionName { host: None });
            }
            _ => self.start_listing(Purpose::Picker(None)),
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
        let host = match &purpose {
            Purpose::Picker(h) => h.clone(),
            Purpose::Reattach => None,
        };
        let waker = self.pane().waker().clone();
        let spawned = std::thread::Builder::new()
            .name("session-list".into())
            .spawn(move || {
                let _ = tx.send(c.list(host.as_deref()));
                waker.wake();
            });
        if spawned.is_ok() {
            self.sessions_ui.listing = Some((purpose, rx));
        }
    }

    /// Takes a finished listing; returns whether to redraw.
    pub(super) fn sessions_ui_wake(&mut self, host: &mut dyn Host) -> bool {
        let Some((purpose, rx)) = self.sessions_ui.listing.take() else {
            return false;
        };
        let r = match rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => {
                self.sessions_ui.listing = Some((purpose, rx));
                return false;
            }
            Err(TryRecvError::Disconnected) => Err("the listing failed".into()),
        };
        match purpose {
            Purpose::Picker(h) => self.sessions_listed(host, h, r),
            Purpose::Reattach => self.reattach_listed(r),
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
        let mut rows = Vec::new();
        let mut titles = Vec::new();
        for s in &list {
            let (title, name) = row_title(s);
            if !name_ok(name.trim_start_matches("tmux:")) {
                continue;
            }
            titles.push((title, name.clone()));
            rows.push(Row::Attach {
                host: alias.clone(),
                name,
            });
        }
        titles.push(("New session\u{2026}".into(), "new create".into()));
        rows.push(Row::New {
            host: alias.clone(),
        });
        if let Some(s) = &self.session {
            let follow = s.info.view == ViewMode::Independent;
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
                titles.push((title, String::new()));
                rows.push(row);
            }
        }
        let header = match &alias {
            Some(a) => format!("Sessions on {a}"),
            None => "Sessions".to_owned(),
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

    /// A picker row was chosen.
    pub(super) fn session_picked(&mut self, host: &mut dyn Host, prompt: u64, id: &str) {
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
            Row::Attach { host: h, name } => self.request_session(
                host,
                SessionWindow {
                    host: h,
                    session: Some(name),
                    ..SessionWindow::default()
                },
            ),
            Row::New { host: h } => self.open_text(host, TextPrompt::SessionName { host: h }),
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
                    hermitty_session_proto::intent::Intent::SetSizePolicy { policy: p },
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
                self.start_listing(Purpose::Picker(Some(text.to_owned())));
            }
            TextPrompt::SessionName { host: h } => {
                if !text.is_empty() && !name_ok(text) {
                    self.show_banner(
                        "A session name is 1 to 64 letters, digits, '.', '_' or '-'".into(),
                        BannerKind::Warning,
                    );
                    host.request_redraw();
                    return;
                }
                self.request_session(
                    host,
                    SessionWindow {
                        host: h,
                        session: (!text.is_empty()).then(|| text.to_owned()),
                        new: true,
                        ..SessionWindow::default()
                    },
                );
            }
            _ => {}
        }
    }

    /// Asks the shell for a session window.
    fn request_session(&mut self, host: &mut dyn Host, w: SessionWindow) {
        host.request_window(WindowRequest {
            session: Some(w),
            ..WindowRequest::default()
        });
    }

    /// A `<scheme>://session/<alias>` link (spec 10.1): the SSH manager's
    /// "Attach sessions" asks through it. Shows `alias`'s sessions; returns
    /// whether `uri` was such a link. Links in terminal output never come
    /// here (their scheme is refused like any other unknown scheme), so a
    /// program cannot make the window dial a host.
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
            self.start_listing(Purpose::Picker(Some(alias)));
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
    /// `session.reattach_banner`).
    pub(super) fn start_reattach_check(&mut self) {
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
            format!("Reattach {what}: Command Palette \u{2192} Sessions: Attach\u{2026}"),
            BannerKind::Warning,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_links_take_only_valid_aliases() {
        let s = hermitty_brand::BINARY_NAME;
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
