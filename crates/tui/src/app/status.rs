//! The status line's content (spec 9.3): session and host on the left,
//! tabs in the middle, tray summary, jobs chip, transport state and the
//! prefix indicator on the right. Every program-controlled text (titles,
//! names) is sanitised and clipped here; the compositor draws it.

use crabitty_core::park::TaskState;
use crabitty_core::session::controls::may_type;
use crabitty_core::session::{ConnectionState, ControlMember, Role, RosterMember, RosterWho};

use crate::encode::sanitize_text;
use crate::{StatusLine, StatusSegment};

/// Most characters of a tab's title in the status line.
pub const MAX_TAB_TITLE_CHARS: usize = 24;

/// Most characters of the session name and host.
pub const MAX_NAME_CHARS: usize = 32;

/// Most characters of an account's name in the sharing mark.
pub const MAX_SHARED_NAME_CHARS: usize = 24;

/// One tab as the status line shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TabLabel {
    /// Title (the tab's name, else its focused pane's title, else the
    /// program); untrusted.
    pub title: String,
    /// The active tab.
    pub active: bool,
    /// A pane is zoomed.
    pub zoomed: bool,
    /// A bell rang in it.
    pub bell: bool,
    /// Output arrived while hidden.
    pub activity: bool,
}

/// Everything the status line shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusInput {
    /// Session name.
    pub session: String,
    /// Host label.
    pub host: String,
    /// Tabs.
    pub tabs: Vec<TabLabel>,
    /// Parked tasks' states.
    pub tray: Vec<TaskState>,
    /// Jobs of the focused pane's shell.
    pub jobs: usize,
    /// The link's state.
    pub connection: Option<ConnectionState>,
    /// The prefix is armed; its label.
    pub prefix: Option<String>,
    /// The client shows a viewport of a larger session.
    pub viewport: bool,
    /// Attached read-only.
    pub read_only: bool,
    /// The sharing mark ([`shared_text`]).
    pub shared: Option<String>,
    /// The mark of the programs that control the session
    /// ([`control_text`]).
    pub control: Option<String>,
    /// A mode label (`COPY`, `SEARCH`).
    pub mode: Option<String>,
}

