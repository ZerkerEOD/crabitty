//! The Win32 view of plugin UI (`docs/specs/plugins.md` 6.6, 7.1, 7.2,
//! 9.5): what the panel windows, the consent dialogs and the settings
//! window's Plugins page show, as lines and rectangles. Pure code, tested
//! on every platform; `win::plugin_panel`, `win::plugin_dialogs` and
//! `win::settings` create the standard controls from it.
//!
//! Our choices for the standard controls (no list view or tree control
//! is used, so nothing needs ComCtl32 version 6): a list panel is a
//! `LISTBOX` of lines, group headings drawn as `[group]` lines that do
//! not select a row; row text is "title — detail  [badge]"; the text panel
//! is a read-only multi-line `EDIT` in a monospace font with CR LF line
//! ends.

use crabitty_core::plugin_ui::{filter_rows, group_rows};
use crabitty_core::plugins::PanelRow;
use crabitty_plugin_api::Capability;
use crabitty_plugin_ui::page::PluginEntry;
use crabitty_plugin_ui::{ConsentGroup, FirstUse, InstallConsent};

/// A rectangle `x, y, width, height` in physical client pixels.
pub(crate) type Rect = [i32; 4];

/// One line of a list panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListLine {
    /// What the list box shows.
    pub text: String,
    /// The row (index into the model's rows), `None` for a heading.
    pub row: Option<usize>,
}

/// A row as one line of text.
pub(crate) fn row_text(r: &PanelRow) -> String {
    let mut s = r.title.clone();
    if let Some(d) = &r.detail {
        s.push_str(" \u{2014} ");
        s.push_str(d);
    }
    for b in &r.badges {
        s.push_str(&format!("  [{b}]"));
    }
    s
}

/// The lines of a list panel for `query`: group headings, then their rows
/// indented (rows without a group get the heading "Other" when other rows
/// have one).
pub(crate) fn list_lines(rows: &[PanelRow], query: &str) -> Vec<ListLine> {
    let shown = filter_rows(rows, query);
    let groups = group_rows(rows, &shown);
    let any = groups.iter().any(|(g, _)| g.is_some());
    let mut out = Vec::with_capacity(shown.len() + groups.len());
    for (group, idx) in groups {
        let heading = group.or_else(|| any.then(|| "Other".to_owned()));
        if let Some(h) = &heading {
            out.push(ListLine {
                text: format!("[{h}]"),
                row: None,
            });
        }
        for i in idx {
            let indent = if heading.is_some() { "    " } else { "" };
            out.push(ListLine {
                text: format!("{indent}{}", row_text(&rows[i])),
                row: Some(i),
            });
        }
    }
    out
}

/// LF and lone CR line ends as CR LF (what a multi-line `EDIT` shows).
pub(crate) fn crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + s.len() / 16);
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\r\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// Fixed panel metrics at 96 DPI (our choice, matching the settings
/// window's).
pub(crate) mod metrics {
    /// Outer margin.
    pub(crate) const MARGIN: i32 = 10;
    /// Edits, buttons.
    pub(crate) const CONTROL_HEIGHT: i32 = 24;
    /// Button width.
    pub(crate) const BUTTON_WIDTH: i32 = 96;
    /// Form label column.
    pub(crate) const LABEL_WIDTH: i32 = 150;
    /// Multi-line form field.
    pub(crate) const MULTILINE_HEIGHT: i32 = 72;
    /// Space between controls.
    pub(crate) const GAP: i32 = 6;
}

fn s(v: i32, scale: f32) -> i32 {
    (v as f32 * scale).round() as i32
}

/// What the panel's middle holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Body {
    /// A text edit.
    Text,
    /// A search edit, the list, and this many row-action buttons.
    List(usize),
    /// Form fields: for each, whether it is multi-line and how many help
    /// lines it has.
    Form(Vec<(bool, usize)>),
}

