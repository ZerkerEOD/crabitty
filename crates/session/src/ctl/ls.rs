//! `ls` output (spec 8.1, 8.2): a table for people, and the versioned
//! `--json` object for programs.
//!
//! **`--json`, version 1** (one object, then a newline):
//!
//! ```json
//! {"v":1,"sessions":[{"id":7,"name":"work","tabs":2,"panes":3,"cols":120,"rows":40,
//!   "policy":"smallest","clients":1,"created_ms":1763300000000,
//!   "last_attached_ms":1763300500000,"dormant":false,"tmux":false,"kind":"session",
//!   "last_active_ms":1763300600000,"running":false}],
//!  "windows":[{"kind":"window","name":"default-1","tabs":1,"panes":2,"title":"vim"}]}
//! ```
//!
//! - `v`: the schema version. Fields are only added within version 1;
//!   consumers ignore fields they do not know.
//! - `id` (number): the daemon's session id (spec 3.4; the only place ids
//!   are shown). `name` (string): the session name, sanitised (control and
//!   bidirectional-formatting characters removed).
//! - `tabs`, `panes`, `clients` (numbers); `cols`, `rows` (numbers): the
//!   session size in cells; `policy` (string): `smallest`, `active`,
//!   `largest` or `fixed:COLSxROWS`.
//! - `created_ms` (number) and `last_attached_ms` (number or `null`): wall
//!   clock milliseconds since the Unix epoch, as the daemon reports them.
//! - `dormant` (boolean): saved but not running (listed with `--all`);
//!   `tmux` (boolean): an adopted tmux session. `kind` (string):
//!   `session`.
//! - `last_active_ms` (number or `null`): the last input to or output of
//!   any pane, attach or detach, in wall clock milliseconds since the Unix
//!   epoch; `null` when the daemon does not know it. `running` (boolean):
//!   a pane runs a program, or the daemon cannot tell for one.
//! - `windows`: the open windows of this desktop that are not sessions
//!   yet, as the running window instance answers them; empty when none
//!   runs and for `-H HOST`. `kind` (string): `window`. `name` (string):
//!   the window's name, which `attach -t` and `promote -t` take. `tabs`,
//!   `panes` (numbers). `title` (string): the window's title, sanitised.
//!   A window has no id, size, clients or times: it is not a session.
//!
//! - With `--panes` (and `--json`): each live session's `positions`, and
//!   `service` at the top level: `{"automation":true}` when the session
//!   daemon has the commands of programs that drive sessions.
//!   Then the panes come from one tree request on the connection that
//!   listed the sessions (no control attachment, nothing in the access
//!   log), and each position also has `pid`, `cwd`, `program`, `title`,
//!   `tab_name` (its tab's own name, or `null`), `exited`, `exit_code`, `exit_signal`, `held`, `running`, `cols`,
//!   `rows` and `focused`; `untrusted` names the paths of the text a
//!   program in a pane chose. Against an older service (`"automation":
//!   false`) the positions are read as before, without those keys.
//!
//! The JSON Schema is [`SCHEMA`] (`ls-schema.json` next to this file).

use std::fmt::Write as _;

use std::collections::HashMap;

use crabitty_ipc::WindowInfo;
use crabitty_session_proto::automation::{TreePane2, TreeSession2};
use crabitty_session_proto::msg::{ControlMsg, SessionInfo};
use crabitty_session_proto::overview::PROGRAM_MAX;
use crabitty_session_proto::text::{NAME_MAX, PATH_MAX, TITLE_MAX, sanitize};

use super::control::{CtlError, PanePos};

/// What marks an open window that is not a session yet in the table.
pub(crate) const WINDOW_MARK: &str = "open window, not a session yet";

/// The JSON Schema of the `--json` object (version 1). Shipped as the
/// documentation of the format; the tests hold the output to it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("ls-schema.json");

/// A JSON string literal: `"`, `\` and control characters escaped (the
/// text is sanitised first, so only `"` and `\` remain to escape).
fn json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The `--json` text for `sessions` and the open windows that are not
/// sessions yet, with its final newline.
pub(crate) fn json(sessions: &[SessionInfo], windows: &[WindowInfo]) -> String {
    json_with(sessions, windows, None)
}

