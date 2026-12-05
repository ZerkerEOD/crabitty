//! The status line's content (spec 9.3), laid out by the status bar's
//! model (`crabitty_core::status_bar`) from `[status_bar]`: its three lists,
//! separator and formats, measured in cells. Without a `[status_bar]`
//! section the line is the one the client has always drawn: session and
//! host on the left, the tabs right after them, and on the right the mode,
//! tray summary, jobs chip, the marks (viewport, sharing, programs in
//! control, read-only, transport state) and the prefix indicator. The
//! marks and the prefix are always drawn, whatever the lists say. Every
//! program-controlled text (titles, names) is cleaned and clipped by the
//! model; the compositor draws the segments where the model put them.

use crabitty_core::status_bar::{BarHit, BarInput, BarSegment, BarSpec, cell_width, render};
pub use crabitty_core::status_bar::{
    BarTab as TabLabel, MAX_NAME_CHARS, MAX_SHARED_NAME_CHARS, MAX_TAB_TITLE_CHARS, clip,
    connection_text, control_text, shared_text, tab_text, tray_text,
};

use crate::encode::sanitize_text;
use crate::{StatusLine, StatusSegment};

/// The width of `s` in cells, as the compositor counts it.
#[must_use]
pub fn width(s: &str) -> u16 {
    u16::try_from(cell_width(s)).unwrap_or(u16::MAX)
}