/// Where a panel's controls go.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PanelRects {
    /// The attribution line.
    pub who: Rect,
    /// The text edit or the list box.
    pub content: Rect,
    /// The search edit (lists).
    pub search: Option<Rect>,
    /// Row-action buttons (lists).
    pub row_actions: Vec<Rect>,
    /// Form fields: label, control, help.
    pub fields: Vec<(Rect, Rect, Rect)>,
    /// The note (what was cut).
    pub note: Rect,
    /// Panel buttons, right-aligned.
    pub buttons: Vec<Rect>,
}

/// Lays out a panel in a client area `w` × `h` at `scale` with text lines
/// `line` pixels high.
pub(crate) fn panel_rects(
    body: &Body,
    buttons: usize,
    w: i32,
    h: i32,
    scale: f32,
    line: i32,
) -> PanelRects {
    use metrics::*;
    let m = s(MARGIN, scale);
    let ctl = s(CONTROL_HEIGHT, scale);
    let gap = s(GAP, scale);
    let bw = s(BUTTON_WIDTH, scale);
    let inner = (w - 2 * m).max(0);
    let mut out = PanelRects {
        who: [m, m, inner, line.max(1) + gap / 2],
        ..PanelRects::default()
    };
    let top = m + out.who[3] + gap;
    let footer = if buttons > 0 { ctl + 2 * gap } else { gap };
    let note_h = line;
    let bottom = (h - m - footer - note_h).max(top);
    out.note = [m, bottom, inner, note_h];
    let by = h - m - ctl;
    let mut x = w - m;
    for _ in 0..buttons {
        x -= bw;
        out.buttons.push([x.max(m), by, bw, ctl]);
        x -= gap;
    }
    out.buttons.reverse();
    match body {
        Body::Text => out.content = [m, top, inner, (bottom - top - gap).max(0)],
        Body::List(actions) => {
            out.search = Some([m, top, inner, ctl]);
            let list_top = top + ctl + gap;
            let actions_h = if *actions > 0 { ctl + gap } else { 0 };
            out.content = [
                m,
                list_top,
                inner,
                (bottom - list_top - gap - actions_h).max(0),
            ];
            let ay = out.content[1] + out.content[3] + gap;
            let mut ax = m;
            for _ in 0..*actions {
                out.row_actions.push([ax, ay, bw, ctl]);
                ax += bw + gap;
            }
        }
        Body::Form(fields) => {
            let lw = s(LABEL_WIDTH, scale);
            let cx = m + lw + gap;
            let cw = (w - cx - m).max(0);
            let mut y = top;
            for (multi, help) in fields {
                let ch = if *multi {
                    s(MULTILINE_HEIGHT, scale)
                } else {
                    ctl
                };
                let hh = line * (*help as i32);
                out.fields.push((
                    [m, y + (ctl - line) / 2, lw, line],
                    [cx, y, cw, ch],
                    [cx, y + ch + gap / 2, cw, hh],
                ));
                y += ch + gap / 2 + hh + gap;
            }
            out.content = [m, top, inner, (y - top).max(0)];
        }
    }
    out
}

/// One line of a consent dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConsentLine {
    /// Large heading.
    Heading(String),
    /// Group heading (bold).
    Group(String),
    /// Plain text.
    Text(String),
    /// A check box for the individual row `index`.
    Check(usize, String),
    /// Small print (capability code and warning).
    Small(String),
}

/// The install consent as lines.
pub(crate) fn consent_lines(c: &InstallConsent) -> Vec<ConsentLine> {
    let mut out = vec![ConsentLine::Heading(c.heading.clone())];
    let mut identity = c.identity.clone();
    if let Some(b) = &c.badge {
        identity.push_str(&format!("  \u{26a0} {b}"));
    }
    out.push(ConsentLine::Text(identity));
    if let Some(d) = &c.description {
        out.push(ConsentLine::Text(d.clone()));
    }
    if let Some(w) = &c.warning {
        out.push(ConsentLine::Text(w.clone()));
    }
    for (group, rows) in &c.groups {
        out.push(ConsentLine::Group(group.title().to_owned()));
        for (i, r) in rows.iter().enumerate() {
            let text = format!(
                "{} ({})",
                r.text,
                crabitty_plugin_ui::wording::risk_label(r.risk)
            );
            out.push(if *group == ConsentGroup::Individual {
                ConsentLine::Check(i, text)
            } else {
                ConsentLine::Text(format!("\u{2022} {text}"))
            });
            let small = match &r.warning {
                Some(w) => format!("{} \u{b7} {w}", r.code),
                None => r.code.clone(),
            };
            out.push(ConsentLine::Small(small));
        }
    }
    if let Some(b) = &c.blocked {
        out.push(ConsentLine::Text(b.clone()));
    }
    out
}

