//! Tests of the plugin UI rules: hostile text, hostile panel models,
//! status coalescing, the indicator and attribution.

use std::time::{Duration, Instant};

use super::*;
use crate::plugins::{FieldKind, FormField, PanelContent, PanelModel, PanelRow};

fn row(id: &str, title: &str, group: Option<&str>) -> PanelRow {
    PanelRow {
        id: id.into(),
        title: title.into(),
        detail: None,
        group: group.map(Into::into),
        badges: Vec::new(),
        tone: Tone::Normal,
    }
}

fn list(rows: Vec<PanelRow>) -> PanelModel {
    PanelModel {
        plugin: "dev.example.p".into(),
        panel: "hosts".into(),
        title: "Hosts".into(),
        window: None,
        content: PanelContent::List {
            rows,
            row_actions: vec![("connect".into(), "Connect".into(), Tone::Accent)],
        },
        buttons: Vec::new(),
    }
}

#[test]
fn lines_lose_controls_bidi_and_hidden_format_characters() {
    // A right-to-left override that would display "exe.txt" as
    // "txt.exe", an isolate, zero-width spaces, escapes and line breaks.
    let s = "ok\u{202E}txt.exe\u{2066}x\u{2069}\u{200B}\x1b[31m\r\nnext\tcol\u{FEFF}";
    assert_eq!(sanitize_line(s, 100), "oktxt.exex[31m next col");
    // ZWJ sequences survive.
    assert_eq!(sanitize_line("a\u{200D}b", 10), "a\u{200D}b");
    assert!(is_hidden_format('\u{200F}') && !is_hidden_format('\u{200D}'));
}

#[test]
fn lines_are_cut_with_an_ellipsis_at_the_limit() {
    assert_eq!(sanitize_line("abcdef", 6), "abcdef");
    assert_eq!(sanitize_line("abcdefg", 6), "abcde\u{2026}");
    assert_eq!(sanitize_line("  a   b  ", 10), "a b");
    assert_eq!(sanitize_line("abc", 0), "");
    // A huge hostile string is read only up to a bound.
    let huge = "\u{202E}".repeat(5_000_000) + "visible";
    let start = Instant::now();
    let out = sanitize_line(&huge, 48);
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(out, "\u{2026}");
    let long = "x".repeat(10_000_000);
    assert_eq!(sanitize_line(&long, 48).chars().count(), 48);
}

#[test]
fn blocks_keep_lines_and_tabs_and_cut_long_lines() {
    let (s, c) = sanitize_block("a\r\nb\rc\n\td\x07\u{202D}", 100, 10, 100);
    assert_eq!(s, "a\nb\nc\n\td");
    assert_eq!(c, BlockCuts::default());
    let (s, c) = sanitize_block(&"y".repeat(50), 1000, 10, 10);
    assert_eq!(s, format!("{}\u{2026}", "y".repeat(10)));
    assert_eq!(c.long_lines, 1);
    let (s, c) = sanitize_block("1\n2\n3\n4", 1000, 2, 10);
    assert_eq!(s, "1\n2");
    assert!(c.truncated);
    let (s, c) = sanitize_block(&"z".repeat(100), 10, 10, 1000);
    assert_eq!(s.len(), 10);
    assert!(c.truncated);
}

#[test]
fn ids_keep_their_bytes_but_lose_controls_and_length() {
    assert_eq!(clamp_id("host-1 \u{202E}", 64), "host-1 \u{202E}");
    assert_eq!(clamp_id("a\nb", 64), "ab");
    assert_eq!(clamp_id(&"é".repeat(200), 5), "éé");
}

#[test]
fn hostile_list_is_bounded_unique_and_fast() {
    let mut rows: Vec<PanelRow> = (0..250_000)
        .map(|i| row(&format!("r{i}"), &"T".repeat(10_000), None))
        .collect();
    rows.insert(1, row("r0", "duplicate id", None));
    let mut model = list(rows);
    model.title = format!("\u{202E}{}", "t".repeat(100_000));
    let start = Instant::now();
    let (m, cuts) = clamp_panel(&model);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    let PanelContent::List { rows, .. } = &m.content else {
        panic!("a list");
    };
    assert_eq!(rows.len(), limits::ROWS);
    assert_eq!(rows[1].id, "r1", "the repeated id is dropped");
    assert!(
        rows.iter()
            .all(|r| r.title.chars().count() <= limits::ROW_TITLE)
    );
    assert_eq!(m.title.chars().count(), limits::TITLE);
    assert!(!m.title.contains('\u{202E}'));
    assert_eq!(cuts.rows_dropped, 250_001 - limits::ROWS);
    assert!(cuts.note().unwrap().contains("rows not shown"));
}

