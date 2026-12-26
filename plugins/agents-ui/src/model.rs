//! What the GUI shows (remote-sessions spec 17.1): the coding agents of
//! every connected daemon in one list of two groups (Running, then Recent,
//! which starts folded), their transcripts, held permission requests and
//! the hook installation's diff, as plain data built from the `agents`
//! channel's messages; and what selecting a row does (go to the agent's
//! pane, show its transcript, resume it). No host calls here, so all of it
//! is tested natively.
//!
//! A window attached to several sessions of one daemon opens one channel
//! per session, and each sends the same agents: rows are merged by agent
//! and session id, so every agent is listed once.
//!
//! Everything a daemon sends is untrusted (another host's plugin wrote
//! it): messages are size-checked by the schema, every string shown is
//! sanitised again here, and every collection is capped.

use std::collections::{BTreeMap, VecDeque};

use crate::sanitize;
use crate::schema::{Agent, ClientMsg, Entry, Kind, Outcome, Role, ServerMsg, SessionView, State};

/// Entries kept per transcript.
pub const MAX_ENTRIES: usize = 2000;
/// Transcripts kept per daemon.
pub const MAX_TRANSCRIPTS: usize = 16;
/// Held permission requests remembered per daemon.
pub const MAX_PERMISSIONS: usize = 64;
/// Text shown per entry in the transcript panel.
pub const SHOW_TEXT: usize = 4096;

/// A held permission request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permission {
    /// Its id on the daemon.
    pub id: u64,
    /// The agent session.
    pub agent_session: String,
    /// Tool.
    pub tool: String,
    /// What it would do.
    pub input_summary: String,
    /// The user was asked.
    pub asked: bool,
}

/// The hook installation's preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diff {
    /// Which agent.
    pub agent: Agent,
    /// Removal.
    pub remove: bool,
    /// The file.
    pub path: String,
    /// The diff text.
    pub diff: String,
    /// Pass back to apply ("" when nothing can be applied).
    pub token: String,
    /// What to tell the user.
    pub note: String,
}

/// One connected daemon (one channel).
#[derive(Clone, Debug, Default)]
pub struct Remote {
    /// The session the channel was opened in (this window's id of it).
    pub session: u64,
    /// The host the session runs on, as this window names it (rows that
    /// only one daemon can tell apart, such as a pane's placeholder, are
    /// merged only within one host).
    pub host: String,
    /// The channel is read-only for us (our client is read-only).
    pub read_only: bool,
    /// The daemon's plugin is in demo mode.
    pub demo: bool,
    /// Agent sessions, most recent first.
    pub sessions: Vec<SessionView>,
    /// Transcripts by agent session.
    pub transcripts: BTreeMap<String, VecDeque<Entry>>,
    /// Held requests.
    pub permissions: BTreeMap<u64, Permission>,
    /// The last preview.
    pub diff: Option<Diff>,
}

/// What a message means for the GUI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Views changed (status, list; the transcript panel if it shows one).
    Changed,
    /// Ask the user about a held request.
    Ask {
        /// Channel.
        chan: u64,
        /// Request id.
        id: u64,
    },
    /// A request ended (close its prompt).
    Closed {
        /// Channel.
        chan: u64,
        /// Request id.
        id: u64,
        /// How.
        outcome: Outcome,
    },
    /// A hook installation preview arrived.
    Diff {
        /// Channel.
        chan: u64,
    },
    /// Something to tell the user.
    Notice(String),
}

/// The view model.
#[derive(Clone, Debug, Default)]
pub struct Model {
    /// Daemons by channel.
    pub remotes: BTreeMap<u64, Remote>,
    /// The transcript shown: (channel, agent session).
    pub shown: Option<(u64, String)>,
    /// The Recent group is unfolded.
    pub recent_open: bool,
}

/// One agent as the list shows it: the newest view any channel sent, and
/// every channel (and so every session of this window) that sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    /// The channel whose view is shown.
    pub chan: u64,
    /// This window's ids of the sessions whose channels sent it.
    pub sessions: Vec<u64>,
    /// The view.
    pub view: SessionView,
}

/// The row that unfolds or folds the Recent group.
pub const RECENT_ROW: &str = "recent";
/// The row shown in Running when no agent runs.
pub const NONE_ROW: &str = "none";
/// The Running group's heading.
pub const RUNNING_GROUP: &str = "Running";
/// What the Running group says when no agent runs.
pub const NOTHING_RUNS: &str = "No agent is running. Recent agents appear below.";

/// Where a started or resumed agent opens (the `open_in` setting).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenIn {
    /// A new tab of the window you are looking at.
    #[default]
    Tab,
    /// A split beside the focused pane.
    Split,
    /// A new window.
    Window,
}

impl OpenIn {
    /// From the setting's value (anything else: a tab).
    pub fn parse(s: &str) -> Self {
        match s {
            "split" => Self::Split,
            "window" => Self::Window,
            _ => Self::Tab,
        }
    }
}

/// A program to start in the person's own window: never through a shell,
/// in `cwd`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    /// The program and its arguments.
    pub argv: Vec<String>,
    /// The folder it starts in (absolute).
    pub cwd: String,
}

/// What selecting a row does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Go to the agent's pane: the daemon's ids of its session and pane,
    /// this window's sessions that reach that daemon, and the session's
    /// name (to open it in a window when it is not open here).
    Focus {
        /// The channel of the row.
        chan: u64,
        /// The agent session's key.
        key: String,
        /// This window's ids of the sessions that reach the daemon.
        sessions: Vec<u64>,
        /// The daemon's id of the session.
        session: u64,
        /// The daemon's id of the pane.
        pane: u64,
        /// The session's name.
        name: Option<String>,
    },
    /// Show the transcript (read-only when `note` says why).
    Transcript {
        /// The channel.
        chan: u64,
        /// The agent session's key.
        key: String,
        /// A sentence above the transcript.
        note: Option<String>,
    },
    /// Resume the agent in its folder.
    Resume(Launch),
    /// Nothing can be done; tell the person why.
    Refuse(String),
    /// Fold or unfold Recent.
    ToggleRecent,
    /// Nothing.
    Nothing,
}

/// Why a stopped agent's transcript is not resumed when another agent with
/// an unknown transcript runs in its folder.
pub const MAY_RUN: &str = "An agent whose transcript is not known is running in this folder, and this may be its transcript. It is not resumed while that agent runs.";

/// The same for an agent that has no transcripts here.
pub const MAY_RUN_SESSION: &str = "An agent whose session is not known is running in this folder, and this may be its session. It is not resumed while that agent runs.";

/// What the window says when the folder of a resumed agent is gone.
pub fn folder_gone(path: &str) -> String {
    format!(
        "The folder this agent worked in no longer exists: {}",
        sanitize::line(path, 512)
    )
}

/// The note above the transcript of an agent running in another terminal.
pub fn outside_note(pid: Option<u32>) -> String {
    match pid {
        Some(p) => format!(
            "This agent is running in another terminal (pid {p}). It cannot be resumed here while it runs."
        ),
        None => {
            "This agent is running in another terminal. It cannot be resumed here while it runs."
                .to_owned()
        }
    }
}