/// [`json`], and with `panes` (`ls --panes`) each listed session's panes:
/// `"positions":[{"tab":1,"tab_id":7,"pane":2,"id":12}]`, the positions a
/// control target names them by (the walk of `control::walk`).
pub(crate) fn json_with(
    sessions: &[SessionInfo],
    windows: &[WindowInfo],
    panes: Option<&std::collections::HashMap<u64, Vec<super::control::PanePos>>>,
) -> String {
    build(sessions, windows, panes.map(Positions::Plain), None)
}

/// The paths of the text of `ls --panes` that a program in a pane chose.
///
/// A tab's own name is listed too: besides your own commands, an attached
/// client that may write renames a tab (a read-write peer from another
/// account included: `sessiond::intents::guest_intent_allowed` allows
/// `RenameTab`), and an adopted tmux session's window names come from tmux.
pub(crate) const UNTRUSTED: [&str; 4] = [
    "sessions[].positions[].cwd",
    "sessions[].positions[].program",
    "sessions[].positions[].title",
    "sessions[].positions[].tab_name",
];

/// One pane of `ls --panes`: its position, its facts, and its tab's own
/// name (`None`: the tab has none).
pub(crate) type Fact = (PanePos, TreePane2, Option<String>);

/// Each session's panes with their facts, by session id.
pub(crate) type Facts = HashMap<u64, Vec<Fact>>;

/// `ls --json --panes` against a service that has the commands of
/// programs that drive sessions: the positions with each pane's facts,
/// `"service":{"automation":true}` and the untrusted paths.
pub(crate) fn json_facts(
    sessions: &[SessionInfo],
    windows: &[WindowInfo],
    facts: &Facts,
) -> String {
    build(sessions, windows, Some(Positions::Facts(facts)), Some(true))
}

/// `ls --json --panes` against an older service: the positions as before
/// and `"service":{"automation":false}`.
pub(crate) fn json_older(
    sessions: &[SessionInfo],
    windows: &[WindowInfo],
    panes: &HashMap<u64, Vec<PanePos>>,
) -> String {
    build(
        sessions,
        windows,
        Some(Positions::Plain(panes)),
        Some(false),
    )
}

/// Asks for the tree of the sessions with every pane's process facts (one
/// `TreeRequest2` on `port`, the connection that listed the sessions) and
/// numbers each session's panes by the one walk of the targets.
pub(crate) fn tree_facts(port: &mut dyn super::port::Port) -> Result<Facts, CtlError> {
    let reply = port
        .control(ControlMsg::TreeRequest2 { dormant: false })
        .map_err(|e| match e {
            crabitty_session_client::ClientError::Daemon { code, message } => {
                CtlError::Daemon { code, message }
            }
            other => CtlError::Client(other),
        })?;
    let ControlMsg::SessionTree2 { sessions, .. } = reply else {
        return Err(CtlError::Failed(
            "unexpected answer from the session daemon".into(),
        ));
    };
    Ok(sessions.into_iter().map(numbered).collect())
}

/// A session of the tree as its id and its tabs' panes with their
/// positions. Parked panes have no position and are left out.
fn numbered(s: TreeSession2) -> (u64, Vec<Fact>) {
    let order = s.tabs.iter().map(|t| {
        (
            t.tab.0,
            t.panes.iter().map(|p| p.pane.pane).collect::<Vec<_>>(),
        )
    });
    let positions = super::target::number(order);
    let panes = s.tabs.into_iter().flat_map(|t| {
        let name = t.name;
        t.panes.into_iter().map(move |p| (p, name.clone()))
    });
    (
        s.info.id.0,
        positions
            .into_iter()
            .zip(panes)
            .map(|(pos, (p, name))| (pos, p, name))
            .collect(),
    )
}

