//! What each status pill of a window shows in the icon form and with words
//! (`tabs.status_pills`), their tooltips, and the room a pill keeps
//! (`docs/specs/daily-driver.md` 4.3; `crate::calm`).

use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_config::model::StatusPills;
use crabitty_render::ChromeIcon;
use crabitty_session_proto::intent::SizePolicy;

use super::TerminalWindow;
use super::session_tests::{
    FakeLink, TestHost, info, layout_update, local_window, split_layout, window_with,
};
use crate::chrome::{IconColor, PillIcon, StatusChrome, pill_width};
use crate::plugins::{StatusIcon, StatusSegment, Tone};
use crate::session::{
    ConnectionState, ControlMember, ControlTransport, Rights, Role, RosterMember, RosterWho,
    SessionUpdate, ViewMode,
};

fn config(pills: StatusPills) -> Config {
    let mut c = Config::default();
    c.window.padding = 0;
    c.tabs.status_pills = pills;
    c
}

/// A session window `work @ box`, attached and laid out, whose pills take
/// the form `pills`.
fn attached(pills: StatusPills) -> (TerminalWindow, TestHost, FakeLink) {
    let link = FakeLink::default();
    let (mut w, mut host) = window_with(config(pills), &link);
    let (l, _, _) = split_layout();
    link.push(layout_update(l, 1));
    link.push(SessionUpdate::Size {
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
    });
    w.on_wake(&mut host, Instant::now());
    (w, host, link)
}

fn state(w: &mut TerminalWindow, host: &mut TestHost, link: &FakeLink, s: ConnectionState) {
    link.with(|x| x.info = Some(info(Role::ReadWrite, ViewMode::Follow, s.clone())));
    link.push(SessionUpdate::Connection(s));
    w.on_wake(host, Instant::now());
}

fn label(w: &TerminalWindow) -> StatusChrome {
    w.chrome_model().status[0].clone()
}

fn icon(s: &StatusChrome) -> Option<(ChromeIcon, IconColor)> {
    s.icon.map(|i| (i.icon, i.color))
}

fn account(client: u64, name: &str, role: Role) -> RosterMember {
    RosterMember {
        client,
        me: false,
        who: RosterWho::Account,
        label: name.into(),
        role,
        focused: None,
        typing: false,
    }
}

fn me() -> RosterMember {
    RosterMember {
        me: true,
        who: RosterWho::Owner,
        ..account(1, "alex", Role::ReadWrite)
    }
}

fn program(control: u64, rights: u8) -> ControlMember {
    ControlMember {
        control,
        label: "p".into(),
        pid: Some(4000),
        uid: Some(1000),
        transport: ControlTransport::Local,
        rights: Rights(rights),
        token: None,
        opened_ms: 0,
        writes: 0,
        last_write_ms: None,
        who: None,
    }
}

#[test]
fn the_label_shows_a_check_while_connected_and_its_words_when_not() {
    // Broken, the label would still say "connected" in the icon form, lose
    // the state's words when the person is needed, or show the wrong icon
    // or colour for a state.
    let (mut w, mut host, link) = attached(StatusPills::Icons);
    let l = label(&w);
    assert_eq!(l.text, "work @ box");
    assert_eq!(icon(&l), Some((ChromeIcon::Check, IconColor::Success)));
    assert_eq!(l.tone, Tone::Accent);
    // The tooltip starts with the state in a sentence.
    assert!(
        w.status_tooltip(0)
            .unwrap()
            .starts_with("Connected to the session work on box.\n")
    );
    state(
        &mut w,
        &mut host,
        &link,
        ConnectionState::Connected { screen_mode: true },
    );
    assert_eq!(label(&w).text, "work @ box \u{b7} screen mode");
    state(
        &mut w,
        &mut host,
        &link,
        ConnectionState::Reconnecting {
            next_attempt_ms: 2_500,
            unacked_input: 0,
        },
    );
    let l = label(&w);
    assert_eq!(l.text, "work @ box \u{b7} reconnecting 3 s");
    assert_eq!(icon(&l), Some((ChromeIcon::Alert, IconColor::Warning)));
    for (s, words) in [
        (ConnectionState::Connecting, "connecting"),
        (ConnectionState::Prompting, "ssh prompt"),
    ] {
        state(&mut w, &mut host, &link, s);
        let l = label(&w);
        assert_eq!(l.text, format!("work @ box \u{b7} {words}"));
        assert_eq!(icon(&l), Some((ChromeIcon::Alert, IconColor::Warning)));
    }
    state(
        &mut w,
        &mut host,
        &link,
        ConnectionState::Closed("refused".into()),
    );
    let l = label(&w);
    assert_eq!(l.text, "work @ box \u{b7} disconnected");
    assert_eq!(icon(&l), Some((ChromeIcon::Cross, IconColor::Error)));
    // Ended.
    let (mut w, mut host, link) = attached(StatusPills::Icons);
    link.push(SessionUpdate::Ended { code: Some(0) });
    w.on_wake(&mut host, Instant::now());
    let l = label(&w);
    assert_eq!(l.text, "work @ box \u{b7} ended");
    assert_eq!(icon(&l), Some((ChromeIcon::Cross, IconColor::Error)));
    // Words: the icon and exactly the words of before.
    let (w, _, _) = attached(StatusPills::Words);
    let l = label(&w);
    assert_eq!(l.text, "work @ box \u{b7} connected");
    assert_eq!(icon(&l), Some((ChromeIcon::Check, IconColor::Success)));
}