pub use crate::cmdline::resume_argv;

/// Whether the plugin reads this agent's transcripts. The others are known
/// by their program and their session only.
pub fn has_transcripts(agent: Agent) -> bool {
    matches!(agent, Agent::Claude | Agent::Codex)
}

/// The agent's program name: of one this build does not know, the name its
/// row came with.
pub fn name_of(s: &SessionView) -> &str {
    match (s.agent, &s.agent_name) {
        (Agent::Other, Some(n)) => n,
        (a, _) => a.name(),
    }
}

/// The agent's name for people, likewise.
pub fn title_of(s: &SessionView) -> &str {
    match (s.agent, &s.agent_name) {
        (Agent::Other, Some(n)) => n,
        (a, _) => a.title(),
    }
}

/// Why a stopped agent without a transcript to show is not resumed.
fn cannot_resume(s: &SessionView) -> String {
    let title = title_of(s);
    if resume_argv(s.agent, "id").is_some() {
        format!("The session of this {title} agent is not known, so it cannot be resumed.")
    } else {
        format!("{title} cannot be resumed from here.")
    }
}

/// The agent a `start-…` action starts; `None` for any other action, and
/// for an agent this build does not know.
pub fn start_agent(action: &str) -> Option<Agent> {
    let name = action.strip_prefix("start-")?;
    Agent::KNOWN.into_iter().find(|a| a.name() == name)
}

/// Whether a path is absolute on Linux, macOS or Windows (`/...`, `C:\...`,
/// `C:/...`).
pub fn absolute(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with('/')
        || (b.len() > 2
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'/' | b'\\'))
}

/// A new agent in the focused pane's folder, started by the person in
/// their own window: its program alone, no other check. (The daemon's
/// `workspaces` setting is the rule only for a start asked from another
/// device over the channel; the window never asks the daemon.)
pub fn start(agent: Agent, cwd: Option<&str>) -> Result<Launch, String> {
    if agent == Agent::Other {
        return Err("This agent is not known here, so it cannot be started.".into());
    }
    let cwd = cwd.filter(|c| absolute(c)).ok_or(
        "The focused pane does not report its folder, so the agent cannot be started there.",
    )?;
    Ok(Launch {
        argv: vec![agent.name().to_owned()],
        cwd: cwd.to_owned(),
    })
}

/// A row of the list panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowView {
    /// `<chan>/<agent session>`.
    pub id: String,
    /// Title.
    pub title: String,
    /// Detail line.
    pub detail: String,
    /// Group heading (Running, or Recent with its count).
    pub group: String,
    /// Badges.
    pub badges: Vec<String>,
    /// Needs attention.
    pub attention: bool,
}

fn clean_view(mut v: SessionView) -> SessionView {
    v.key = sanitize::line(&v.key, 160);
    v.session_id = sanitize::line(&v.session_id, 128);
    v.title = sanitize::line(&v.title, 96);
    v.agent_name = v
        .agent_name
        .map(|n| sanitize::line(&n, 32))
        .filter(|n| !n.is_empty());
    // The folder is used to resume in: kept exactly (spaces and all), and
    // dropped when it holds a line break or is over the length an agent's
    // path may have.
    v.cwd = v
        .cwd
        .map(|c| sanitize::text(&c, 4096))
        .filter(|c| !c.contains(['\n', '\t']) && !c.ends_with(sanitize::ELLIPSIS));
    v.session_name = v.session_name.map(|n| sanitize::line(&n, 64));
    v
}

/// What the status item shows ([`Model::status_pill`]). The icon is
/// always the robot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusPill {
    /// The words: "N agents", or "N agents waiting" with the warning tone.
    pub text: String,
    /// The warning tone (an agent waits for the person).
    pub warn: bool,
    /// Beside the icon: the number of running agents.
    pub short: String,
    /// "N of M agents waiting" while agents wait; otherwise the words are
    /// the tooltip.
    pub tooltip: Option<String>,
}

fn waiting(s: &SessionView) -> bool {
    s.permissions > 0
        || matches!(
            s.state,
            State::Waiting | State::Attention | State::Permission
        )
}

impl Model {
    /// A channel to a daemon session opened.
    pub fn connect(&mut self, chan: u64, session: u64) {
        self.connect_on(chan, session, "");
    }

    /// A channel to a session on `host` opened.
    pub fn connect_on(&mut self, chan: u64, session: u64, host: &str) {
        self.remotes.insert(
            chan,
            Remote {
                session,
                host: sanitize::line(host, 128),
                ..Remote::default()
            },
        );
    }

    /// A channel closed.
    pub fn disconnect(&mut self, chan: u64) -> Vec<Effect> {
        let mut out = vec![Effect::Changed];
        if let Some(r) = self.remotes.remove(&chan) {
            out.extend(r.permissions.keys().map(|id| Effect::Closed {
                chan,
                id: *id,
                outcome: Outcome::NoWatcher,
            }));
        }
        if self.shown.as_ref().is_some_and(|(c, _)| *c == chan) {
            self.shown = None;
        }
        out
    }

    /// A message from the daemon's plugin.
    pub fn receive(&mut self, chan: u64, bytes: &[u8]) -> Vec<Effect> {
        let Some(m) = ServerMsg::decode(bytes) else {
            return Vec::new();
        };
        self.apply(chan, m)
    }