/// Where `build` takes the positions from.
enum Positions<'a> {
    Plain(&'a HashMap<u64, Vec<PanePos>>),
    Facts(&'a Facts),
}

/// A string a program in a pane chose, as a JSON string: cleaned and cut
/// as the service does, and with invisible and direction-changing
/// characters escaped ([`super::control::json_text`]).
fn json_untrusted(out: &mut String, s: &str, max: usize) {
    out.push_str(&super::control::json_text(&serde_json::Value::from(
        sanitize(s, max),
    )));
}

fn json_opt<T: std::fmt::Display>(out: &mut String, v: Option<T>) {
    match v {
        Some(v) => {
            let _ = write!(out, "{v}");
        }
        None => out.push_str("null"),
    }
}

/// One position with its facts.
fn fact_json(o: &mut String, p: &PanePos, f: &TreePane2, tab_name: Option<&str>) {
    let _ = write!(
        o,
        "{{\"tab\":{},\"tab_id\":{},\"pane\":{},\"id\":{},\"pid\":",
        p.tab, p.tab_id, p.pane, p.id.0
    );
    json_opt(o, f.pid);
    o.push_str(",\"cwd\":");
    match &f.pane.cwd {
        Some(c) => json_untrusted(o, c, PATH_MAX),
        None => o.push_str("null"),
    }
    o.push_str(",\"program\":");
    if f.pane.program.is_empty() {
        o.push_str("null");
    } else {
        json_untrusted(o, &f.pane.program, PROGRAM_MAX);
    }
    o.push_str(",\"title\":");
    json_untrusted(o, &f.pane.title, TITLE_MAX);
    o.push_str(",\"tab_name\":");
    match tab_name {
        Some(n) => json_untrusted(o, n, TITLE_MAX),
        None => o.push_str("null"),
    }
    let _ = write!(
        o,
        ",\"exited\":{},\"exit_code\":",
        f.pane.exited || f.exit.is_some()
    );
    json_opt(o, f.exit.and_then(|e| e.code));
    o.push_str(",\"exit_signal\":");
    json_opt(o, f.exit.and_then(|e| e.signal));
    let _ = write!(o, ",\"held\":{},\"running\":", f.held);
    json_opt(o, f.pane.running);
    let _ = write!(
        o,
        ",\"cols\":{},\"rows\":{},\"focused\":{}}}",
        f.pane.cols, f.pane.rows, f.pane.focused
    );
}

/// The `--json` text: the sessions (with `positions` for the ones `panes`
/// has), the windows, and with `service` that key and, when it has the
/// commands of programs that drive sessions, the untrusted paths.
fn build(
    sessions: &[SessionInfo],
    windows: &[WindowInfo],
    panes: Option<Positions<'_>>,
    service: Option<bool>,
) -> String {
    let mut o = String::from("{\"v\":1,\"sessions\":[");
    sessions_json(&mut o, sessions, panes.as_ref());
    o.push_str("],\"windows\":[");
    for (i, w) in windows.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        o.push_str("{\"kind\":\"window\",\"name\":");
        json_string(&mut o, &sanitize(&w.name, NAME_MAX));
        let _ = write!(o, ",\"tabs\":{},\"panes\":{},\"title\":", w.tabs, w.panes);
        // A title is what a program in the window wrote.
        json_string(&mut o, &sanitize(&w.title, crabitty_ipc::MAX_TITLE_BYTES));
        o.push('}');
    }
    o.push(']');
    if let Some(automation) = service {
        let _ = write!(o, ",\"service\":{{\"automation\":{automation}}}");
        if automation {
            o.push_str(",\"untrusted\":");
            o.push_str(&serde_json::json!(UNTRUSTED).to_string());
        }
    }
    o.push_str("}\n");
    o
}

/// The session objects of `sessions`, comma-separated, onto `o`.
fn sessions_json(o: &mut String, sessions: &[SessionInfo], panes: Option<&Positions<'_>>) {
    for (i, s) in sessions.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        let _ = write!(o, "{{\"id\":{},\"name\":", s.id.0);
        json_string(o, &sanitize(&s.name, NAME_MAX + 5));
        let _ = write!(
            o,
            ",\"tabs\":{},\"panes\":{},\"cols\":{},\"rows\":{},\"policy\":",
            s.tabs, s.panes, s.cols, s.rows
        );
        json_string(o, &s.policy.to_string());
        let _ = write!(
            o,
            ",\"clients\":{},\"created_ms\":{},\"last_attached_ms\":",
            s.clients, s.created_ms
        );
        match s.last_attached_ms {
            Some(t) => {
                let _ = write!(o, "{t}");
            }
            None => o.push_str("null"),
        }
        let _ = write!(
            o,
            ",\"dormant\":{},\"tmux\":{},\"kind\":\"session\"",
            s.dormant, s.tmux
        );
        o.push_str(",\"last_active_ms\":");
        match s.last_active_ms {
            Some(t) => {
                let _ = write!(o, "{t}");
            }
            None => o.push_str("null"),
        }
        let _ = write!(o, ",\"running\":{}", s.running);
        match panes {
            Some(Positions::Plain(m)) => {
                if let Some(list) = m.get(&s.id.0) {
                    o.push_str(",\"positions\":[");
                    for (i, p) in list.iter().enumerate() {
                        if i > 0 {
                            o.push(',');
                        }
                        let _ = write!(
                            o,
                            "{{\"tab\":{},\"tab_id\":{},\"pane\":{},\"id\":{}}}",
                            p.tab, p.tab_id, p.pane, p.id.0
                        );
                    }
                    o.push(']');
                }
            }
            Some(Positions::Facts(m)) => {
                if let Some(list) = m.get(&s.id.0) {
                    o.push_str(",\"positions\":[");
                    for (i, (p, f, tab_name)) in list.iter().enumerate() {
                        if i > 0 {
                            o.push(',');
                        }
                        fact_json(o, p, f, tab_name.as_deref());
                    }
                    o.push(']');
                }
            }
            None => {}
        }
        o.push('}');
    }
}