#[test]
fn a_plain_windows_name_has_no_icon() {
    // Broken, a plain window's name would gain an icon that says nothing.
    for pills in [StatusPills::Icons, StatusPills::Words] {
        let w = local_window(config(pills));
        let l = label(&w);
        assert_eq!(l.text, w.window_name());
        assert_eq!(l.icon, None);
    }
}

#[test]
fn the_sharing_pill_counts_accounts_and_says_when_one_can_type() {
    // Broken, the pill would keep the word "shared" in the icon form,
    // lose "can type", or its tooltip would lose the words its icon
    // stands for.
    let people = Some((ChromeIcon::People, IconColor::Text));
    for pills in [StatusPills::Icons, StatusPills::Words] {
        let icons = pills == StatusPills::Icons;
        let (mut w, mut host, link) = attached(pills);
        link.push(SessionUpdate::Roster(vec![
            me(),
            account(2, "dana", Role::ReadOnly),
        ]));
        w.on_wake(&mut host, Instant::now());
        let p = w.chrome_model().status[1].clone();
        assert_eq!(p.text, if icons { "1" } else { "shared" });
        assert_eq!(icon(&p), people);
        assert_eq!(p.tone, Tone::Accent);
        assert_eq!(
            w.status_tooltip(1).as_deref(),
            Some("Shared with 1 other account.\ndana \u{b7} watching")
        );
        link.push(SessionUpdate::Roster(vec![
            me(),
            account(2, "dana", Role::ReadOnly),
            account(3, "sam", Role::ReadWrite),
        ]));
        w.on_wake(&mut host, Instant::now());
        let p = w.chrome_model().status[1].clone();
        assert_eq!(
            p.text,
            if icons {
                "2 \u{b7} can type"
            } else {
                "shared \u{b7} can type"
            }
        );
        assert_eq!(p.tone, Tone::Warning);
        assert!(
            w.status_tooltip(1)
                .unwrap()
                .starts_with("Shared with 2 other accounts. At least one of them can type.\n")
        );
    }
    // A guest's own pill keeps its words behind the two people.
    let link = FakeLink::default();
    link.with(|s| {
        s.guest_of = Some("dana".into());
        s.no_admin = true;
    });
    let (mut w, mut host) = window_with(config(StatusPills::Icons), &link);
    let (l, _, _) = split_layout();
    link.push(layout_update(l, 1));
    w.on_wake(&mut host, Instant::now());
    let p = w.chrome_model().status[1].clone();
    assert_eq!(p.text, "dana's session \u{b7} can type");
    assert_eq!(icon(&p), people);
}

#[test]
fn the_programs_mark_is_a_plug_and_a_number() {
    // Broken, the mark would keep its long words in the icon form, or
    // lose "can type" and its warning when a program can type.
    let (mut w, mut host, link) = attached(StatusPills::Icons);
    link.push(SessionUpdate::Controls(vec![program(
        5,
        Rights::READ_SCREEN,
    )]));
    w.on_wake(&mut host, Instant::now());
    let m = w.chrome_model().status[1].clone();
    assert_eq!(m.text, "1");
    assert_eq!(icon(&m), Some((ChromeIcon::Plug, IconColor::Text)));
    assert_eq!(m.tone, Tone::Accent);
    assert!(w.shows_controls_mark());
    assert_eq!(
        w.status_tooltip(1).unwrap().lines().next(),
        Some("Read by 1 program.")
    );
    link.push(SessionUpdate::Controls(vec![
        program(5, Rights::READ_SCREEN),
        program(6, Rights::WRITE),
    ]));
    w.on_wake(&mut host, Instant::now());
    let m = w.chrome_model().status[1].clone();
    assert_eq!(m.text, "2 \u{b7} can type");
    assert_eq!(m.tone, Tone::Warning);
}

fn segment(item: &str, text: &str, icon: Option<StatusIcon>, short: Option<&str>) -> StatusSegment {
    StatusSegment {
        plugin: "dev.example.p".into(),
        item: item.into(),
        window: None,
        text: text.into(),
        tooltip: None,
        action: None,
        tone: Tone::Normal,
        right: true,
        priority: 0,
        icon,
        short: short.map(str::to_owned),
    }
}