#[test]
fn hostile_text_and_form_are_bounded() {
    let text = PanelModel {
        content: PanelContent::Text(format!("{}\n", "w".repeat(10_000)).repeat(500)),
        buttons: (0..100)
            .map(|i| {
                (
                    format!("b{i}"),
                    "\u{1b}]8;;x\u{7}Label".into(),
                    Tone::Normal,
                )
            })
            .collect(),
        ..list(Vec::new())
    };
    let (m, cuts) = clamp_panel(&text);
    let PanelContent::Text(t) = &m.content else {
        panic!("text");
    };
    assert!(t.len() <= limits::TEXT_BYTES);
    assert!(
        t.lines()
            .all(|l| l.chars().count() <= limits::LINE_CHARS + 1)
    );
    // Reading stops after four characters per allowed byte (about 420 of
    // the 500 lines of 10 000 characters); each of those was cut.
    assert_eq!(cuts.text.long_lines, 420);
    assert!(cuts.text.truncated);
    assert_eq!(m.buttons.len(), limits::BUTTONS);
    assert_eq!(m.buttons[0].1, "]8;;xLabel");
    let field = |kind: FieldKind, value: &str| FormField {
        id: "f".into(),
        label: "L".into(),
        help: None,
        kind,
        value: value.into(),
        error: Some("\u{200E}".into()),
    };
    let form = PanelModel {
        content: PanelContent::Form(
            [
                field(FieldKind::Integer(10, 1), "99"),
                field(FieldKind::Integer(1, 10), "nope"),
                field(FieldKind::Toggle, "yes"),
                field(FieldKind::Text(false), &"v\u{202E}".repeat(10_000)),
                field(FieldKind::Choice(vec![("a".into(), "A".into()); 1000]), "a"),
            ]
            .into_iter()
            .cycle()
            .take(100)
            .collect(),
        ),
        ..list(Vec::new())
    };
    let (m, cuts) = clamp_panel(&form);
    let PanelContent::Form(f) = &m.content else {
        panic!("form");
    };
    assert_eq!(f.len(), limits::FIELDS);
    assert_eq!(cuts.fields_dropped, 36);
    assert_eq!(f[0].kind, FieldKind::Integer(1, 10));
    assert_eq!(f[0].value, "10");
    assert_eq!(f[1].value, "1");
    assert_eq!(f[2].value, "false");
    assert_eq!(f[3].value.chars().count(), limits::VALUE_LINE);
    assert!(!f[3].value.contains('\u{202E}'));
    assert!(
        f[0].error.is_none(),
        "an error of nothing visible is no error"
    );
    let FieldKind::Choice(c) = &f[4].kind else {
        panic!("choice");
    };
    assert_eq!(c.len(), limits::CHOICES);
    assert_eq!(
        form_values(&f[..2]),
        [("f".into(), "10".into()), ("f".into(), "1".into())]
    );
}

#[test]
fn filter_and_groups_keep_list_order() {
    let rows = vec![
        row("1", "alpha", Some("prod")),
        row("2", "beta", None),
        row("3", "gamma", Some("prod")),
        row("4", "Alpine", Some("lab")),
    ];
    assert_eq!(filter_rows(&rows, " AL "), [0, 3]);
    assert_eq!(filter_rows(&rows, "prod"), [0, 2]);
    let all = filter_rows(&rows, "");
    assert_eq!(
        group_rows(&rows, &all),
        [
            (Some("prod".into()), vec![0, 2]),
            (None, vec![1]),
            (Some("lab".into()), vec![3]),
        ]
    );
}

fn seg(item: &str, text: &str, window: Option<WindowId>) -> StatusSegment {
    StatusSegment {
        plugin: "dev.example.p".into(),
        item: item.into(),
        window,
        text: text.into(),
        tooltip: None,
        action: None,
        tone: Tone::Normal,
        right: true,
        priority: 0,
        icon: None,
        short: None,
    }
}