    /// Applies a decoded message.
    pub fn apply(&mut self, chan: u64, m: ServerMsg) -> Vec<Effect> {
        let Some(r) = self.remotes.get_mut(&chan) else {
            return Vec::new();
        };
        match m {
            ServerMsg::Hello {
                read_only, demo, ..
            } => {
                r.read_only = read_only;
                r.demo = demo;
                vec![Effect::Changed]
            }
            ServerMsg::Sessions { sessions } => {
                r.sessions = sessions
                    .into_iter()
                    .take(crate::schema::MAX_SESSIONS)
                    .map(clean_view)
                    .collect();
                let keys: Vec<String> = r.sessions.iter().map(|s| s.key.clone()).collect();
                r.transcripts.retain(|k, _| keys.contains(k));
                vec![Effect::Changed]
            }
            ServerMsg::Status { session } => {
                let v = clean_view(session);
                if let Some(s) = r.sessions.iter_mut().find(|s| s.key == v.key) {
                    *s = v;
                } else if r.sessions.len() < crate::schema::MAX_SESSIONS {
                    r.sessions.insert(0, v);
                }
                r.sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_ms));
                vec![Effect::Changed]
            }
            ServerMsg::Transcript {
                agent_session,
                entries,
                ..
            } => {
                if !r.transcripts.contains_key(&agent_session)
                    && r.transcripts.len() >= MAX_TRANSCRIPTS
                {
                    return Vec::new();
                }
                let t = r.transcripts.entry(agent_session).or_default();
                for mut e in entries {
                    if t.back().is_some_and(|l| l.seq >= e.seq) {
                        continue; // already held (a resend)
                    }
                    e.text = sanitize::text(&e.text, SHOW_TEXT);
                    e.tool = e.tool.map(|x| sanitize::line(&x, 64));
                    if t.len() == MAX_ENTRIES {
                        t.pop_front();
                    }
                    t.push_back(e);
                }
                vec![Effect::Changed]
            }
            ServerMsg::Permission {
                id,
                agent_session,
                tool,
                input_summary,
                ..
            } => {
                if r.read_only
                    || r.permissions.contains_key(&id)
                    || r.permissions.len() >= MAX_PERMISSIONS
                {
                    return vec![Effect::Changed];
                }
                r.permissions.insert(
                    id,
                    Permission {
                        id,
                        agent_session: sanitize::line(&agent_session, 160),
                        tool: sanitize::line(&tool, 64),
                        input_summary: sanitize::line(&input_summary, 512),
                        asked: false,
                    },
                );
                vec![Effect::Changed, Effect::Ask { chan, id }]
            }
            ServerMsg::PermissionClosed { id, outcome } => {
                if r.permissions.remove(&id).is_some() {
                    vec![Effect::Changed, Effect::Closed { chan, id, outcome }]
                } else {
                    Vec::new()
                }
            }
            ServerMsg::InstallDiff {
                agent,
                remove,
                path,
                diff,
                token,
                note,
            } => {
                r.diff = Some(Diff {
                    agent,
                    remove,
                    path: sanitize::line(&path, 256),
                    diff: sanitize::text(&diff, crate::schema::MAX_MESSAGE),
                    token: sanitize::line(&token, 80),
                    note: sanitize::line(&note, 1024),
                });
                vec![Effect::Diff { chan }]
            }
            ServerMsg::Result { op, ok, message } => {
                if ok && matches!(op.as_str(), "decide" | "demo") {
                    return Vec::new();
                }
                vec![Effect::Notice(sanitize::line(
                    &format!("{}{}", if ok { "" } else { "Not done: " }, message),
                    256,
                ))]
            }
        }
    }

    /// Every agent once, running ones first (newest first), then the
    /// rest (newest first). An agent several channels sent is merged: the
    /// newest view wins, and it runs if any channel says it runs.
    pub fn listed(&self) -> Vec<Listed> {
        let mut out: Vec<Listed> = Vec::new();
        for (chan, r) in &self.remotes {
            for v in &r.sessions {
                // A placeholder names a pane or a process of one daemon:
                // merged only within one host.
                let same = |l: &Listed| {
                    l.view.key == v.key
                        && (v.transcript
                            || self.remotes.get(&l.chan).map(|x| x.host.as_str())
                                == Some(r.host.as_str()))
                };
                match out.iter_mut().find(|l| same(l)) {
                    Some(l) => {
                        if !l.sessions.contains(&r.session) {
                            l.sessions.push(r.session);
                        }
                        // A running view is never replaced by one that
                        // says the agent stopped: it runs if any daemon
                        // says so.
                        let newer = v.running == l.view.running && v.updated_ms > l.view.updated_ms;
                        if (v.running && !l.view.running) || newer {
                            l.view = v.clone();
                            l.chan = *chan;
                        }
                    }
                    None => out.push(Listed {
                        chan: *chan,
                        sessions: vec![r.session],
                        view: v.clone(),
                    }),
                }
            }
        }
        out.sort_by(|a, b| {
            b.view
                .running
                .cmp(&a.view.running)
                .then(b.view.updated_ms.cmp(&a.view.updated_ms))
                .then(a.view.key.cmp(&b.view.key))
        });
        out
    }

    /// The status segment: running agents only; `None` when none runs.
    /// The flag asks for the warning tone.
    pub fn status(&self) -> Option<(String, bool)> {
        self.status_pill().map(|p| (p.text, p.warn))
    }

    /// Everything the status item shows: its words, the warning tone, the
    /// short text beside the robot icon (the number of running agents, in
    /// both states) and, while agents wait, a tooltip that says how many
    /// of how many. `None` when none runs.
    pub fn status_pill(&self) -> Option<StatusPill> {
        let all: Vec<Listed> = self
            .listed()
            .into_iter()
            .filter(|l| l.view.running && l.view.state != State::Ended)
            .collect();
        if all.is_empty() {
            return None;
        }
        let n = all.len();
        let w = all.iter().filter(|l| waiting(&l.view)).count();
        Some(if w > 0 {
            StatusPill {
                text: format!("{w} agent{} waiting", if w == 1 { "" } else { "s" }),
                warn: true,
                short: n.to_string(),
                tooltip: Some(format!(
                    "{w} of {n} agent{} waiting",
                    if n == 1 { "" } else { "s" }
                )),
            }
        } else {
            StatusPill {
                text: format!("{n} agent{}", if n == 1 { "" } else { "s" }),
                warn: false,
                short: n.to_string(),
                tooltip: None,
            }
        })
    }

    /// The list panel's rows: Running (or the sentence that none runs),
    /// then Recent with its count, folded unless opened.
    pub fn rows(&self) -> Vec<RowView> {
        let listed = self.listed();
        let (running, recent): (Vec<&Listed>, Vec<&Listed>) =
            listed.iter().partition(|l| l.view.running);
        let mut out = Vec::new();
        if running.is_empty() {
            out.push(RowView {
                id: NONE_ROW.into(),
                title: NOTHING_RUNS.into(),
                detail: String::new(),
                group: RUNNING_GROUP.into(),
                badges: Vec::new(),
                attention: false,
            });
        }
        for l in running {
            out.push(self.row(l, RUNNING_GROUP));
        }
        if !recent.is_empty() {
            let group = format!("Recent ({})", recent.len());
            out.push(RowView {
                id: RECENT_ROW.into(),
                title: if self.recent_open {
                    "Hide the recent agents".into()
                } else {
                    format!(
                        "Show {} recent agent{}",
                        recent.len(),
                        if recent.len() == 1 { "" } else { "s" }
                    )
                },
                detail: String::new(),
                group: group.clone(),
                badges: Vec::new(),
                attention: false,
            });
            if self.recent_open {
                for l in recent {
                    out.push(self.row(l, &group));
                }
            }
        }
        out
    }

    fn row(&self, l: &Listed, group: &str) -> RowView {
        let s = &l.view;
        let mut badges = vec![name_of(s).to_owned()];
        if s.permissions > 0 {
            badges.push("permission".into());
        }
        if s.running && s.outside {
            badges.push("outside".into());
        }
        if s.demo {
            badges.push("demo".into());
        }
        let mut parts: Vec<String> = Vec::new();
        if s.demo {
            parts.push(s.state.label().to_owned());
        } else if s.running && s.outside {
            parts.push(match s.pid {
                Some(p) => format!("Running outside {}, pid {p}", crabitty_brand::PRODUCT_NAME),
                None => format!("Running outside {}", crabitty_brand::PRODUCT_NAME),
            });
        } else if s.running {
            parts.push(match (&s.session_name, s.tab) {
                (Some(n), Some(t)) => format!("Running in session {n}, tab {t}"),
                (Some(n), None) => format!("Running in session {n}"),
                _ => "Running in a session pane".into(),
            });
            if s.state != State::Unknown && s.state != State::Started {
                parts.push(s.state.label().to_owned());
            }
        } else if s.may_run {
            parts.push("Not running here; an agent runs in this folder".into());
        } else {
            parts.push("Not running".into());
        }
        if s.running && !s.transcript && !s.demo && has_transcripts(s.agent) {
            parts.push("transcript not known".into());
        }
        if let Some(c) = &s.cwd {
            parts.push(c.clone());
        }
        RowView {
            id: format!("{}/{}", l.chan, s.key),
            title: s.title.clone(),
            detail: parts.join(" \u{b7} "),
            group: group.to_owned(),
            badges,
            attention: s.running && waiting(s),
        }
    }

    /// What selecting a row does (Enter or a click; "Open"):
    /// - an agent running in a session pane: go to that pane;
    /// - running in another terminal: its transcript, read-only, with a
    ///   sentence that it cannot be resumed while it runs;
    /// - not running: resume it in the folder it worked in, unless an
    ///   agent of unknown transcript runs in that folder, the folder or
    ///   the session id is not known, or the same agent runs anywhere
    ///   (then the running one is the answer).
    ///
    /// Where a transcript would be shown and there is none to show (an
    /// agent without transcripts, a stopped one whose transcript is not
    /// known), a sentence says why instead of an empty panel.
    pub fn choose(&self, row: &str) -> Choice {
        match row {
            RECENT_ROW => return Choice::ToggleRecent,
            NONE_ROW => return Choice::Nothing,
            _ => {}
        }
        let Some((chan, key)) = Self::parse_row(row) else {
            return Choice::Nothing;
        };
        let listed = self.listed();
        let Some(l) = listed
            .iter()
            .find(|l| l.chan == chan && l.view.key == key)
            .or_else(|| listed.iter().find(|l| l.view.key == key))
        else {
            return Choice::Nothing;
        };
        let s = &l.view;
        let transcript = |note: Option<String>| Choice::Transcript {
            chan: l.chan,
            key: s.key.clone(),
            note,
        };
        let shows = has_transcripts(s.agent);
        if s.demo {
            return transcript(None);
        }
        if s.running {
            if s.outside {
                let note = outside_note(s.pid);
                return if shows {
                    transcript(Some(note))
                } else {
                    Choice::Refuse(note)
                };
            }
            return match (s.session, s.pane) {
                (Some(session), Some(pane)) => Choice::Focus {
                    chan: l.chan,
                    key: s.key.clone(),
                    sessions: l.sessions.clone(),
                    session,
                    pane,
                    name: s.session_name.clone(),
                },
                _ if shows => transcript(None),
                _ => Choice::Refuse("The pane this agent runs in is not known.".into()),
            };
        }
        if s.may_run {
            return if shows {
                transcript(Some(MAY_RUN.into()))
            } else {
                Choice::Refuse(MAY_RUN_SESSION.into())
            };
        }
        // An agent with transcripts is resumed only when this one is known.
        let known = s.transcript || !shows;
        let Some(argv) = resume_argv(s.agent, &s.session_id).filter(|_| known) else {
            return if s.transcript {
                transcript(None)
            } else {
                Choice::Refuse(cannot_resume(s))
            };
        };
        let Some(cwd) = s.cwd.as_deref().filter(|c| absolute(c)) else {
            return Choice::Refuse(
                "The folder this agent worked in is not known, so it cannot be resumed.".into(),
            );
        };
        Choice::Resume(Launch {
            argv,
            cwd: cwd.to_owned(),
        })
    }

    /// "Show Transcript" on a row: the transcript, whatever the agent does,
    /// or a sentence for an agent that has none.
    pub fn transcript_of(&self, row: &str) -> Option<Choice> {
        let (chan, key) = Self::parse_row(row)?;
        let listed = self.listed();
        let l = listed
            .iter()
            .find(|l| l.chan == chan && l.view.key == key)
            .or_else(|| listed.iter().find(|l| l.view.key == key))?;
        if !has_transcripts(l.view.agent) && !l.view.demo {
            return Some(Choice::Refuse(format!(
                "There is no transcript to show for {}.",
                title_of(&l.view)
            )));
        }
        let note = (l.view.running && l.view.outside).then(|| outside_note(l.view.pid));
        Some(Choice::Transcript {
            chan: l.chan,
            key: l.view.key.clone(),
            note,
        })
    }

    /// Splits a row id.
    pub fn parse_row(id: &str) -> Option<(u64, String)> {
        let (c, k) = id.split_once('/')?;
        Some((c.parse().ok()?, k.to_owned()))
    }

    /// The session view of a row.
    pub fn session(&self, chan: u64, key: &str) -> Option<&SessionView> {
        self.remotes
            .get(&chan)?
            .sessions
            .iter()
            .find(|s| s.key == key)
    }

    /// The transcript panel's title and text.
    pub fn transcript(&self, chan: u64, key: &str) -> (String, String) {
        let title = self.session(chan, key).map_or_else(
            || "Agent".to_owned(),
            |s| format!("{}: {}", title_of(s), s.title),
        );
        let Some(t) = self.remotes.get(&chan).and_then(|r| r.transcripts.get(key)) else {
            return (title, "No transcript yet.".into());
        };
        let mut text = String::new();
        for e in t {
            let who = match (e.role, e.kind) {
                (_, Kind::ToolCall) => format!("tool call {}", e.tool.as_deref().unwrap_or("")),
                (_, Kind::ToolResult) => "tool result".into(),
                (_, Kind::Thinking) => "thinking".into(),
                (Role::User, _) => "you".into(),
                (Role::Assistant, _) => "agent".into(),
                (Role::Tool, _) => "tool".into(),
                (Role::System, _) => "note".into(),
            };
            // No time: the component cannot tell the local time zone, and
            // a person reads times in local time, never UTC.
            text.push_str(&format!("{who}\n"));
            for l in e.text.lines() {
                text.push_str("    ");
                text.push_str(l);
                text.push('\n');
            }
            text.push('\n');
        }
        (title, text)
    }

    /// The confirm dialog of a held request: (title, detail).
    pub fn permission_prompt(&self, chan: u64, id: u64) -> Option<(String, String)> {
        let r = self.remotes.get(&chan)?;
        let p = r.permissions.get(&id)?;
        let who = r
            .sessions
            .iter()
            .find(|s| s.key == p.agent_session)
            .map_or_else(
                || "An agent".to_owned(),
                |s| format!("{} ({})", title_of(s), s.title),
            );
        Some((
            sanitize::line(&format!("{who} asks to use {}", p.tool), 120),
            sanitize::text(
                &format!(
                    "{}\n\nAllow sends the answer to the agent. Deny refuses it. Closing this asks the agent to fall back to its own prompt when the request times out.",
                    p.input_summary
                ),
                1024,
            ),
        ))
    }

    /// The message that answers a request.
    pub fn decide(&mut self, chan: u64, id: u64, allow: bool) -> Option<Vec<u8>> {
        let r = self.remotes.get_mut(&chan)?;
        if r.read_only {
            return None;
        }
        r.permissions.get(&id)?;
        Some(ClientMsg::Decide { id, allow }.encode())
    }

    /// The agent session a new prompt goes to: the shown one.
    pub fn prompt(&self, text: &str) -> Option<(u64, Vec<u8>)> {
        let (chan, key) = self.shown.clone()?;
        let s = self.session(chan, &key)?;
        if s.read_only || self.remotes.get(&chan)?.read_only {
            return None;
        }
        let text = sanitize::line(text, crate::schema::MAX_PROMPT);
        if text.is_empty() {
            return None;
        }
        Some((
            chan,
            ClientMsg::Prompt {
                agent_session: key,
                text,
            }
            .encode(),
        ))
    }

    /// The channel of a daemon session.
    pub fn chan_of(&self, session: u64) -> Option<u64> {
        self.remotes
            .iter()
            .find(|(_, r)| r.session == session)
            .map(|(c, _)| *c)
    }

    /// Scripted messages for trying the interface without a daemon (the
    /// "Agents: Demo" action): a pseudo channel 0.
    pub fn demo(&mut self, now_ms: u64) -> Vec<Effect> {
        self.connect(0, 0);
        let view = |key: &str, agent, state, title: &str, perms| SessionView {
            key: key.into(),
            agent,
            session_id: key.split_once(':').map_or(key, |x| x.1).into(),
            state,
            title: title.into(),
            cwd: Some("/home/demo/parser".into()),
            pane: None,
            session: Some(0),
            in_pane: false,
            read_only: false,
            demo: true,
            updated_ms: now_ms,
            permissions: perms,
            entries: 3,
            running: true,
            transcript: true,
            ..SessionView::default()
        };
        let e = |seq, role, kind, text: &str, tool: Option<&str>| Entry {
            seq,
            role,
            kind,
            text: text.into(),
            tool: tool.map(Into::into),
            time_ms: Some(now_ms),
        };
        let msgs = vec![
            ServerMsg::Hello {
                schema: crate::schema::SCHEMA,
                read_only: false,
                demo: true,
                can_decide: true,
            },
            ServerMsg::Sessions {
                sessions: vec![
                    view(
                        "claude:demo-claude",
                        Agent::Claude,
                        State::Permission,
                        "Claude Code demo",
                        1,
                    ),
                    view(
                        "codex:demo-codex",
                        Agent::Codex,
                        State::Working,
                        "Codex demo",
                        0,
                    ),
                ],
            },
            ServerMsg::Transcript {
                agent_session: "claude:demo-claude".into(),
                from: 0,
                entries: vec![
                    e(
                        0,
                        Role::User,
                        Kind::Text,
                        "The parser tests fail on Windows line endings. Fix them.",
                        None,
                    ),
                    e(
                        1,
                        Role::Assistant,
                        Kind::ToolCall,
                        "file_path: src/lines.rs",
                        Some("Read"),
                    ),
                    e(
                        2,
                        Role::Assistant,
                        Kind::Text,
                        "Now I'd like to run the whole test suite.",
                        None,
                    ),
                ],
                more: false,
            },
            ServerMsg::Permission {
                id: 1,
                agent_session: "claude:demo-claude".into(),
                tool: "Bash".into(),
                input_summary: "command: cargo test --workspace".into(),
                expires_ms: now_ms + 120_000,
            },
        ];
        let mut out = Vec::new();
        for m in msgs {
            out.extend(self.apply(0, m));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sv(key: &str, state: State, perms: u32) -> SessionView {
        SessionView {
            key: key.into(),
            agent: Agent::Claude,
            session_id: "s".into(),
            state,
            title: "proj".into(),
            cwd: Some("/w".into()),
            pane: Some(1),
            session: Some(1),
            in_pane: true,
            read_only: false,
            demo: false,
            updated_ms: 1,
            permissions: perms,
            entries: 0,
            running: true,
            transcript: true,
            session_name: Some("work".into()),
            tab: Some(2),
            ..SessionView::default()
        }
    }

    #[test]
    fn status_counts_waiting_agents() {
        let mut m = Model::default();
        assert_eq!(m.status(), None);
        m.connect(5, 1);
        m.apply(
            5,
            ServerMsg::Sessions {
                sessions: vec![sv("claude:a", State::Working, 0)],
            },
        );
        assert_eq!(m.status(), Some(("1 agent".into(), false)));
        m.apply(
            5,
            ServerMsg::Status {
                session: sv("claude:b", State::Waiting, 0),
            },
        );
        m.apply(
            5,
            ServerMsg::Status {
                session: sv("claude:a", State::Working, 1),
            },
        );
        assert_eq!(m.status(), Some(("2 agents waiting".into(), true)));
        assert_eq!(m.rows().len(), 2);
    }

    /// Broken, the short text beside the robot would not be the number of
    /// running agents in both states, the waiting state would lose its
    /// warning tone, or the tooltip would not say how many of how many
    /// wait.
    #[test]
    fn the_status_pill_counts_running_agents_beside_the_icon() {
        let mut m = Model::default();
        assert_eq!(m.status_pill(), None);
        m.connect(5, 1);
        m.apply(
            5,
            ServerMsg::Sessions {
                sessions: vec![
                    sv("claude:a", State::Working, 0),
                    sv("claude:b", State::Working, 0),
                    sv("claude:c", State::Working, 0),
                ],
            },
        );
        assert_eq!(
            m.status_pill(),
            Some(StatusPill {
                text: "3 agents".into(),
                warn: false,
                short: "3".into(),
                tooltip: None,
            })
        );
        m.apply(
            5,
            ServerMsg::Status {
                session: sv("claude:b", State::Waiting, 1),
            },
        );
        assert_eq!(
            m.status_pill(),
            Some(StatusPill {
                text: "1 agent waiting".into(),
                warn: true,
                short: "3".into(),
                tooltip: Some("1 of 3 agents waiting".into()),
            })
        );
        assert_eq!(m.status(), Some(("1 agent waiting".into(), true)));
    }

    #[test]
    fn hostile_daemon_text_is_cleaned_and_capped() {
        let mut m = Model::default();
        m.connect(1, 1);
        let mut v = sv("claude:a", State::Working, 0);
        v.title = "\u{1b}]0;x\u{7}title\u{202e}".into();
        m.apply(1, ServerMsg::Status { session: v });
        assert_eq!(m.rows()[0].title, "]0;xtitle");
        m.apply(
            1,
            ServerMsg::Transcript {
                agent_session: "claude:a".into(),
                from: 0,
                entries: vec![Entry {
                    seq: 0,
                    role: Role::Assistant,
                    kind: Kind::Text,
                    text: format!("\u{1b}[2J{}", "x".repeat(10_000)),
                    tool: None,
                    time_ms: None,
                }],
                more: false,
            },
        );
        let (_, text) = m.transcript(1, "claude:a");
        assert!(!text.contains('\u{1b}'));
        assert!(text.len() < SHOW_TEXT + 100);
        // Junk and unknown channels are ignored.
        assert!(m.receive(1, b"{\"type\":\"nope\"}").is_empty());
        let r = ServerMsg::Result {
            op: "x".into(),
            ok: false,
            message: "y".into(),
        };
        assert!(m.apply(9, r).is_empty());
    }

    #[test]
    fn permissions_ask_once_and_close() {
        let mut m = Model::default();
        m.connect(1, 1);
        m.apply(
            1,
            ServerMsg::Sessions {
                sessions: vec![sv("claude:a", State::Permission, 1)],
            },
        );
        let p = ServerMsg::Permission {
            id: 4,
            agent_session: "claude:a".into(),
            tool: "Bash".into(),
            input_summary: "command: rm -rf build".into(),
            expires_ms: 0,
        };
        assert!(
            m.apply(1, p.clone())
                .contains(&Effect::Ask { chan: 1, id: 4 })
        );
        assert!(
            !m.apply(1, p).contains(&Effect::Ask { chan: 1, id: 4 }),
            "once"
        );
        let (title, detail) = m.permission_prompt(1, 4).unwrap();
        assert_eq!(title, "Claude Code (proj) asks to use Bash");
        assert!(detail.starts_with("command: rm -rf build"));
        let d = ClientMsg::decode(&m.decide(1, 4, true).unwrap()).unwrap();
        assert_eq!(d, ClientMsg::Decide { id: 4, allow: true });
        let e = m.apply(
            1,
            ServerMsg::PermissionClosed {
                id: 4,
                outcome: Outcome::Timeout,
            },
        );
        assert!(e.contains(&Effect::Closed {
            chan: 1,
            id: 4,
            outcome: Outcome::Timeout
        }));
        assert_eq!(m.decide(1, 4, true), None);
    }

    #[test]
    fn a_read_only_connection_is_never_asked() {
        let mut m = Model::default();
        m.connect(1, 1);
        m.apply(
            1,
            ServerMsg::Hello {
                schema: 1,
                read_only: true,
                demo: false,
                can_decide: false,
            },
        );
        let e = m.apply(
            1,
            ServerMsg::Permission {
                id: 1,
                agent_session: "claude:a".into(),
                tool: "Bash".into(),
                input_summary: String::new(),
                expires_ms: 0,
            },
        );
        assert!(!e.iter().any(|x| matches!(x, Effect::Ask { .. })));
        m.shown = Some((1, "claude:a".into()));
        assert_eq!(m.prompt("hi"), None);
    }

    #[test]
    fn transcripts_dedupe_and_render() {
        let mut m = Model::default();
        m.connect(1, 1);
        m.apply(
            1,
            ServerMsg::Sessions {
                sessions: vec![sv("claude:a", State::Working, 0)],
            },
        );
        let e = |seq| Entry {
            seq,
            role: Role::User,
            kind: Kind::Text,
            text: format!("line {seq}\nsecond"),
            tool: None,
            time_ms: Some(3_723_000),
        };
        for _ in 0..2 {
            m.apply(
                1,
                ServerMsg::Transcript {
                    agent_session: "claude:a".into(),
                    from: 0,
                    entries: vec![e(0), e(1)],
                    more: false,
                },
            );
        }
        let (title, text) = m.transcript(1, "claude:a");
        assert_eq!(title, "Claude Code: proj");
        assert_eq!(text.matches("line ").count(), 2);
        // Broken, a time in UTC would be shown to a person.
        assert!(
            text.starts_with("you\n    line 0\n    second\n"),
            "{text:?}"
        );
        m.shown = Some((1, "claude:a".into()));
        let (chan, b) = m.prompt("run\u{1b} it").unwrap();
        assert_eq!(chan, 1);
        assert_eq!(
            ClientMsg::decode(&b),
            Some(ClientMsg::Prompt {
                agent_session: "claude:a".into(),
                text: "run it".into()
            })
        );
    }

    #[test]
    fn demo_feeds_the_same_views() {
        let mut m = Model::default();
        let e = m.demo(0);
        assert!(e.contains(&Effect::Ask { chan: 0, id: 1 }));
        assert_eq!(m.status(), Some(("1 agent waiting".into(), true)));
        assert!(
            m.transcript(0, "claude:demo-claude")
                .1
                .contains("whole test suite")
        );
        assert_eq!(
            Model::parse_row(&m.rows()[0].id),
            Some((0, "claude:demo-claude".into()))
        );
    }

    fn stopped(key: &str, updated_ms: u64) -> SessionView {
        let mut v = sv(key, State::Ended, 0);
        v.running = false;
        v.pane = None;
        v.session = None;
        v.in_pane = false;
        v.read_only = true;
        v.session_name = None;
        v.tab = None;
        v.session_id = key.split_once(':').unwrap().1.into();
        v.cwd = Some("/home/u/proj  two".into());
        v.updated_ms = updated_ms;
        v
    }

    /// Broken, a window attached to three sessions of one daemon would
    /// list every agent three times (the owner's report), or a pane's
    /// placeholder of one computer would be merged with another's.
    #[test]
    fn every_agent_is_listed_once_however_many_sessions_are_attached() {
        let mut m = Model::default();
        for (chan, session) in [(1, 10), (2, 11), (3, 12)] {
            m.connect_on(chan, session, "laptop");
            m.apply(
                chan,
                ServerMsg::Sessions {
                    sessions: vec![sv("claude:a", State::Working, 0), stopped("claude:b", 5)],
                },
            );
        }
        let l = m.listed();
        assert_eq!(l.len(), 2, "{l:?}");
        assert_eq!(l[0].sessions, vec![10, 11, 12]);
        m.recent_open = true;
        let rows = m.rows();
        assert_eq!(
            rows.iter().filter(|r| r.id.ends_with("/claude:a")).count(),
            1
        );
        assert_eq!(
            rows.iter().filter(|r| r.id.ends_with("/claude:b")).count(),
            1
        );
        // Placeholders (no transcript) are merged within one host only.
        let mut p = sv("claude:pane-7", State::Started, 0);
        p.transcript = false;
        m.connect_on(4, 20, "other-box");
        m.apply(1, ServerMsg::Status { session: p.clone() });
        m.apply(2, ServerMsg::Status { session: p.clone() });
        m.apply(4, ServerMsg::Status { session: p });
        let n = m
            .listed()
            .iter()
            .filter(|l| l.view.key == "claude:pane-7")
            .count();
        assert_eq!(n, 2);
    }

    /// Broken, stopped agents would be counted in the status segment or
    /// listed among the running ones, Recent would start unfolded or
    /// without its count, or the empty Running group would say nothing.
    #[test]
    fn running_first_recent_folded_with_its_count() {
        let mut m = Model::default();
        m.connect(1, 1);
        m.apply(
            1,
            ServerMsg::Sessions {
                sessions: vec![stopped("claude:b", 5), stopped("codex:c", 9)],
            },
        );
        assert_eq!(m.status(), None, "nothing runs");
        let rows = m.rows();
        assert_eq!(rows[0].id, NONE_ROW);
        assert_eq!(rows[0].title, NOTHING_RUNS);
        assert_eq!(rows[1].id, RECENT_ROW);
        assert_eq!(rows[1].group, "Recent (2)");
        assert_eq!(rows[1].title, "Show 2 recent agents");
        assert_eq!(rows.len(), 2, "folded");
        assert_eq!(m.choose(RECENT_ROW), Choice::ToggleRecent);
        m.recent_open = true;
        let rows = m.rows();
        assert_eq!(rows.len(), 4);
        assert!(rows[2].id.ends_with("codex:c"), "newest first: {rows:?}");
        assert!(rows[2].detail.starts_with("Not running"));
        m.apply(
            1,
            ServerMsg::Status {
                session: sv("claude:a", State::Waiting, 0),
            },
        );
        assert_eq!(m.status(), Some(("1 agent waiting".into(), true)));
        let rows = m.rows();
        assert_eq!(rows[0].group, RUNNING_GROUP);
        assert_eq!(
            rows[0].detail,
            "Running in session work, tab 2 \u{b7} waiting for input \u{b7} /w"
        );
    }

    /// Broken, selecting a running agent would resume it a second time, an
    /// agent in another terminal would be offered for resuming, or a
    /// stopped one would start in the wrong folder or with the wrong
    /// command.
    #[test]
    fn the_three_kinds_of_row_and_what_selecting_them_does() {
        let mut m = Model::default();
        m.connect(1, 10);
        m.connect(2, 11);
        let mut out = sv("codex:o", State::Working, 0);
        out.agent = Agent::Codex;
        out.session_id = "o".into();
        out.outside = true;
        out.pane = None;
        out.session = None;
        out.pid = Some(4242);
        let mut win = stopped("claude:0b8c7c2e-3f1a-4c55-9d7e-1a2b3c4d5e6f", 3);
        win.cwd = Some(r"C:\Users\u\proj".into());
        m.apply(
            1,
            ServerMsg::Sessions {
                sessions: vec![
                    sv("claude:a", State::Working, 0),
                    out,
                    stopped("claude:0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b", 5),
                    win,
                ],
            },
        );
        m.apply(
            2,
            ServerMsg::Sessions {
                sessions: vec![sv("claude:a", State::Working, 0)],
            },
        );
        // In a pane: go there.
        assert_eq!(
            m.choose("1/claude:a"),
            Choice::Focus {
                chan: 1,
                key: "claude:a".into(),
                sessions: vec![10, 11],
                session: 1,
                pane: 1,
                name: Some("work".into()),
            }
        );
        // Outside: the transcript, with the sentence; never a resume.
        assert_eq!(
            m.choose("1/codex:o"),
            Choice::Transcript {
                chan: 1,
                key: "codex:o".into(),
                note: Some(
                    "This agent is running in another terminal (pid 4242). It cannot be resumed here while it runs."
                        .into()
                ),
            }
        );
        // Stopped: resumed in the folder its transcript records, exactly.
        assert_eq!(
            m.choose("1/claude:0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b"),
            Choice::Resume(Launch {
                argv: vec![
                    "claude".into(),
                    "--resume".into(),
                    "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b".into()
                ],
                cwd: "/home/u/proj  two".into(),
            })
        );
        assert_eq!(
            m.choose("1/claude:0b8c7c2e-3f1a-4c55-9d7e-1a2b3c4d5e6f"),
            Choice::Resume(Launch {
                argv: vec![
                    "claude".into(),
                    "--resume".into(),
                    "0b8c7c2e-3f1a-4c55-9d7e-1a2b3c4d5e6f".into()
                ],
                cwd: r"C:\Users\u\proj".into(),
            })
        );
        assert_eq!(
            resume_argv(Agent::Codex, "0199a1b2"),
            Some(vec!["codex".into(), "resume".into(), "0199a1b2".into()])
        );
        assert_eq!(resume_argv(Agent::Claude, "pid-12"), None);
        assert_eq!(resume_argv(Agent::Claude, "--x y"), None);
        // "Show Transcript" is there for a running agent too.
        assert!(matches!(
            m.transcript_of("1/claude:a"),
            Some(Choice::Transcript { note: None, .. })
        ));
    }

    /// Broken, an agent that runs (here, as another daemon says) would be
    /// resumed again, a transcript that may be a running agent's would be
    /// resumed, or one without a folder would start somewhere else.
    #[test]
    fn a_live_id_or_an_unknown_folder_is_never_resumed() {
        let mut m = Model::default();
        m.connect(1, 10);
        m.connect(2, 11);
        let key = "claude:0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        m.apply(
            1,
            ServerMsg::Sessions {
                sessions: vec![stopped(key, 9)],
            },
        );
        let mut live = sv(key, State::Working, 0);
        live.updated_ms = 1;
        m.apply(
            2,
            ServerMsg::Sessions {
                sessions: vec![live],
            },
        );
        assert!(
            matches!(m.choose(&format!("1/{key}")), Choice::Focus { pane: 1, .. }),
            "{:?}",
            m.choose(&format!("1/{key}"))
        );
        let mut m = Model::default();
        m.connect(1, 10);
        let mut maybe = stopped(key, 9);
        maybe.may_run = true;
        m.apply(
            1,
            ServerMsg::Sessions {
                sessions: vec![maybe],
            },
        );
        assert_eq!(
            m.choose(&format!("1/{key}")),
            Choice::Transcript {
                chan: 1,
                key: key.into(),
                note: Some(MAY_RUN.into())
            }
        );
        let mut nowhere = stopped(key, 9);
        nowhere.cwd = None;
        nowhere.may_run = false;
        m.apply(
            1,
            ServerMsg::Sessions {
                sessions: vec![nowhere],
            },
        );
        assert!(matches!(m.choose(&format!("1/{key}")), Choice::Refuse(_)));
        assert_eq!(
            folder_gone("/gone/x"),
            "The folder this agent worked in no longer exists: /gone/x"
        );
    }

    /// Broken, "Start Claude Code Here" in the person's own window would be
    /// refused for want of a `workspaces` entry (the daemon's rule for
    /// another device), or would start without a folder.
    #[test]
    fn a_start_in_the_own_window_needs_only_a_folder() {
        assert_eq!(
            start(Agent::Claude, Some("/anywhere/at/all")),
            Ok(Launch {
                argv: vec!["claude".into()],
                cwd: "/anywhere/at/all".into()
            })
        );
        assert_eq!(
            start(Agent::Codex, Some(r"D:\work")).map(|l| l.argv),
            Ok(vec!["codex".to_owned()])
        );
        assert!(start(Agent::Claude, None).is_err());
        assert!(start(Agent::Claude, Some("relative")).is_err());
        assert_eq!(OpenIn::parse("split"), OpenIn::Split);
        assert_eq!(OpenIn::parse("window"), OpenIn::Window);
        assert_eq!(OpenIn::parse("tab"), OpenIn::Tab);
        assert_eq!(OpenIn::parse("junk"), OpenIn::Tab);
    }

    /// Broken, a folder with two spaces in a row would be resumed in
    /// another folder, or a hostile folder with a line break kept.
    #[test]
    fn folders_are_kept_exactly_or_dropped() {
        let mut m = Model::default();
        m.connect(1, 1);
        let mut v = stopped("claude:a1", 1);
        v.cwd = Some("/a\nb".into());
        m.apply(1, ServerMsg::Status { session: v });
        assert_eq!(m.session(1, "claude:a1").unwrap().cwd, None);
        m.apply(
            1,
            ServerMsg::Status {
                session: stopped("claude:a2", 1),
            },
        );
        assert_eq!(
            m.session(1, "claude:a2").unwrap().cwd.as_deref(),
            Some("/home/u/proj  two")
        );
    }

    /// A stopped row of another agent.
    fn stopped_of(agent: Agent, id: &str) -> SessionView {
        let mut v = stopped(&format!("{}:{id}", agent.name()), 5);
        v.agent = agent;
        v.agent_name = Some(agent.name().into());
        v.transcript = has_transcripts(agent);
        v
    }

    fn choice_of(v: SessionView) -> Choice {
        let mut m = Model::default();
        m.connect(1, 10);
        let row = format!("1/{}", v.key);
        m.apply(1, ServerMsg::Sessions { sessions: vec![v] });
        m.choose(&row)
    }

    /// Broken, a stopped Copilot CLI or Antigravity session would open an
    /// empty transcript instead of being resumed, or one that cannot be
    /// resumed would do the same instead of saying so.
    #[test]
    fn agents_without_transcripts_are_resumed_or_say_why_not() {
        for (agent, argv) in [
            (Agent::Copilot, vec!["copilot", "--resume=0199a1b2"]),
            (
                Agent::Antigravity,
                vec!["agy", "--conversation", "0199a1b2"],
            ),
        ] {
            assert_eq!(
                choice_of(stopped_of(agent, "0199a1b2")),
                Choice::Resume(Launch {
                    argv: argv.into_iter().map(str::to_owned).collect(),
                    cwd: "/home/u/proj  two".into(),
                })
            );
            // A row that only stood for a process, or an id that would
            // read as an option.
            for id in ["pid-12", "pane-7", "--yolo"] {
                match choice_of(stopped_of(agent, id)) {
                    Choice::Refuse(why) => {
                        assert!(why.contains(agent.title()), "{why}");
                        assert!(why.contains("is not known"), "{why}");
                    }
                    other => panic!("{agent:?} {id}: {other:?}"),
                }
            }
            let mut nowhere = stopped_of(agent, "0199a1b2");
            nowhere.cwd = None;
            assert!(matches!(choice_of(nowhere), Choice::Refuse(_)));
            let mut maybe = stopped_of(agent, "0199a1b2");
            maybe.may_run = true;
            assert_eq!(choice_of(maybe), Choice::Refuse(MAY_RUN_SESSION.into()));
        }
        assert_eq!(
            choice_of(stopped_of(Agent::Opencode, "0199a1b2")),
            Choice::Refuse("opencode cannot be resumed from here.".into())
        );
        // An agent with transcripts whose own is not known: a sentence too,
        // and never a resume.
        let mut lost = stopped_of(Agent::Claude, "0199a1b2");
        lost.transcript = false;
        assert!(matches!(choice_of(lost), Choice::Refuse(_)));
        // The window refuses an id that starts like an option, as the
        // service does.
        assert_eq!(
            choice_of(stopped_of(Agent::Claude, "--yolo")),
            Choice::Transcript {
                chan: 1,
                key: "claude:--yolo".into(),
                note: None
            }
        );
    }

    /// Broken, a running agent of the three later ones would open an empty
    /// transcript, or its row would complain of a transcript that nobody
    /// expects.
    #[test]
    fn running_agents_without_transcripts() {
        let mut v = sv("copilot:pid-9", State::Unknown, 0);
        v.agent = Agent::Copilot;
        v.session_id = "pid-9".into();
        v.transcript = false;
        let mut m = Model::default();
        m.connect(1, 10);
        m.apply(
            1,
            ServerMsg::Sessions {
                sessions: vec![v.clone()],
            },
        );
        assert_eq!(
            m.rows()[0].detail,
            "Running in session work, tab 2 \u{b7} /w"
        );
        assert!(matches!(m.choose("1/copilot:pid-9"), Choice::Focus { .. }));
        assert_eq!(
            m.transcript_of("1/copilot:pid-9"),
            Some(Choice::Refuse(
                "There is no transcript to show for Copilot CLI.".into()
            ))
        );
        v.outside = true;
        v.pane = None;
        v.session = None;
        v.pid = Some(9);
        assert_eq!(choice_of(v), Choice::Refuse(outside_note(Some(9))));
    }

    /// Broken, a program the person counts as an agent, or an agent of a
    /// newer version, would be shown as "other" or with text that was not
    /// cleaned.
    #[test]
    fn an_agent_this_build_does_not_know_keeps_its_name() {
        let mut v = sv("aider:pane-1", State::Unknown, 0);
        v.agent = Agent::Other;
        v.agent_name = Some("aider\u{1b}[2J\u{202e}".into());
        v.transcript = false;
        let mut m = Model::default();
        m.connect(1, 10);
        // As it comes over the channel from a newer peer.
        let bytes = ServerMsg::Sessions {
            sessions: vec![v.clone()],
        }
        .encode();
        m.receive(1, &bytes);
        assert_eq!(m.rows()[0].badges, ["aider[2J"]);
        assert_eq!(m.transcript(1, "aider:pane-1").0, "aider[2J: proj");
        v.agent_name = None;
        assert_eq!((name_of(&v), title_of(&v)), ("other", "Agent"));
        assert!(start(Agent::Other, Some("/w")).is_err());
        let mut gone = stopped_of(Agent::Other, "0199a1b2");
        gone.agent_name = Some("aider".into());
        assert_eq!(
            choice_of(gone),
            Choice::Refuse("aider cannot be resumed from here.".into())
        );
    }

    /// Broken, "Start opencode Here" (or an action this build does not
    /// know) would start another agent.
    #[test]
    fn each_start_action_starts_its_own_agent() {
        for a in Agent::KNOWN {
            assert_eq!(start_agent(&format!("start-{}", a.name())), Some(a));
            assert_eq!(start(a, Some("/w")).unwrap().argv, [a.name()]);
        }
        for other in [
            "start-",
            "start-other",
            "start-gemini",
            "start-claude.exe",
            "install-claude",
            "claude",
        ] {
            assert_eq!(start_agent(other), None, "{other}");
        }
    }
}