/// What one account's service said to root's `ls --users` (on Windows,
/// an elevated administrator's or SYSTEM's).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum UserState {
    /// It listed its live sessions.
    Answered(Vec<SessionInfo>),
    /// It closed the connection unread: a build that does not admit root.
    Older,
    /// Anything else after the connection was made.
    Failed,
}

/// One account in root's `ls --users`, named from its verified uid (on
/// Windows its verified security identifier).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UserSessions {
    /// The account's name (cleaned), else `#UID` (on Windows the SID).
    pub(crate) user: String,
    /// Its uid (unused on Windows).
    pub(crate) uid: u32,
    /// Windows: its security identifier; the JSON then has `"uid": null`
    /// and `"sid"`.
    pub(crate) sid: Option<String>,
    /// Windows: an administrator's elevated daemon (its own, apart from
    /// that account's ordinary one); the JSON then says `"elevated"`.
    pub(crate) elevated: bool,
    /// What its service said.
    pub(crate) state: UserState,
}

/// The line for an account whose service did not list its sessions. A
/// Windows account (named by its security identifier) is asked by an
/// elevated administrator, not by root.
pub(crate) fn user_note(u: &UserSessions) -> Option<String> {
    let user = sanitize(&u.user, NAME_MAX);
    let asker = if u.sid.is_some() {
        "an administrator"
    } else {
        "root"
    };
    match u.state {
        UserState::Answered(_) => None,
        UserState::Older => Some(format!(
            "{user}: the session daemon does not admit {asker}: it runs an older version."
        )),
        UserState::Failed => Some(format!("{user}: the session daemon did not answer.")),
    }
}

/// `ls --users --json`: the version-1 object with empty `sessions` and
/// `windows`, and under `users` each account with its sessions.
pub(crate) fn users_json(users: &[UserSessions]) -> String {
    let mut o = String::from("{\"v\":1,\"sessions\":[],\"windows\":[],\"users\":[");
    for (i, u) in users.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        o.push_str("{\"user\":");
        json_string(&mut o, &sanitize(&u.user, NAME_MAX));
        let (state, list): (&str, &[SessionInfo]) = match &u.state {
            UserState::Answered(l) => ("answered", l.as_slice()),
            UserState::Older => ("older", &[]),
            UserState::Failed => ("failed", &[]),
        };
        match &u.sid {
            None => {
                let _ = write!(o, ",\"uid\":{}", u.uid);
            }
            Some(sid) => {
                o.push_str(",\"uid\":null,\"sid\":");
                json_string(&mut o, &sanitize(sid, NAME_MAX * 4));
            }
        }
        let _ = write!(o, ",\"state\":\"{state}\"");
        if u.sid.is_some() {
            let _ = write!(o, ",\"elevated\":{}", u.elevated);
        }
        o.push_str(",\"sessions\":[");
        sessions_json(&mut o, list, None);
        o.push_str("]}");
    }
    o.push_str("]}\n");
    o
}

/// `ls --users`: one table with a USER column first, the sessions of each
/// account in the order given, then a line for each account whose service
/// did not list them. "no sessions" when there is nothing at all.
pub(crate) fn users_table(users: &[UserSessions], now_ms: u64) -> String {
    let rows: Vec<Vec<String>> = users
        .iter()
        .flat_map(|u| {
            let list: &[SessionInfo] = match &u.state {
                UserState::Answered(l) => l,
                _ => &[],
            };
            list.iter().map(move |s| {
                let mut r = vec![sanitize(&u.user, NAME_MAX)];
                r.extend(session_row(s, now_ms));
                r
            })
        })
        .collect();
    let notes: Vec<String> = users.iter().filter_map(user_note).collect();
    if rows.is_empty() && notes.is_empty() {
        return "no sessions\n".into();
    }
    let mut out = String::new();
    if !rows.is_empty() {
        let mut header = vec!["USER"];
        header.extend(HEADER);
        out.push_str(&grid(&header, &rows));
    }
    for n in notes {
        out.push_str(&n);
        out.push('\n');
    }
    out
}

