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
//! The JSON Schema is [`SCHEMA`] (`ls-schema.json` next to this file).

use std::fmt::Write as _;

use crabitty_ipc::WindowInfo;
use crabitty_session_proto::msg::SessionInfo;
use crabitty_session_proto::text::{NAME_MAX, sanitize};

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
    let mut o = String::from("{\"v\":1,\"sessions\":[");
    for (i, s) in sessions.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        let _ = write!(o, "{{\"id\":{},\"name\":", s.id.0);
        json_string(&mut o, &sanitize(&s.name, NAME_MAX + 5));
        let _ = write!(
            o,
            ",\"tabs\":{},\"panes\":{},\"cols\":{},\"rows\":{},\"policy\":",
            s.tabs, s.panes, s.cols, s.rows
        );
        json_string(&mut o, &s.policy.to_string());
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
        if let Some(list) = panes.and_then(|m| m.get(&s.id.0)) {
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
        o.push('}');
    }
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
    o.push_str("]}\n");
    o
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
    let header = [
        "NAME", "WINDOWS", "PANES", "SIZE", "CLIENTS", "CREATED", "ATTACHED", "IDLE", "",
    ];
    let dash = || String::from("-");
    let rows: Vec<[String; 9]> = sessions
        .iter()
        .map(|s| {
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
                    .unwrap_or_else(dash),
                flags.join(","),
            ]
        })
        .chain(windows.iter().map(|w| {
            [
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
    let mut width = header.map(str::len);
    for r in &rows {
        for (w, c) in width.iter_mut().zip(r) {
            *w = (*w).max(c.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: &[&str]| {
        let mut l = String::new();
        for (i, (c, w)) in cells.iter().zip(width).enumerate() {
            if i > 0 {
                l.push_str("  ");
            }
            let _ = write!(l, "{c:<w$}");
        }
        out.push_str(l.trim_end());
        out.push('\n');
    };
    line(&header);
    for r in &rows {
        line(&r.each_ref().map(String::as_str));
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