#[test]
fn status_updates_are_coalesced_per_item() {
    // Broken, a plugin's item would change on screen as often as its
    // plugin sends (a flicker), or one item's wait would hold back
    // another's, or an item would show something it no longer says.
    let w = WindowId(7);
    let t0 = Instant::now();
    let settle = crate::calm::SETTLE;
    let mut b = StatusBoard::new();
    assert_eq!(b.update(&[seg("a", "1", None)], t0), None);
    let shown =
        |b: &StatusBoard| -> Vec<String> { b.visible(w).into_iter().map(|s| s.text).collect() };
    assert_eq!(shown(&b), ["1"], "a first appearance shows at once");
    // A flood within the second: only the last value waits.
    let mut deadline = None;
    for i in 2..50 {
        deadline = b.update(
            &[seg("a", &i.to_string(), None)],
            t0 + Duration::from_millis(i),
        );
    }
    assert_eq!(shown(&b), ["1"]);
    assert_eq!(deadline, Some(t0 + settle));
    // Another item is not held back by the first.
    b.update(
        &[seg("a", "49", None), seg("b", "other", Some(w))],
        t0 + Duration::from_millis(60),
    );
    assert_eq!(shown(&b), ["1", "other"]);
    let (changed, next) = b.tick(t0 + settle - Duration::from_millis(1));
    assert!(!changed);
    assert_eq!(next, Some(t0 + settle));
    let (changed, next) = b.tick(t0 + settle);
    assert!(changed);
    assert_eq!(next, None);
    assert_eq!(shown(&b), ["49", "other"]);
    // Ten changes in a second show as at most two.
    let start = t0 + settle;
    let mut seen = vec![shown(&b)[0].clone()];
    for i in 0..10u64 {
        let t = start + Duration::from_millis(100 * i);
        b.update(
            &[seg("a", &format!("n{i}"), None), seg("b", "other", Some(w))],
            t,
        );
        b.tick(t);
        let now = shown(&b)[0].clone();
        if seen.last() != Some(&now) {
            seen.push(now);
        }
    }
    b.tick(start + settle);
    let now = shown(&b)[0].clone();
    if seen.last() != Some(&now) {
        seen.push(now);
    }
    assert!(seen.len() <= 3, "{seen:?}");
    assert_eq!(
        seen.last().map(String::as_str),
        Some("n9"),
        "the last one shows"
    );
    // Other windows never see an item of this one.
    assert_eq!(b.visible(WindowId(8)).len(), 1);
}

#[test]
fn an_item_settles_unless_it_becomes_more_urgent() {
    // Broken, a warning or an error would wait a second to show, a change
    // back to normal would show at once (and flicker with the next), or a
    // removed item would vanish and come back.
    let w = WindowId(1);
    let t0 = Instant::now();
    let settle = crate::calm::SETTLE;
    let tone = |b: &StatusBoard| b.visible(w).first().map(|s| s.tone);
    let with = |tone: Tone| StatusSegment {
        tone,
        ..seg("a", "sync", None)
    };
    let mut b = StatusBoard::new();
    b.update(&[with(Tone::Normal)], t0);
    // Towards warning: at once (after the floor of the interval).
    b.update(&[with(Tone::Warning)], t0 + STATUS_INTERVAL);
    assert_eq!(tone(&b), Some(Tone::Warning));
    // Towards error: at once too.
    b.update(&[with(Tone::Error)], t0 + STATUS_INTERVAL * 2);
    assert_eq!(tone(&b), Some(Tone::Error));
    // Back to normal: a second after the last change shown.
    let last = t0 + STATUS_INTERVAL * 2;
    let next = b.update(&[with(Tone::Normal)], last + Duration::from_millis(300));
    assert_eq!(tone(&b), Some(Tone::Error));
    assert_eq!(next, Some(last + settle));
    b.tick(last + settle);
    assert_eq!(tone(&b), Some(Tone::Normal));
    // A removed item stays a second.
    let shown_at = last + settle;
    let next = b.update(&[], shown_at + Duration::from_millis(10));
    assert_eq!(b.visible(w).len(), 1);
    assert_eq!(next, Some(shown_at + settle));
    // Back within the second: it never left.
    b.update(&[with(Tone::Normal)], shown_at + Duration::from_millis(500));
    b.tick(shown_at + settle);
    assert_eq!(b.visible(w).len(), 1);
    // Removed for good: gone a second later.
    b.update(&[], shown_at + settle * 2);
    b.tick(shown_at + settle * 3);
    assert!(b.visible(w).is_empty());
    // An item that never showed before shows at once.
    b.update(&[seg("new", "hello", None)], shown_at + settle * 3);
    assert_eq!(b.visible(w).len(), 1);
    // An item with an icon and no text shows; one with neither does not.
    let icon_only = StatusSegment {
        icon: Some(crate::plugins::StatusIcon::Shield),
        ..seg("i", "", None)
    };
    let mut b = StatusBoard::new();
    b.update(&[icon_only, seg("e", "", None)], t0);
    assert_eq!(b.visible(w).len(), 1);
}