/// Clips `s` to `max` characters (sanitised), with `…` when cut.
#[must_use]
pub fn clip(s: &str, max: usize) -> String {
    let s: String = sanitize_text(s, 4 * max + 4)
        .chars()
        .filter(|c| !is_bidi_control(*c))
        .collect();
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Bidirectional formatting characters, which could reorder what the user
/// reads (dropped from program-controlled text).
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The width of `s` in cells, as the compositor counts it.
#[must_use]
pub fn width(s: &str) -> u16 {
    let w: usize = crabitty_vt_core::unicode::graphemes(s)
        .map(|g| {
            if g.chars().next().is_some_and(char::is_control) {
                1
            } else {
                usize::from(crabitty_vt_core::unicode::cluster_width(g, false).min(2))
            }
        })
        .sum();
    u16::try_from(w).unwrap_or(u16::MAX)
}

/// The tab label text (`index:title` and markers).
#[must_use]
pub fn tab_text(index: usize, t: &TabLabel) -> String {
    let mut s = format!("{}:{}", index + 1, clip(&t.title, MAX_TAB_TITLE_CHARS));
    if t.zoomed {
        s.push_str(" Z");
    }
    if t.bell {
        s.push('!');
    }
    if t.activity && !t.active {
        s.push('#');
    }
    s
}

fn seg(text: impl Into<String>, highlight: bool) -> StatusSegment {
    StatusSegment {
        text: text.into(),
        highlight,
    }
}

/// The tray summary: `tray N` with the running and ended counts.
#[must_use]
pub fn tray_text(tray: &[TaskState]) -> Option<String> {
    if tray.is_empty() {
        return None;
    }
    let running = tray
        .iter()
        .filter(|s| matches!(s, TaskState::Running))
        .count();
    let ended = tray
        .iter()
        .filter(|s| matches!(s, TaskState::Ended { .. } | TaskState::Done { .. }))
        .count();
    let mut s = format!("tray {}", tray.len());
    let mut parts = Vec::new();
    if running > 0 {
        parts.push(format!("{running} running"));
    }
    if ended > 0 {
        parts.push(format!("{ended} done"));
    }
    if !parts.is_empty() {
        s.push_str(&format!(" ({})", parts.join(", ")));
    }
    Some(s)
}

/// The transport state's text, if it is worth showing.
#[must_use]
pub fn connection_text(c: &ConnectionState) -> Option<String> {
    match c {
        ConnectionState::Connected { screen_mode: false } => None,
        ConnectionState::Connected { screen_mode: true } => Some("screen mode".into()),
        ConnectionState::Connecting => Some("connecting".into()),
        ConnectionState::Reconnecting {
            next_attempt_ms,
            unacked_input,
        } => {
            let mut s = format!("reconnecting in {}s", next_attempt_ms.div_ceil(1000));
            if *unacked_input > 0 {
                s.push_str(&format!(", {unacked_input} B unsent"));
            }
            Some(s)
        }
        ConnectionState::Prompting => Some("waiting for ssh".into()),
        ConnectionState::Closed(t) => Some(clip(t, 48)),
    }
}

/// The sharing mark (session-sharing 7.5). On one's own session, while
/// another account is attached: `[shared: NAME]` for one, `[shared: N]`
/// for more, with `rw` after `shared` when any of them can type; nothing
/// while none is. On another account's session (`guest_of`), always:
/// `[OWNER: watching]` or `[OWNER: can type]`, by this attachment's role
/// as the daemon lists it (`role` until it has). Names are another party's
/// text: sanitised and clipped here.
#[must_use]
pub fn shared_text(roster: &[RosterMember], guest_of: Option<&str>, role: Role) -> Option<String> {
    if let Some(owner) = guest_of {
        let role = roster.iter().find(|m| m.me).map_or(role, |m| m.role);
        let what = match role {
            Role::ReadOnly => "watching",
            Role::ReadWrite => "can type",
        };
        return Some(format!("[{}: {what}]", clip(owner, MAX_SHARED_NAME_CHARS)));
    }
    let others: Vec<&RosterMember> = roster
        .iter()
        .filter(|m| m.who == RosterWho::Account && !m.me)
        .collect();
    let first = others.first()?;
    let rw = if others.iter().any(|m| m.role == Role::ReadWrite) {
        " rw"
    } else {
        ""
    };
    let who = if others.len() == 1 {
        clip(&first.label, MAX_SHARED_NAME_CHARS)
    } else {
        others.len().to_string()
    };
    Some(format!("[shared{rw}: {who}]"))
}

/// The mark of the programs that control the session (session-control
/// 4.4): `[control: N]` while N programs do, `[control rw: N]` when one of
/// them can type without a person allowing each write; nothing while none
/// does. A count of programs, never of clients; no program's text.
#[must_use]
pub fn control_text(list: &[ControlMember]) -> Option<String> {
    if list.is_empty() {
        return None;
    }
    let rw = if list.iter().any(may_type) { " rw" } else { "" };
    Some(format!("[control{rw}: {}]", list.len()))
}

/// What the client of another account's session says on leaving when that
/// account disconnected it. The daemon's farewell is the same whether the
/// account disconnected this client, took this account or this session off
/// its list, lowered it to watching or turned sharing off, so the sentence
/// is true for each.
#[must_use]
pub fn removed_text(owner: &str) -> String {
    format!(
        "{} disconnected you from this session or changed your access to it.",
        clip(owner, MAX_SHARED_NAME_CHARS)
    )
}

/// The status line for row `row`, and where each tab's label lies on it
/// (`start..end` columns, tab index) for mouse clicks. `cols` is the outer
/// width.
#[must_use]
pub fn build(input: &StatusInput, row: u16, cols: u16) -> (StatusLine, Vec<(u16, u16, usize)>) {
    let mut left = vec![seg(clip(&input.session, MAX_NAME_CHARS), true)];
    if !input.host.is_empty() {
        left.push(seg(
            format!("@{}", clip(&input.host, MAX_NAME_CHARS)),
            false,
        ));
    }
    let middle: Vec<StatusSegment> = input
        .tabs
        .iter()
        .enumerate()
        .map(|(i, t)| seg(tab_text(i, t), t.active))
        .collect();
    let mut right = Vec::new();
    if let Some(m) = &input.mode {
        right.push(seg(m.clone(), true));
    }
    if let Some(t) = tray_text(&input.tray) {
        right.push(seg(t, false));
    }
    if input.jobs > 0 {
        right.push(seg(format!("jobs {}", input.jobs), false));
    }
    if input.viewport {
        right.push(seg("[viewport]", false));
    }
    if let Some(s) = &input.shared {
        right.push(seg(s.clone(), true));
    }
    if let Some(c) = &input.control {
        right.push(seg(c.clone(), true));
    }
    if input.read_only {
        right.push(seg("read-only", false));
    }
    if let Some(c) = input.connection.as_ref().and_then(connection_text) {
        right.push(seg(c, true));
    }
    if let Some(p) = &input.prefix {
        right.push(seg(p.clone(), true));
    }
    // Where the compositor puts the tabs (compose.rs `status`): after the
    // left part and one space, separated by one space, stopping before the
    // right part.
    let segs_w = |segs: &[StatusSegment]| -> u16 {
        let n = u16::try_from(segs.len()).unwrap_or(u16::MAX);
        segs.iter()
            .map(|s| width(&s.text))
            .fold(0u16, u16::saturating_add)
            .saturating_add(n.saturating_sub(1))
    };
    let right_start = cols.saturating_sub(segs_w(&right).min(cols));
    let end = right_start.saturating_sub(1);
    let mut col = segs_w(&left).min(right_start);
    if col > 0 {
        col = col.saturating_add(1);
    }
    let mut hits = Vec::new();
    for (i, s) in middle.iter().enumerate() {
        if i > 0 {
            col = col.saturating_add(1);
        }
        if col >= end {
            break;
        }
        let w = width(&s.text);
        let stop = col.saturating_add(w).min(end);
        hits.push((col, stop, i));
        col = stop;
    }
    (
        StatusLine {
            row: Some(row),
            left,
            middle,
            right,
            banner: None,
        },
        hits,
    )
}

/// A banner over the status line (prompts, messages, lost transport).
#[must_use]
pub fn banner(row: u16, text: &str, highlight: bool) -> StatusLine {
    StatusLine {
        row: Some(row),
        banner: Some(seg(sanitize_text(text, 1024), highlight)),
        ..StatusLine::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> StatusInput {
        StatusInput {
            session: "work".into(),
            host: "box".into(),
            tabs: vec![
                TabLabel {
                    title: "vim".into(),
                    active: true,
                    zoomed: true,
                    ..TabLabel::default()
                },
                TabLabel {
                    title: "logs\x1b]2;x\x07".into(),
                    bell: true,
                    activity: true,
                    ..TabLabel::default()
                },
            ],
            ..StatusInput::default()
        }
    }

    #[test]
    fn tabs_with_markers_and_highlight() {
        let (s, hits) = build(&input(), 9, 80);
        assert_eq!(s.row, Some(9));
        assert_eq!(s.left[0].text, "work");
        assert_eq!(s.left[1].text, "@box");
        assert_eq!(s.middle[0].text, "1:vim Z");
        assert!(s.middle[0].highlight);
        assert_eq!(s.middle[1].text, "2:logs]2;x!#");
        assert!(!s.middle[1].highlight);
        // "work @box " then "1:vim Z" then a space then the second tab.
        assert_eq!(hits[0], (10, 17, 0));
        assert_eq!(hits[1].0, 18);
        assert_eq!(hits[1].2, 1);
    }

    #[test]
    fn right_side_tray_jobs_transport_prefix() {
        let mut i = input();
        i.tray = vec![
            TaskState::Running,
            TaskState::Ended {
                code: Some(0),
                signal: None,
            },
        ];
        i.jobs = 2;
        i.connection = Some(ConnectionState::Reconnecting {
            next_attempt_ms: 1500,
            unacked_input: 3,
        });
        i.prefix = Some("^B".into());
        i.viewport = true;
        let (s, _) = build(&i, 0, 120);
        let texts: Vec<&str> = s.right.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "tray 2 (1 running, 1 done)",
                "jobs 2",
                "[viewport]",
                "reconnecting in 2s, 3 B unsent",
                "^B"
            ]
        );
        let connected = ConnectionState::Connected { screen_mode: false };
        assert_eq!(connection_text(&connected), None);
    }

    #[test]
    fn long_titles_are_clipped() {
        let t = clip(&"x".repeat(100), MAX_TAB_TITLE_CHARS);
        assert_eq!(t.chars().count(), MAX_TAB_TITLE_CHARS);
        assert!(t.ends_with('…'));
        assert_eq!(clip("a\u{202e}b\u{2066}c", 10), "abc");
        assert_eq!(width("ab"), 2);
        assert_eq!(width("日本"), 4);
    }

    fn member(who: RosterWho, label: &str, role: Role, me: bool) -> RosterMember {
        RosterMember {
            client: 1,
            me,
            who,
            label: label.into(),
            role,
            focused: None,
            typing: false,
        }
    }

    #[test]
    fn the_sharing_mark_has_its_four_forms_and_the_guests_two() {
        let me = member(RosterWho::Owner, "alex", Role::ReadWrite, true);
        let dana = member(RosterWho::Account, "dana", Role::ReadOnly, false);
        let sam = member(RosterWho::Account, "sam", Role::ReadWrite, false);
        let lee = member(RosterWho::Account, "lee", Role::ReadOnly, false);
        let phone = member(RosterWho::Device, "alex", Role::ReadWrite, false);
        let rw = Role::ReadWrite;
        // Nobody else, or only the owner's own devices: no mark.
        assert_eq!(shared_text(&[], None, rw), None);
        assert_eq!(shared_text(&[me.clone(), phone.clone()], None, rw), None);
        // One account, watching; one that can type.
        assert_eq!(
            shared_text(&[me.clone(), dana.clone()], None, rw).as_deref(),
            Some("[shared: dana]")
        );
        assert_eq!(
            shared_text(&[me.clone(), sam.clone()], None, rw).as_deref(),
            Some("[shared rw: sam]")
        );
        // Two or more: a count.
        assert_eq!(
            shared_text(&[me.clone(), dana.clone(), lee.clone()], None, rw).as_deref(),
            Some("[shared: 2]")
        );
        assert_eq!(
            shared_text(&[me.clone(), dana.clone(), sam, lee, phone], None, rw).as_deref(),
            Some("[shared rw: 3]")
        );
        // A guest's own client: whose session, and what it may do, as the
        // daemon lists it (an asked read-write lowered to read-only).
        let guest_me = member(RosterWho::Account, "dana", Role::ReadOnly, true);
        assert_eq!(
            shared_text(
                &[member(RosterWho::Owner, "alex", rw, false), guest_me],
                Some("alex"),
                rw
            )
            .as_deref(),
            Some("[alex: watching]")
        );
        let typer = member(RosterWho::Account, "dana", Role::ReadWrite, true);
        assert_eq!(
            shared_text(&[typer], Some("alex"), Role::ReadOnly).as_deref(),
            Some("[alex: can type]")
        );
        // Before any roster, by the attachment's own role.
        assert_eq!(
            shared_text(&[], Some("alex"), Role::ReadOnly).as_deref(),
            Some("[alex: watching]")
        );
        // A name is another party's text.
        let evil = member(
            RosterWho::Account,
            "da\u{1b}]0;x\u{7}na\u{202e}",
            Role::ReadOnly,
            false,
        );
        let t = shared_text(&[me, evil], None, rw).unwrap();
        assert!(!t.chars().any(char::is_control), "{t:?}");
        assert!(!t.contains('\u{202e}'), "{t:?}");
        let long = shared_text(&[], Some(&"x".repeat(100)), rw).unwrap();
        assert!(long.chars().count() <= MAX_SHARED_NAME_CHARS + "[: watching]".len());
        assert_eq!(
            removed_text("alex\u{1b}[2J"),
            "alex[2J disconnected you from this session or changed your access to it."
        );
    }

    #[test]
    fn narrow_screens_drop_tab_hits_that_do_not_fit() {
        let (_, hits) = build(&input(), 0, 14);
        assert!(hits.iter().all(|(s, e, _)| s < e && *e <= 14));
    }
}