/// The first-use question as lines (only the first-use window uses it).
#[allow(dead_code)]
pub(crate) fn first_use_lines(q: &FirstUse) -> Vec<ConsentLine> {
    let mut heading = q.heading.clone();
    if let Some(b) = &q.badge {
        heading.push_str(&format!("  \u{26a0} {b}"));
    }
    vec![
        ConsentLine::Heading(heading),
        ConsentLine::Text(q.body.clone()),
    ]
}

/// What a row of the Plugins page does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PluginRowKind {
    /// A plugin: its enable check box.
    Plugin {
        /// Id.
        id: String,
        /// Enabled now.
        enabled: bool,
        /// Stopped: the row's second button restarts it (spec 4.7).
        restartable: bool,
    },
    /// One of its grants: the row's second button revokes it.
    Grant {
        /// Plugin id.
        id: String,
        /// The capability.
        capability: Capability,
        /// Revoke is offered.
        revocable: bool,
    },
}

/// A row of the Plugins page in the settings window's row layout (title,
/// hint, control, second button, help).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PluginRow {
    /// Title.
    pub title: String,
    /// The line under it.
    pub hint: String,
    /// Help text (problems, the log's last lines).
    pub help: String,
    /// What it does.
    pub kind: PluginRowKind,
}

/// Log lines shown in a plugin's row.
const LOG_LINES_SHOWN: usize = 5;