/// Broken, the board would keep a slot for every item it ever showed: with
/// an item per window it would grow with every window opened and closed.
#[test]
fn items_that_are_gone_are_forgotten() {
    let t0 = Instant::now();
    let settle = crate::calm::SETTLE;
    let mut b = StatusBoard::new();
    let of = |n: u64| seg("branch", "main", Some(WindowId(n)));
    b.update(&[of(1), of(2)], t0);
    assert_eq!(b.slots.len(), 2);
    // Window 2 closed: its item is hidden a settle time later, and still
    // coalesced for another.
    let gone = t0 + settle;
    b.update(&[of(1)], gone);
    assert!(b.visible(WindowId(2)).is_empty());
    assert_eq!(b.slots.len(), 2, "coming back soon is still coalesced");
    b.update(&[of(1)], gone + settle);
    assert_eq!(b.slots.len(), 1, "forgotten");
    assert_eq!(b.visible(WindowId(1)).len(), 1);
    // The next window's item shows at once, as a first appearance does.
    b.update(&[of(1), of(3)], gone + settle);
    assert_eq!(b.visible(WindowId(3)).len(), 1);
}

#[test]
fn status_text_is_sanitised_and_ordered() {
    let w = WindowId(1);
    let mut b = StatusBoard::new();
    let mut left = seg("l", "left", None);
    left.right = false;
    let mut hi = seg("h", "\u{202E}high\nprio", None);
    hi.priority = 5;
    let long = seg("x", &"y".repeat(500), None);
    b.update(
        &[long, hi, left, seg("e", " \u{200B} ", None)],
        Instant::now(),
    );
    let v = b.visible(w);
    let texts: Vec<&str> = v.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(texts[0], "left");
    assert_eq!(texts[1], "high prio");
    assert_eq!(texts[2].chars().count(), limits::STATUS_TEXT);
    assert_eq!(v.len(), 3, "an empty text is not shown");
}

fn summary(name: &str, untrusted: bool, active: bool) -> PluginSummary {
    PluginSummary {
        id: format!("dev.example.{}", name.to_lowercase()),
        name: name.into(),
        version: "1.0.0".into(),
        trust: if untrusted { "unsigned" } else { "bundled" },
        untrusted,
        state: PluginState::Active,
        high_risk_active: active,
        high_risk_capability: None,
    }
}

#[test]
fn indicator_names_the_plugin_or_counts() {
    assert_eq!(indicator_label(&[summary("A", false, false)]), None);
    assert_eq!(indicator_tooltip(&[summary("A", false, false)]), None);
    assert_eq!(
        indicator_label(&[
            summary("Audit\u{202E}Log", false, true),
            summary("B", false, false)
        ]),
        Some("AuditLog is using a risky permission".into())
    );
    assert_eq!(
        indicator_label(&[summary("A", true, true), summary("B", false, true)]),
        Some("2 plugins are using a risky permission".into())
    );
    let mut long = summary(&"n".repeat(100), true, true);
    long.name = "n".repeat(100);
    let label = indicator_label(&[long]).unwrap();
    assert_eq!(
        label.split(' ').next().unwrap().chars().count(),
        limits::INDICATOR_NAME
    );
}

fn using(name: &str, permission: &str) -> PluginSummary {
    PluginSummary {
        high_risk_capability: Some(permission.into()),
        ..summary(name, true, true)
    }
}