#[test]
fn a_plugins_item_shows_its_icon_and_short_text() {
    // Broken, an item that named an icon would still show its long text
    // in the icon form (or lose it in the words form), its words would be
    // nowhere, or an item without an icon would change.
    for pills in [StatusPills::Icons, StatusPills::Words] {
        let icons = pills == StatusPills::Icons;
        let mut w = local_window(config(pills));
        let mut host = TestHost::default();
        let mut tipped = segment("t", "Audit log on", Some(StatusIcon::Shield), None);
        tipped.tooltip = Some("Recording every command".into());
        w.set_plugin_status(
            &mut host,
            &[
                segment("a", "Audit log on", Some(StatusIcon::Shield), Some("on")),
                segment("b", "3 agents running", Some(StatusIcon::Robot), None),
                segment("c", "main", None, Some("ignored")),
                tipped,
            ],
            &[],
            Instant::now(),
        );
        let status = w.chrome_model().status;
        let find = |item: &str| {
            let i = status
                .iter()
                .position(|s| {
                    matches!(&s.key, Some(crate::calm::PillKey::Plugin { item: it, .. }) if it == item)
                })
                .unwrap();
            (i, status[i].clone())
        };
        let (ia, a) = find("a");
        let (ib, b) = find("b");
        let (_, c) = find("c");
        let (it, _) = find("t");
        assert_eq!(a.text, if icons { "on" } else { "Audit log on" });
        assert_eq!(a.icon, Some(PillIcon::plain(ChromeIcon::Shield)));
        assert_eq!(b.text, if icons { "" } else { "3 agents running" });
        assert_eq!(
            b.icon.and_then(|i| i.over),
            Some((ChromeIcon::RobotEyes, IconColor::Accent))
        );
        assert_eq!((c.text.as_str(), c.icon), ("main", None));
        // The words that left are in the tooltip; a plugin's own tooltip
        // stays its own.
        let whole = |t: &str| icons.then(|| t.to_owned());
        assert_eq!(w.status_tooltip(ia), whole("Audit log on"));
        assert_eq!(w.status_tooltip(ib), whole("3 agents running"));
        assert_eq!(
            w.status_tooltip(it).as_deref(),
            Some("Recording every command")
        );
    }
}

#[test]
fn the_setting_changes_the_pills_at_once() {
    // Broken, a pill would keep the form it had before the setting
    // changed, or keep the room of its long words after the change.
    let (mut w, mut host, link) = attached(StatusPills::Words);
    link.push(SessionUpdate::Controls(vec![program(
        5,
        Rights::READ_SCREEN,
    )]));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.chrome_model().status[1].text, "read by a program");
    // What the mark's content needs and the room it keeps (the layout of
    // this small window has no room to show the words at all).
    let room = |w: &TerminalWindow| {
        let s = w.chrome_model().status[1].clone();
        let scale = w.renderer.geometry().surface.scale.0;
        let needs = pill_width(&s, scale, &|t| w.renderer.chrome_text_width(t));
        (needs, s.min_width)
    };
    let (words, _) = room(&w);
    w.config.tabs.status_pills = StatusPills::Icons;
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.chrome_model().status[1].text, "1");
    let (icons, kept) = room(&w);
    assert!(icons < words, "{icons} {words}");
    assert!(kept <= icons, "kept {kept} for a pill that needs {icons}");
}

#[test]
fn a_pills_room_shrinks_three_seconds_after_its_content() {
    // Broken, the label would move each time the state's words got
    // shorter (and back), or never give its room back, or give it back
    // with no wake to draw it.
    let (mut w, mut host, link) = attached(StatusPills::Icons);
    let t0 = Instant::now();
    let tabs = |w: &TerminalWindow| w.strip_layout().tabs.clone();
    let before = tabs(&w);
    // Reconnecting: words beside the icon; the label grows at once.
    link.with(|x| {
        x.info = Some(info(
            Role::ReadWrite,
            ViewMode::Follow,
            ConnectionState::Reconnecting {
                next_attempt_ms: 2_000,
                unacked_input: 0,
            },
        ))
    });
    w.on_wake(&mut host, t0);
    let wide = w.strip_layout().status[0].1;
    // Connected again: the words go, the room stays.
    link.with(|x| x.info = None);
    host.wakes.clear();
    w.on_wake(&mut host, t0 + Duration::from_millis(100));
    assert_eq!(label(&w).text, "work @ box");
    assert_eq!(w.strip_layout().status[0].1, wide);
    let at = t0 + Duration::from_millis(100) + crate::calm::SLOT_SHRINK;
    assert!(host.wakes.contains(&at), "{:?}", host.wakes);
    w.on_wake(&mut host, at - Duration::from_millis(1));
    assert_eq!(w.strip_layout().status[0].1, wide);
    w.on_wake(&mut host, at);
    assert!(w.strip_layout().status[0].1[2] < wide[2]);
    assert_eq!(tabs(&w), before);
}