/// The Plugins page's rows: per plugin a row with its enable check box,
/// then one row per grant with Revoke.
pub(crate) fn plugin_rows(entries: &[PluginEntry]) -> Vec<PluginRow> {
    let mut out = Vec::new();
    for e in entries {
        let mut title = format!("{} {}", e.name, e.version);
        match &e.badge {
            Some(b) => title.push_str(&format!("  \u{26a0} {b}")),
            None => title.push_str(&format!("  ({})", e.trust)),
        }
        let mut help = Vec::new();
        if e.high_risk_active {
            help.push(
                "Using a high-risk capability now (the red indicator in the tab bar).".to_owned(),
            );
        }
        help.extend(e.problems.iter().cloned());
        let tail = &e.log[e.log.len().saturating_sub(LOG_LINES_SHOWN)..];
        if !tail.is_empty() {
            help.push(format!("Log: {}", tail.join(" | ")));
        }
        if e.grants.is_empty() {
            help.push("No capabilities granted.".to_owned());
        }
        out.push(PluginRow {
            title,
            hint: format!("{} \u{b7} {}", e.id, e.state),
            help: help.join("\n"),
            kind: PluginRowKind::Plugin {
                id: e.id.clone(),
                enabled: e.enabled,
                restartable: e.restartable,
            },
        });
        for g in &e.grants {
            out.push(PluginRow {
                title: format!("    {}", g.text),
                hint: format!("    {} \u{b7} {} \u{b7} {}", g.code, g.how, g.when),
                help: String::new(),
                kind: PluginRowKind::Grant {
                    id: e.id.clone(),
                    capability: g.capability.clone(),
                    revocable: g.revocable,
                },
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_core::plugins::Tone;

    fn row(id: &str, group: Option<&str>) -> PanelRow {
        PanelRow {
            id: id.into(),
            title: id.into(),
            detail: (id == "a").then(|| "10.0.0.1".into()),
            group: group.map(Into::into),
            badges: if id == "a" {
                vec!["prod".into()]
            } else {
                Vec::new()
            },
            tone: Tone::Normal,
        }
    }

    #[test]
    fn list_lines_group_and_map_rows() {
        let rows = [row("a", Some("g")), row("b", None), row("c", Some("g"))];
        let lines = list_lines(&rows, "");
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "[g]",
                "    a \u{2014} 10.0.0.1  [prod]",
                "    c",
                "[Other]",
                "    b"
            ]
        );
        let map: Vec<Option<usize>> = lines.iter().map(|l| l.row).collect();
        assert_eq!(map, [None, Some(0), Some(2), None, Some(1)]);
        let plain = list_lines(&[row("x", None)], "");
        assert_eq!(plain[0].text, "x", "no headings when nothing is grouped");
        assert!(list_lines(&rows, "zzz").is_empty());
    }

    #[test]
    fn crlf_line_ends() {
        assert_eq!(crlf("a\nb\r\nc\rd"), "a\r\nb\r\ncd");
    }

    #[test]
    fn panel_layout_at_two_scales() {
        for scale in [1.0f32, 1.5] {
            let m = s(metrics::MARGIN, scale);
            let r = panel_rects(&Body::List(2), 1, 600, 400, scale, 16);
            let search = r.search.unwrap();
            assert_eq!(search[0], m);
            assert!(r.content[1] > search[1] + search[3]);
            assert_eq!(r.row_actions.len(), 2);
            assert!(r.row_actions[0][1] >= r.content[1] + r.content[3]);
            assert_eq!(r.buttons.len(), 1);
            assert_eq!(r.buttons[0][0] + r.buttons[0][2], 600 - m);
            assert!(r.note[1] + r.note[3] <= r.buttons[0][1]);
            let f = panel_rects(
                &Body::Form(vec![(false, 1), (true, 0)]),
                2,
                600,
                400,
                scale,
                16,
            );
            assert_eq!(f.fields.len(), 2);
            assert!(f.fields[1].1[1] >= f.fields[0].2[1] + f.fields[0].2[3]);
            assert_eq!(f.fields[1].1[3], s(metrics::MULTILINE_HEIGHT, scale));
            assert!(f.buttons[0][0] < f.buttons[1][0]);
        }
    }

    #[test]
    fn plugin_rows_and_consent_lines() {
        use crabitty_core::plugins::{PluginState, PluginSummary};
        use crabitty_plugin_api::PluginId;
        use crabitty_plugin_package::grants::{Grant, GrantHow};
        let mut admin = crabitty_plugin_ui::MemoryAdmin::default();
        admin
            .grants
            .plugin
            .entry(PluginId::parse("dev.example.a").unwrap())
            .or_default()
            .push(Grant {
                capability: Capability::ScrollbackRead,
                how: GrantHow::Individual,
                at: 0,
            });
        admin.logs.insert(
            "dev.example.a".into(),
            (0..9).map(|i| format!("l{i}")).collect(),
        );
        let entries = crabitty_plugin_ui::page::entries(
            &[PluginSummary {
                id: "dev.example.a".into(),
                name: "A".into(),
                version: "1.0.0".into(),
                trust: "unsigned",
                untrusted: true,
                state: PluginState::Active,
                high_risk_active: true,
                high_risk_capability: None,
            }],
            &[],
            &admin,
        );
        let rows = plugin_rows(&entries);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "A 1.0.0  \u{26a0} unsigned");
        assert!(rows[0].help.contains("Log: l4 | l5 | l6 | l7 | l8"));
        assert!(rows[0].help.starts_with("Using a high-risk"));
        assert!(matches!(
            &rows[1].kind,
            PluginRowKind::Grant {
                revocable: true,
                capability: Capability::ScrollbackRead,
                ..
            }
        ));
        let q = FirstUse::new(
            "A (unsigned plugin)",
            Some("unsigned".into()),
            &Capability::ClipboardRead,
        );
        assert_eq!(
            first_use_lines(&q)[0],
            ConsentLine::Heading("Allow A (unsigned plugin)?  \u{26a0} unsigned".into())
        );
    }
}