/// The label says in words what the plugin is doing, never the
/// permission's identifier; several plugins are counted.
#[test]
fn indicator_says_what_the_plugin_is_doing() {
    let audit = using("Audit Log", "terminal.commands");
    assert_eq!(
        indicator_label(std::slice::from_ref(&audit)).as_deref(),
        Some("Audit Log is reading commands")
    );
    assert_eq!(
        indicator_tooltip(std::slice::from_ref(&audit)).as_deref(),
        Some("Audit Log is reading commands.")
    );
    let scoped = using("Hosts", "pty.write:any");
    assert_eq!(
        indicator_label(std::slice::from_ref(&scoped)).as_deref(),
        Some("Hosts is typing in a terminal")
    );
    let both = [audit.clone(), using("Other", "terminal.commands")];
    assert_eq!(
        indicator_label(&both).as_deref(),
        Some("2 plugins are reading commands")
    );
    let mixed = [audit.clone(), scoped.clone()];
    assert_eq!(
        indicator_label(&mixed).as_deref(),
        Some("2 plugins use risky permissions")
    );
    assert_eq!(
        indicator_tooltip(&mixed).as_deref(),
        Some("Audit Log is reading commands and Hosts is typing in a terminal.")
    );
    let three = [audit.clone(), scoped.clone(), using("Files", "fs.read")];
    assert_eq!(
        indicator_tooltip(&three).as_deref(),
        Some(
            "Audit Log is reading commands, Hosts is typing in a terminal and Files is \
             reading files."
        )
    );
    let many: Vec<PluginSummary> = (0..6)
        .map(|i| using(&format!("P{i}"), "scrollback.read"))
        .collect();
    let tip = indicator_tooltip(&many).unwrap();
    assert!(tip.starts_with("P0 is reading the screen, P1"), "{tip}");
    assert!(
        tip.ends_with(" and 2 more plugins are using risky permissions."),
        "{tip}"
    );
    // No permission identifier on screen, whatever the host sent.
    for (perm, _) in ACTIVITY {
        let label = indicator_label(&[using("X", perm)]).unwrap();
        assert!(!label.contains('.'), "{label}");
    }
    let odd = using("X", "made.up");
    assert_eq!(
        indicator_label(&[odd]).as_deref(),
        Some("X is using a risky permission")
    );
}

/// The common label fits the indicator at its widest: the chrome font is
/// the terminal's cell width, about 9 px at the default 11 pt; measured
/// here at 10 px per character.
#[test]
fn common_indicator_labels_fit_without_cutting() {
    use crate::chrome::metrics;
    let room = |label: &str| {
        let text = label.chars().count() as u32 * 10;
        2 * u32::from(metrics::STATUS_PADDING)
            + u32::from(metrics::ICON)
            + text
            + u32::from(metrics::STATUS_PADDING) / 2
    };
    for label in [
        "Audit Log is reading commands",
        "SSH Hosts is typing in a terminal",
        "2 plugins use risky permissions",
    ] {
        assert!(
            room(label) <= u32::from(metrics::INDICATOR_MAX_WIDTH),
            "{label}: {}",
            room(label)
        );
    }
}

#[test]
fn prompts_name_the_plugin_and_its_badge() {
    let s = summary("Hosts", true, false);
    assert_eq!(attribution(Some(&s), &s.id), "Hosts (unsigned plugin)");
    let b = summary("Audit", false, false);
    assert_eq!(attribution(Some(&b), &b.id), "Audit (bundled plugin)");
    assert_eq!(
        attribution(None, "dev.x.y\u{202E}"),
        "dev.x.y (unknown plugin)"
    );
    let req = ConfirmRequest {
        title: "System update\u{202E}".into(),
        detail: "Your session expired.\x1b[2J".into(),
        accept: "Cancel".into(),
        destructive: false,
    };
    let c = attributed_confirm("Hosts (unsigned plugin)", &req);
    assert_eq!(c.title, "Hosts (unsigned plugin) asks");
    assert_eq!(c.detail, "System update\n\nYour session expired.[2J");
    assert_eq!(c.accept, "OK", "the accept button cannot read Cancel");
    let p = PluginPrompt::pick(
        "dev.x.y",
        3,
        "w".into(),
        &vec![("id".into(), "t\nx".into(), Some("".into()), "k".into()); 20_000],
    );
    let PromptKind::Pick(items) = &p.kind else {
        panic!("pick");
    };
    assert_eq!(items.len(), limits::PICK_ITEMS);
    assert_eq!(items[0].title, "t x");
    assert_eq!(items[0].detail, None);
}