/// "5s ago", "3m ago", "2h ago", "4d ago" from `then` to `now` (wall
/// clock milliseconds); "-" for a time in the future beyond a minute of
/// clock skew.
pub(crate) fn age(now_ms: u64, then_ms: u64) -> String {
    match span(now_ms, then_ms) {
        Some(s) => format!("{s} ago"),
        None => "-".into(),
    }
}

/// "5s", "3m", "2h", "4d" from `then` to `now` (wall clock milliseconds);
/// `None` for a time in the future beyond a minute of clock skew.
pub(crate) fn span(now_ms: u64, then_ms: u64) -> Option<String> {
    if then_ms > now_ms.saturating_add(60_000) {
        return None;
    }
    let s = now_ms.saturating_sub(then_ms) / 1000;
    Some(match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    })
}

/// The table: name, windows (tabs), panes, size, clients, created, last
/// attached, idle (spec 8.1), plus a flag column for dormant, tmux and
/// running sessions.
/// The open windows that are not sessions yet follow the sessions, marked
/// in the flag column ([`WINDOW_MARK`]); what only a session has is "-".
/// Names are sanitised; "no sessions" when there is neither.
pub(crate) fn table(sessions: &[SessionInfo], windows: &[WindowInfo], now_ms: u64) -> String {
    if sessions.is_empty() && windows.is_empty() {
        return "no sessions\n".into();
    }
    let dash = || String::from("-");
    let rows: Vec<Vec<String>> = sessions
        .iter()
        .map(|s| Vec::from(session_row(s, now_ms)))
        .chain(windows.iter().map(|w| {
            vec![
                sanitize(&w.name, NAME_MAX),
                w.tabs.to_string(),
                w.panes.to_string(),
                dash(),
                dash(),
                dash(),
                dash(),
                dash(),
                WINDOW_MARK.to_owned(),
            ]
        }))
        .collect();
    grid(&HEADER, &rows)
}

/// The columns of the table.
const HEADER: [&str; 9] = [
    "NAME", "WINDOWS", "PANES", "SIZE", "CLIENTS", "CREATED", "ATTACHED", "IDLE", "",
];

/// One session's cells, in the order of [`HEADER`].
fn session_row(s: &SessionInfo, now_ms: u64) -> [String; 9] {
    let mut flags = Vec::new();
    if s.dormant {
        flags.push("dormant");
    }
    if s.tmux {
        flags.push("tmux");
    }
    if s.running {
        flags.push("running");
    }
    [
        sanitize(&s.name, NAME_MAX + 5),
        s.tabs.to_string(),
        s.panes.to_string(),
        format!("{}x{}", s.cols, s.rows),
        s.clients.to_string(),
        age(now_ms, s.created_ms),
        s.last_attached_ms
            .map_or_else(|| "never".into(), |t| age(now_ms, t)),
        s.last_active_ms
            .and_then(|t| span(now_ms, t))
            .unwrap_or_else(|| "-".into()),
        flags.join(","),
    ]
}