fn seg(text: impl Into<String>, highlight: bool) -> StatusSegment {
    StatusSegment {
        text: text.into(),
        highlight,
        col: None,
    }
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

/// The status line for row `row`, `cols` cells wide, as `spec` lays out
/// `input`; and where each tab's label lies on it (`start..end` columns,
/// tab index) for mouse clicks.
#[must_use]
pub fn build(
    spec: &BarSpec,
    input: &BarInput,
    row: u16,
    cols: u16,
) -> (StatusLine, Vec<(u16, u16, usize)>) {
    let line = render(spec, input, u32::from(cols), &cell_width);
    let at = |x: u32| u16::try_from(x).unwrap_or(u16::MAX);
    let placed = |s: &BarSegment| StatusSegment {
        text: s.text.clone(),
        highlight: s.highlight(),
        col: Some(at(s.x)),
    };
    let hits = line
        .segments()
        .filter(|s| s.width > 0)
        .filter_map(|s| match s.hit {
            BarHit::Tab(i) => Some((at(s.x), at(s.x.saturating_add(s.width)), i)),
            _ => None,
        })
        .collect();
    let keep = |segs: &[BarSegment]| -> Vec<StatusSegment> {
        segs.iter()
            .filter(|s| !s.text.is_empty())
            .map(placed)
            .collect()
    };
    (
        StatusLine {
            row: Some(row),
            left: keep(&line.left),
            middle: keep(&line.center),
            right: keep(&line.right),
            banner: None,
            separator: line.separator.clone(),
        },
        hits,
    )
}

/// A pane's folder as the line shows it: under `home` (this account's home
/// folder on the session's machine, when the client knows it) as `~`. The
/// model cleans and cuts it.
#[must_use]
pub fn folder_text(path: &str, home: Option<&str>) -> String {
    let home = home
        .map(|h| h.trim_end_matches(['/', '\\']))
        .filter(|h| !h.is_empty());
    let Some(h) = home else {
        return path.to_owned();
    };
    if path.trim_end_matches(['/', '\\']) == h {
        return "~".to_owned();
    }
    match path.strip_prefix(h) {
        Some(rest) if rest.starts_with(['/', '\\']) => format!("~{rest}"),
        _ => path.to_owned(),
    }
}

/// This account's home folder on this machine, if the system says it.
#[must_use]
pub fn home_folder() -> Option<String> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(var).ok().filter(|h| !h.is_empty())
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
    use crabitty_config::status_bar::{BarItem, StatusBar};
    use crabitty_core::park::TaskState;
    use crabitty_core::session::hoststat::{Sample, Space};
    use crabitty_core::session::{ConnectionState, Role, RosterMember, RosterWho};
    use crabitty_core::status_bar::{BarFigures, BarMarks, NO_FIGURE};

    fn default_spec() -> BarSpec {
        BarSpec::for_terminal_client(&StatusBar::default())
    }

    fn input() -> BarInput {
        BarInput {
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
            ..BarInput::default()
        }
    }

    fn texts(segs: &[StatusSegment]) -> Vec<&str> {
        segs.iter().map(|s| s.text.as_str()).collect()
    }

    /// Broken, this shows the line without a `[status_bar]` section
    /// differing from the one the client always drew: other words, other
    /// highlights, or the tabs anywhere but one cell after the host.
    #[test]
    fn tabs_with_markers_and_highlight() {
        let (s, hits) = build(&default_spec(), &input(), 9, 80);
        assert_eq!(s.row, Some(9));
        assert_eq!(texts(&s.left), ["work", "@box"]);
        assert!(s.left[0].highlight);
        assert!(!s.left[1].highlight);
        assert_eq!(s.left[0].col, Some(0));
        assert_eq!(s.left[1].col, Some(5));
        assert_eq!(s.middle[0].text, "1:vim Z");
        assert!(s.middle[0].highlight);
        assert_eq!(s.middle[1].text, "2:logs]2;x!#");
        assert!(!s.middle[1].highlight);
        assert_eq!(s.separator, " ");
        // "work @box " then "1:vim Z" then a space then the second tab.
        assert_eq!(hits[0], (10, 17, 0));
        assert_eq!(hits[1].0, 18);
        assert_eq!(hits[1].2, 1);
        assert!(s.right.is_empty());
    }

    /// Broken, this shows the right side of the default line in another
    /// order, with other words or ending anywhere but the last column.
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
        i.marks.connection = Some(ConnectionState::Reconnecting {
            next_attempt_ms: 1500,
            unacked_input: 3,
        });
        i.prefix = Some("^B".into());
        i.marks.viewport = true;
        let (s, _) = build(&default_spec(), &i, 0, 120);
        assert_eq!(
            texts(&s.right),
            [
                "tray 2 (1 running, 1 done)",
                "jobs 2",
                "[viewport]",
                "reconnecting in 2s, 3 B unsent",
                "^B"
            ]
        );
        let last = s.right.last().expect("prefix");
        assert_eq!(last.col, Some(118), "the prefix ends in the last column");
        let connected = ConnectionState::Connected { screen_mode: false };
        assert_eq!(connection_text(&connected), None);
    }

    /// Broken, this shows the marks or the prefix left out when a person's
    /// lists do not name them: the client would hide that it is read-only,
    /// shared or watched by a program.
    #[test]
    fn lists_without_marks_still_draw_them() {
        let bar = StatusBar {
            left: vec![BarItem::Session],
            center: Vec::new(),
            right: vec![BarItem::Text("hello".into())],
            ..StatusBar::default()
        };
        let spec = BarSpec::for_terminal_client(&bar);
        let mut i = input();
        i.marks = BarMarks {
            read_only: true,
            shared: Some("[shared: dana]".into()),
            ..BarMarks::default()
        };
        i.prefix = Some("^B".into());
        let (s, _) = build(&spec, &i, 0, 80);
        let right = texts(&s.right);
        assert!(right.contains(&"[shared: dana]"), "{right:?}");
        assert!(right.contains(&"read-only"), "{right:?}");
        assert_eq!(right.last(), Some(&"^B"));
    }

    /// Broken, this shows an item kind the client cannot draw: a figure,
    /// the time, a command's line or a fixed text missing from the line, a
    /// figure of an older daemon shown as anything but the dash.
    #[test]
    fn a_line_with_every_item_kind() {
        let items = [
            "session", "host", "tabs", "time", "date", "cpu", "load", "memory", "disk:/",
            "battery", "folder", "program", "uptime", "plugins", "cmd:mail", "tray", "jobs",
            "mode", "text:hi", "marks", "prefix",
        ];
        let bar = StatusBar {
            left: Vec::new(),
            center: Vec::new(),
            right: items
                .iter()
                .map(|i| BarItem::parse(i).expect("item"))
                .collect(),
            separator: " | ".into(),
            ..StatusBar::default()
        };
        let spec = BarSpec::for_terminal_client(&bar);
        let mut i = input();
        i.program = Some("vim".into());
        i.mode = Some("COPY".into());
        i.jobs = 1;
        i.now_ms = 0;
        i.commands.insert("mail".into(), "3 new".into());
        i.figures = BarFigures::Sample(Sample {
            cpu_permille: Some(250),
            memory: Some(Space::new(100, 50)),
            ..Sample::default()
        });
        let (s, _) = build(&spec, &i, 0, 400);
        let all: Vec<&str> = texts(&s.right);
        for want in [
            "work", "@box", "1:vim Z", "vim", "COPY", "jobs 1", "hi", "3 new",
        ] {
            assert!(all.contains(&want), "{want} in {all:?}");
        }
        assert!(all.contains(&"cpu 25%"), "{all:?}");
        assert!(all.contains(&"mem 50%"), "{all:?}");
        // No zone: the time is UTC and says so.
        assert!(all.iter().any(|t| t.ends_with(" UTC")), "{all:?}");
        assert_eq!(s.separator, " | ");

        i.figures = BarFigures::OlderDaemon;
        let (s, _) = build(&spec, &i, 0, 400);
        assert!(texts(&s.right).contains(&NO_FIGURE));
    }

    /// Broken, this shows the home folder written out instead of `~`, a
    /// folder that only starts like the home folder shortened, or a folder
    /// changed when no home is known.
    #[test]
    fn folders_under_home_are_shown_with_a_tilde() {
        assert_eq!(folder_text("/home/u", Some("/home/u")), "~");
        assert_eq!(folder_text("/home/u/src/x", Some("/home/u/")), "~/src/x");
        assert_eq!(folder_text("/home/user2", Some("/home/u")), "/home/user2");
        assert_eq!(folder_text("/srv/a", Some("/home/u")), "/srv/a");
        assert_eq!(folder_text("/home/u/src", None), "/home/u/src");
    }

    /// Broken, this shows tab hits reaching past the line on a narrow
    /// screen (a click would switch to a tab not drawn there).
    #[test]
    fn narrow_screens_drop_tab_hits_that_do_not_fit() {
        let (s, hits) = build(&default_spec(), &input(), 0, 14);
        assert!(hits.iter().all(|(s, e, _)| s < e && *e <= 14));
        let end = s
            .left
            .iter()
            .chain(&s.middle)
            .chain(&s.right)
            .map(|g| g.col.unwrap_or(0) + width(&g.text))
            .max()
            .unwrap_or(0);
        assert!(end <= 14, "{s:?}");
    }

    /// Broken, this shows a program's or another party's text reaching the
    /// line with control or direction characters, or uncut.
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

    /// Broken, this shows the sharing mark in another form than the
    /// client has always shown, or another party's name uncleaned.
    #[test]
    fn the_sharing_mark_has_its_four_forms_and_the_guests_two() {
        let me = member(RosterWho::Owner, "alex", Role::ReadWrite, true);
        let dana = member(RosterWho::Account, "dana", Role::ReadOnly, false);
        let sam = member(RosterWho::Account, "sam", Role::ReadWrite, false);
        let rw = Role::ReadWrite;
        assert_eq!(shared_text(&[], None, rw), None);
        assert_eq!(
            shared_text(&[me.clone(), dana.clone()], None, rw).as_deref(),
            Some("[shared: dana]")
        );
        assert_eq!(
            shared_text(&[me.clone(), sam], None, rw).as_deref(),
            Some("[shared rw: sam]")
        );
        assert_eq!(
            shared_text(&[], Some("alex"), Role::ReadOnly).as_deref(),
            Some("[alex: watching]")
        );
        let evil = member(
            RosterWho::Account,
            "da\u{1b}]0;x\u{7}na\u{202e}",
            Role::ReadOnly,
            false,
        );
        let t = shared_text(&[me, evil], None, rw).unwrap();
        assert!(!t.chars().any(char::is_control), "{t:?}");
        assert!(!t.contains('\u{202e}'), "{t:?}");
        assert_eq!(
            removed_text("alex\u{1b}[2J"),
            "alex[2J disconnected you from this session or changed your access to it."
        );
    }
}