#[test]
fn attribution_names_the_plugin_and_captions_its_trust() {
    let at = |trust: &'static str, untrusted: bool| {
        let mut s = summary("Hosts", untrusted, false);
        s.trust = trust;
        attribution_parts(Some(&s), &s.id)
    };
    let cases = [
        ("bundled", false, "Bundled plugin", false),
        ("trusted", false, "Trusted plugin", false),
        (
            "signed (not endorsed)",
            true,
            "Signed plugin, publisher not verified",
            true,
        ),
        ("unsigned", true, "Unsigned plugin", true),
        // A label that disagrees with the flag, or a new one, is unknown
        // and warned about.
        ("bundled", true, "Unknown plugin", true),
        ("unsigned", false, "Unknown plugin", true),
        ("someday", false, "Unknown plugin", true),
    ];
    for (trust, untrusted, caption, warn) in cases {
        let a = at(trust, untrusted);
        assert_eq!(a.name, "Hosts");
        assert_eq!((a.caption, a.untrusted), (caption, warn), "{trust}");
    }
    assert_eq!(
        at("signed (not endorsed)", true).line(),
        "Hosts (signed plugin, publisher not verified)"
    );
    let none = attribution_parts(None, "dev.x.y\u{202E}");
    assert_eq!(none.name, "dev.x.y");
    assert_eq!((none.caption, none.untrusted), ("Unknown plugin", true));
    // A plugin without a name is named by its id.
    let mut s = summary("", false, false);
    s.id = "dev.example.x".into();
    assert_eq!(attribution_parts(Some(&s), &s.id).name, "dev.example.x");
}

#[test]
fn panel_window_title_drops_a_repeated_name() {
    assert_eq!(panel_window_title("", "Audit Log"), "Audit Log");
    assert_eq!(panel_window_title("Audit Log", "Audit Log"), "Audit Log");
    assert_eq!(
        panel_window_title("audit log: today", "Audit Log"),
        "audit log: today"
    );
    assert_eq!(
        panel_window_title("SSH hosts", "Hosts"),
        "SSH hosts \u{b7} Hosts"
    );
    assert_eq!(panel_window_title("Anything", ""), "Anything");
}

fn summary_in(state: PluginState, trust: &'static str) -> PluginSummary {
    PluginSummary {
        id: "dev.example.p".into(),
        name: "P".into(),
        version: "1.0.0".into(),
        trust,
        untrusted: trust != "bundled" && trust != "trusted",
        state,
        high_risk_active: false,
        high_risk_capability: None,
    }
}

fn detail(starts: Vec<StartWhen>) -> PluginDetail {
    PluginDetail {
        id: "dev.example.p".into(),
        part_of: None,
        gui: true,
        daemon: false,
        starts,
        at_startup: crate::plugins::StartupBand::NotAtStartup,
        ran_this_session: false,
        startup_pending: false,
        permissions: Vec::new(),
        problems: Vec::new(),
    }
}