/// The lines of a table: each column as wide as its widest cell, two
/// spaces between columns, no trailing space.
fn grid(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut width: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (w, c) in width.iter_mut().zip(r) {
            *w = (*w).max(c.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: &[&str]| {
        let mut l = String::new();
        for (i, (c, w)) in cells.iter().zip(width.iter().copied()).enumerate() {
            if i > 0 {
                l.push_str("  ");
            }
            let _ = write!(l, "{c:<w$}");
        }
        out.push_str(l.trim_end());
        out.push('\n');
    };
    line(header);
    for r in rows {
        let cells: Vec<&str> = r.iter().map(String::as_str).collect();
        line(&cells);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_session_proto::ids::SessionId;
    use crabitty_session_proto::intent::SizePolicy;

    fn info(id: u64, name: &str) -> SessionInfo {
        SessionInfo {
            id: SessionId(id),
            name: name.into(),
            tabs: 2,
            panes: 3,
            cols: 120,
            rows: 40,
            policy: SizePolicy::Smallest,
            clients: 1,
            created_ms: 1_763_300_000_000,
            last_attached_ms: Some(1_763_300_500_000),
            dormant: false,
            tmux: false,
            last_active_ms: Some(1_763_300_600_000),
            running: false,
        }
    }

    #[test]
    fn json_golden() {
        let mut b = info(9, "tmux:main");
        b.policy = SizePolicy::Fixed { cols: 80, rows: 24 };
        b.last_attached_ms = None;
        b.dormant = true;
        b.tmux = true;
        b.last_active_ms = None;
        b.running = true;
        assert_eq!(
            json(&[info(7, "work"), b], &[]),
            concat!(
                r#"{"v":1,"sessions":["#,
                r#"{"id":7,"name":"work","tabs":2,"panes":3,"cols":120,"rows":40,"policy":"smallest","clients":1,"created_ms":1763300000000,"last_attached_ms":1763300500000,"dormant":false,"tmux":false,"kind":"session","last_active_ms":1763300600000,"running":false},"#,
                r#"{"id":9,"name":"tmux:main","tabs":2,"panes":3,"cols":120,"rows":40,"policy":"fixed:80x24","clients":1,"created_ms":1763300000000,"last_attached_ms":null,"dormant":true,"tmux":true,"kind":"session","last_active_ms":null,"running":true}"#,
                r#"],"windows":[]}"#,
                "\n"
            )
        );
        assert_eq!(json(&[], &[]), "{\"v\":1,\"sessions\":[],\"windows\":[]}\n");
    }

    fn window(name: &str, tabs: u32, panes: u32, title: &str) -> WindowInfo {
        WindowInfo {
            name: name.into(),
            tabs,
            panes,
            title: title.into(),
        }
    }

    /// The open windows are a list of their own, so what reads `sessions`
    /// reads what it read before.
    #[test]
    fn json_lists_the_open_windows_apart_from_the_sessions() {
        let w = [window("default-1", 1, 2, "vim"), window("logs-3", 2, 2, "")];
        assert_eq!(
            json(&[], &w),
            concat!(
                r#"{"v":1,"sessions":[],"windows":["#,
                r#"{"kind":"window","name":"default-1","tabs":1,"panes":2,"title":"vim"},"#,
                r#"{"kind":"window","name":"logs-3","tabs":2,"panes":2,"title":""}"#,
                "]}\n"
            )
        );
        let j = json(&[info(7, "work")], &w[..1]);
        assert!(j.contains(r#""running":false}],"windows":[{"kind":"window","#));
    }

    #[test]
    fn a_hostile_window_title_cannot_break_the_json_or_the_terminal() {
        let w = [window("w-1", 1, 1, "a\"b\\c\u{1b}]0;x\u{7}\u{202e}d\ne")];
        let j = json(&[], &w);
        assert!(j.contains(r#""title":"a\"b\\c]0;xde""#), "{j}");
        assert!(!j.chars().any(|c| c.is_control() && c != '\n'));
        assert_eq!(j.matches('\n').count(), 1, "one line");
        // The table shows no title at all.
        let t = table(&[], &w, 0);
        assert!(!t.contains('\u{1b}') && !t.contains("0;x"), "{t:?}");
    }

    #[test]
    fn the_table_marks_the_open_windows_after_the_sessions() {
        let now = 1_763_300_000_000 + 3 * 86_400_000;
        let w = [window("default-1", 1, 2, "vim")];
        let t = table(&[info(1, "work")], &w, now);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(
            lines[0],
            "NAME       WINDOWS  PANES  SIZE    CLIENTS  CREATED  ATTACHED  IDLE"
        );
        assert_eq!(
            lines[1],
            "work       2        3      120x40  1        3d ago   2d ago    2d"
        );
        assert_eq!(
            lines[2],
            "default-1  1        2      -       -        -        -         -     open window, not a session yet"
        );
        // Windows alone are a table too, not "no sessions".
        let t = table(&[], &w, now);
        assert_eq!(t.lines().count(), 2, "{t}");
        assert!(t.lines().nth(1).unwrap().ends_with(WINDOW_MARK), "{t}");
    }

    #[test]
    fn hostile_names_cannot_break_the_json_or_the_terminal() {
        let s = info(1, "a\"b\\c\u{1b}[2J\u{202e}d\ne");
        let j = json(std::slice::from_ref(&s), &[]);
        assert!(j.contains(r#""name":"a\"b\\c[2Jde""#), "{j}");
        assert!(!j.chars().any(|c| c.is_control() && c != '\n'));
        assert_eq!(j.matches('\n').count(), 1, "one line");
        let t = table(&[s], &[], 1_763_300_600_000);
        assert!(!t.contains('\u{1b}') && !t.contains('\u{202e}'), "{t:?}");
        let mut out = String::new();
        json_string(&mut out, "\u{1}");
        assert_eq!(out, r#""\u0001""#);
    }

    /// The schema file is the documented one: it names every key the
    /// output has, and the output has every key the schema requires.
    #[test]
    fn schema_matches_the_output() {
        let j = json(&[info(1, "x")], &[window("w-1", 1, 1, "t")]);
        for key in [
            "kind",
            "windows",
            "title",
            "v",
            "sessions",
            "id",
            "name",
            "tabs",
            "panes",
            "cols",
            "rows",
            "policy",
            "clients",
            "created_ms",
            "last_attached_ms",
            "dormant",
            "tmux",
            "last_active_ms",
            "running",
        ] {
            let quoted = format!("\"{key}\"");
            assert!(SCHEMA.contains(&quoted), "schema lacks {key}");
            assert!(j.contains(&format!("{quoted}:")), "output lacks {key}");
        }
        assert!(SCHEMA.contains("\"const\": 1"), "the version is pinned");
    }

    fn users() -> Vec<UserSessions> {
        let mut b = info(3, "build");
        b.running = true;
        vec![
            UserSessions {
                user: "root".into(),
                uid: 0,
                sid: None,
                elevated: false,
                state: UserState::Answered(vec![info(1, "admin")]),
            },
            UserSessions {
                user: "alex".into(),
                uid: 1000,
                sid: None,
                elevated: false,
                state: UserState::Answered(vec![info(2, "work"), b]),
            },
            UserSessions {
                user: "dana\u{1b}[2J".into(),
                uid: 1001,
                sid: None,
                elevated: false,
                state: UserState::Older,
            },
            UserSessions {
                user: "#1002".into(),
                uid: 1002,
                sid: None,
                elevated: false,
                state: UserState::Failed,
            },
            UserSessions {
                user: "kim".into(),
                uid: 1003,
                sid: None,
                elevated: false,
                state: UserState::Answered(Vec::new()),
            },
        ]
    }

    /// Broken, this shows a Windows account in `ls --users --json` given a
    /// made-up uid, its security identifier left out, or the Linux and
    /// macOS form changed.
    #[test]
    fn a_windows_account_is_listed_by_its_sid() {
        let windows = vec![UserSessions {
            user: "PC1\\dana".into(),
            uid: 0,
            sid: Some("S-1-5-21-1-2-3-1001".into()),
            elevated: false,
            state: UserState::Failed,
        }];
        let j = users_json(&windows);
        assert!(
            j.contains(
                r#"{"user":"PC1\\dana","uid":null,"sid":"S-1-5-21-1-2-3-1001","state":"failed""#
            ),
            "{j}"
        );
        assert!(!users_json(&users()).contains("\"sid\""));
        let v: serde_json::Value = serde_json::from_str(j.trim()).unwrap();
        assert!(v["users"][0]["uid"].is_null());
        assert_eq!(v["users"][0]["elevated"], false);
        // An older daemon of a Windows account kept out an administrator,
        // not root, which Windows does not have.
        let older = UserSessions {
            state: UserState::Older,
            ..windows[0].clone()
        };
        assert_eq!(
            user_note(&older).as_deref(),
            Some(
                "PC1\\dana: the session daemon does not admit an administrator: it runs an \
                 older version."
            )
        );
    }

    /// Broken, this shows another administrator's elevated daemon not told
    /// from that account's ordinary one in `ls --users --json` (the key
    /// missing or wrong), or the key added to the Linux and macOS form.
    #[test]
    fn an_elevated_daemon_is_marked_in_the_users_json() {
        let rows = vec![
            UserSessions {
                user: "PC1\\dana".into(),
                uid: 0,
                sid: Some("S-1-5-21-1-2-3-1001".into()),
                elevated: false,
                state: UserState::Answered(Vec::new()),
            },
            UserSessions {
                user: "PC1\\dana (administrator)".into(),
                uid: 0,
                sid: Some("S-1-5-21-1-2-3-1001".into()),
                elevated: true,
                state: UserState::Answered(Vec::new()),
            },
        ];
        let v: serde_json::Value = serde_json::from_str(users_json(&rows).trim()).unwrap();
        assert_eq!(v["users"][0]["elevated"], false);
        assert_eq!(v["users"][1]["elevated"], true);
        assert_eq!(v["users"][1]["user"], "PC1\\dana (administrator)");
        assert!(SCHEMA.contains("\"elevated\""), "the schema lacks elevated");
        assert!(!users_json(&users()).contains("\"elevated\""));
    }

    #[test]
    fn the_users_table_has_a_user_column_and_a_line_per_service_that_kept_root_out() {
        let now = 1_763_300_000_000 + 3 * 86_400_000;
        let t = users_table(&users(), now);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(
            lines[0],
            "USER  NAME   WINDOWS  PANES  SIZE    CLIENTS  CREATED  ATTACHED  IDLE"
        );
        assert_eq!(
            lines[1],
            "root  admin  2        3      120x40  1        3d ago   2d ago    2d"
        );
        assert_eq!(
            lines[2],
            "alex  work   2        3      120x40  1        3d ago   2d ago    2d"
        );
        assert_eq!(
            lines[3],
            "alex  build  2        3      120x40  1        3d ago   2d ago    2d    running"
        );
        assert_eq!(
            lines[4],
            "dana[2J: the session daemon does not admit root: it runs an older version."
        );
        assert_eq!(lines[5], "#1002: the session daemon did not answer.");
        assert_eq!(lines.len(), 6, "{t}");
        assert!(!t.contains('\u{1b}'));
        // Nothing anywhere.
        assert_eq!(users_table(&[], now), "no sessions\n");
        // Only a service that kept root out: its line, no table.
        let only = &users()[2..3];
        assert!(users_table(only, now).starts_with("dana"));
        // The table for one's own sessions is unchanged by the USER column.
        assert!(table(&[info(1, "x")], &[], now).starts_with("NAME "));
    }

    #[test]
    fn the_users_json_keeps_version_1_and_adds_users() {
        let j = users_json(&users());
        assert!(j.starts_with(r#"{"v":1,"sessions":[],"windows":[],"users":[{"user":"root","uid":0,"state":"answered","sessions":[{"id":1,"name":"admin","#), "{j}");
        assert!(
            j.contains(r#"{"user":"dana[2J","uid":1001,"state":"older","sessions":[]}"#),
            "{j}"
        );
        assert!(
            j.contains(r##"{"user":"#1002","uid":1002,"state":"failed","sessions":[]}"##),
            "{j}"
        );
        assert!(
            j.contains(r#"{"user":"kim","uid":1003,"state":"answered","sessions":[]}"#),
            "{j}"
        );
        assert_eq!(j.matches('\n').count(), 1);
        assert!(!j.chars().any(|c| c.is_control() && c != '\n'));
        assert_eq!(
            users_json(&[]),
            "{\"v\":1,\"sessions\":[],\"windows\":[],\"users\":[]}\n"
        );
        for key in ["users", "user", "uid", "state"] {
            assert!(SCHEMA.contains(&format!("\"{key}\"")), "schema lacks {key}");
        }
        for state in ["answered", "older", "failed"] {
            assert!(SCHEMA.contains(state), "schema lacks {state}");
        }
    }

    #[test]
    fn table_columns_ages_and_idle_time() {
        let now = 1_763_300_000_000 + 3 * 86_400_000;
        let mut d = info(2, "old");
        d.dormant = true;
        d.last_attached_ms = None;
        // An unknown time is "-".
        d.last_active_ms = None;
        let mut b = info(3, "busy");
        b.running = true;
        b.last_active_ms = Some(now - 5_000);
        let t = table(&[info(1, "work"), d, b], &[], now);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(
            lines[0],
            "NAME  WINDOWS  PANES  SIZE    CLIENTS  CREATED  ATTACHED  IDLE"
        );
        assert_eq!(
            lines[1],
            "work  2        3      120x40  1        3d ago   2d ago    2d"
        );
        assert_eq!(
            lines[2],
            "old   2        3      120x40  1        3d ago   never     -     dormant"
        );
        assert_eq!(
            lines[3],
            "busy  2        3      120x40  1        3d ago   2d ago    5s    running"
        );
        assert_eq!(span(10_000, 5_000).as_deref(), Some("5s"));
        assert_eq!(span(7_200_000, 0).as_deref(), Some("2h"));
        assert_eq!(span(0, 3_600_000), None);
        assert_eq!(table(&[], &[], now), "no sessions\n");
        assert_eq!(age(10_000, 5_000), "5s ago");
        assert_eq!(age(3_600_000, 0), "1h ago");
        assert_eq!(age(120_000, 0), "2m ago");
        assert_eq!(age(0, 3_600_000), "-");
    }
}