#[test]
fn activity_text_says_what_the_plugin_is_doing() {
    let product = crabitty_brand::PRODUCT_NAME;
    let d = detail(vec![StartWhen::Command]);
    let say =
        |state: PluginState, d: &PluginDetail| activity_text(&summary_in(state, "bundled"), d);
    assert_eq!(say(PluginState::Disabled, &d), "Off");
    let mut daemon_only = d.clone();
    daemon_only.gui = false;
    daemon_only.daemon = true;
    assert_eq!(
        say(
            PluginState::Unavailable("runs only in session daemons".into()),
            &daemon_only
        ),
        "Runs in the session daemon"
    );
    // Switched off wins over where it runs.
    assert_eq!(say(PluginState::Disabled, &daemon_only), "Off");
    assert_eq!(
        say(PluginState::Unavailable("needs plugin API ^2.0".into()), &d),
        format!("Cannot start: needs a newer version of {product}")
    );
    assert_eq!(
        say(
            PluginState::Unavailable("untrusted plugins are switched off\u{202E}".into()),
            &d
        ),
        "Cannot start: untrusted plugins are switched off"
    );
    assert_eq!(
        say(PluginState::Failed("timed out".into()), &d),
        "Stopped: timed out"
    );
    assert_eq!(say(PluginState::Activating, &d), "Starting\u{2026}");
    assert_eq!(say(PluginState::Active, &d), "Running");
    let mut pending = d.clone();
    pending.startup_pending = true;
    pending.ran_this_session = true;
    assert_eq!(say(PluginState::Idle, &pending), "Starts in a moment");
    let mut ran = d.clone();
    ran.ran_this_session = true;
    assert_eq!(
        say(PluginState::Idle, &ran),
        "Not running now; starts again when needed"
    );
    // Triggers: one, two, many; repeated sentences once.
    assert_eq!(
        say(PluginState::Idle, &d),
        "Starts when needed: when you use one of its commands"
    );
    assert_eq!(
        say(
            PluginState::Idle,
            &detail(vec![
                StartWhen::NotifyKind,
                StartWhen::NotifyKind,
                StartWhen::Uri("ssh".into())
            ])
        ),
        "Starts when needed: when a notification is sent through it or when you open a ssh: link"
    );
    assert_eq!(
        say(
            PluginState::Idle,
            &detail(vec![
                StartWhen::Command,
                StartWhen::View,
                StartWhen::Event("commands".into()),
                StartWhen::Event("panes".into()),
                StartWhen::Event("bell".into()),
                StartWhen::BusEvent,
                StartWhen::Hook,
                StartWhen::Channel,
                StartWhen::Session,
            ])
        ),
        "Starts when needed: when you use one of its commands, when you open one of its \
         windows, when a command runs, when a pane opens or closes, when a terminal rings its \
         bell, when something it listens for happens, when a program it works with calls it, \
         when another part of it connects or when a session starts or is attached"
    );
    assert_eq!(
        say(PluginState::Idle, &detail(Vec::new())),
        "Not running now"
    );
    // The second line, only for a plugin of both hosts.
    assert_eq!(background_line(&d), None);
    assert_eq!(background_line(&daemon_only), None);
    let mut both = d.clone();
    both.daemon = true;
    assert_eq!(
        background_line(&both).as_deref(),
        Some("Also runs in the session daemon, for your sessions.")
    );
}

#[test]
fn trust_text_has_no_internal_words() {
    let product = crabitty_brand::PRODUCT_NAME;
    let text = |t| trust_text(&summary_in(PluginState::Idle, t));
    assert_eq!(text("bundled"), format!("Comes with {product}"));
    assert_eq!(text("trusted"), "From a trusted publisher");
    assert_eq!(
        text("signed (not endorsed)"),
        "Signed by a publisher you have not trusted"
    );
    assert_eq!(text("unsigned"), "Not signed");
    assert_eq!(text("something new"), "Not signed");
    for t in ["bundled", "trusted", "signed (not endorsed)", "unsigned"] {
        let s = text(t).to_lowercase();
        for word in ["bundled", "endorsed", "unsigned", "trust level", "("] {
            assert!(!s.contains(word), "{s:?} says {word:?}");
        }
    }
}

#[test]
fn permission_captions() {
    let product = crabitty_brand::PRODUCT_NAME;
    assert_eq!(
        permission_caption(&PermissionHow::Bundled),
        format!("Comes with {product}")
    );
    assert_eq!(
        permission_caption(&PermissionHow::Declared),
        "Allowed by its declaration"
    );
    assert_eq!(
        permission_caption(&PermissionHow::Stored { at_ms: Some(1) }),
        "Allowed when installed"
    );
    assert_eq!(
        permission_caption(&PermissionHow::Stored { at_ms: None }),
        "Allowed when installed"
    );
    assert_eq!(
        permission_caption(&PermissionHow::AsksFirst),
        "Asks the first time"
    );
    assert_eq!(
        permission_caption(&PermissionHow::AllowedThisSession),
        "Allowed this session"
    );
    assert_eq!(
        permission_caption(&PermissionHow::RefusedThisSession),
        "Refused this session"
    );
}
