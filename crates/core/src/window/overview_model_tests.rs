//! The overview's model: rows, filter, keys, targets and previews.

use super::*;
use crabitty_session_proto::intent::SizePolicy;

const NOW: u64 = 10 * 86_400_000;

fn pane(id: u64, title: &str, cwd: Option<&str>) -> LocalPane {
    LocalPane {
        id: PaneId(id),
        title: title.into(),
        program: "zsh".into(),
        cwd: cwd.map(str::to_owned),
        cols: 80,
        rows: 24,
        exited: false,
    }
}

fn tab(id: u64, title: &str, panes: Vec<LocalPane>) -> LocalTab {
    LocalTab {
        id: TabId(id),
        title: title.into(),
        focused: panes.first().map(|p| p.id),
        panes,
    }
}

fn window(id: u64, name: &str, tabs: Vec<LocalTab>, parked: Vec<LocalPane>) -> LocalWindow {
    LocalWindow {
        id: WindowId(id),
        name: name.into(),
        session: None,
        active_tab: tabs.first().map(|t| t.id),
        tabs,
        parked,
    }
}

/// One plain window: "build" (vim notes, cargo) and "logs" (tail), and a
/// parked pane "server".
fn here() -> Vec<LocalWindow> {
    vec![window(
        1,
        "main",
        vec![
            tab(
                10,
                "build",
                vec![
                    pane(100, "vim notes", Some("/home/me/src")),
                    pane(101, "cargo", Some("/home/me")),
                ],
            ),
            tab(11, "logs", vec![pane(102, "tail", None)]),
        ],
        vec![pane(103, "server", Some("/srv"))],
    )]
}

fn info(id: u64, name: &str, last: Option<u64>) -> SessionInfo {
    SessionInfo {
        id: SessionId(id),
        name: name.into(),
        tabs: 1,
        panes: 2,
        cols: 120,
        rows: 40,
        policy: SizePolicy::Smallest,
        clients: 0,
        created_ms: 0,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: last,
        running: false,
    }
}

fn tpane(id: u64, title: &str, focused: bool) -> TreePane {
    TreePane {
        pane: WirePane(id),
        title: title.into(),
        cwd: Some("/home/me/work".into()),
        program: "bash".into(),
        cols: 120,
        rows: 40,
        focused,
        running: Some(false),
        exited: false,
        command_since_ms: None,
    }
}

/// A daemon session with one tab of two panes and one parked pane.
fn tsession(id: u64, name: &str, last: Option<u64>) -> TreeSession {
    TreeSession {
        info: info(id, name, last),
        tabs: vec![TreeTab {
            tab: WireTab(id * 10),
            name: None,
            active: true,
            panes: vec![
                tpane(id * 100, "editor", true),
                tpane(id * 100 + 1, "shell", false),
            ],
        }],
        parked: vec![tpane(id * 100 + 2, "job", false)],
    }
}

fn tree(sessions: Vec<TreeSession>) -> Result<OverviewTree, String> {
    Ok(OverviewTree::Tree {
        sessions,
        truncated: false,
    })
}

/// The overview as it was before `[overview] expand` (sessions closed):
/// the tests of keys and targets that open rows by hand.
fn model() -> Overview {
    let mut o = Overview::new(Some("/home/me".into()), true, Some(WindowId(1)));
    o.configure(OverviewExpand::None, OverviewEnter::Window);
    let _ = o.start();
    let _ = o.local_changed(here(), NOW);
    o
}

/// The overview as it opens by default (`expand = "all"`).
fn model_all() -> Overview {
    let mut o = Overview::new(Some("/home/me".into()), true, Some(WindowId(1)));
    let _ = o.start();
    let _ = o.local_changed(here(), NOW);
    o
}

fn titles(o: &Overview) -> Vec<String> {
    o.rows()
        .iter()
        .map(|r| format!("{}{}", "  ".repeat(r.depth.into()), r.title))
        .collect()
}

fn select(o: &mut Overview, id: &str) -> Vec<OverviewEffect> {
    let i = o
        .rows()
        .iter()
        .position(|r| r.id.0 == id)
        .unwrap_or_else(|| panic!("no row {id}: {:?}", titles(o)));
    o.select_row(i)
}

fn sel(o: &Overview) -> String {
    o.selected().map(|n| n.0.clone()).unwrap_or_default()
}

fn row<'a>(o: &'a Overview, id: &str) -> Option<&'a Row> {
    o.rows().iter().find(|r| r.id.0 == id)
}

fn go(e: &[OverviewEffect]) -> Option<Target> {
    e.iter().find_map(|e| match e {
        OverviewEffect::Go(t) => Some(t.clone()),
        _ => None,
    })
}

fn typed(o: &mut Overview, s: &str) {
    for c in s.chars() {
        let _ = o.key(OverviewKey::Char(c));
    }
}

#[test]
fn filter_keeps_ancestors_of_matches() {
    let mut o = model();
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW))]),
        NOW,
    );
    // The person collapses the window first.
    let _ = select(&mut o, "w1");
    let _ = o.key(OverviewKey::Left);
    assert!(row(&o, "w1/p100").is_none());
    typed(&mut o, "vimnot");
    assert_eq!(
        titles(&o),
        ["Windows here", "  main", "    build", "      vim notes"],
        "only the match and its ancestors"
    );
    // Ancestors are shown expanded and marked as context only.
    for id in ["here", "w1", "w1/t10"] {
        let r = row(&o, id).unwrap();
        assert!(r.expanded && !r.matched, "{id}: {r:?}");
    }
    assert!(row(&o, "w1/p100").unwrap().matched);
    assert_eq!(sel(&o), "w1/p100", "the first match is selected");
    // A daemon's pane matches through its detail too.
    let _ = o.key(OverviewKey::Esc);
    typed(&mut o, "work");
    assert!(row(&o, "d:local/s1").is_some_and(|r| r.matched));
    // Clearing the filter shows the person's own set again: the window is
    // collapsed.
    let _ = o.key(OverviewKey::Esc);
    assert!(o.filter().is_empty());
    assert!(!row(&o, "w1").unwrap().expanded);
    assert!(row(&o, "w1/p100").is_none());
    // A filter that matches nothing shows nothing.
    typed(&mut o, "qqqqqq");
    assert!(o.rows().is_empty());
}

#[test]
fn collapse_expand_keep_a_sensible_selection() {
    let mut o = model();
    let _ = select(&mut o, "w1/p101");
    // Left on a leaf goes to its parent; Left again collapses it.
    let _ = o.key(OverviewKey::Left);
    assert_eq!(sel(&o), "w1/t10");
    let _ = o.key(OverviewKey::Left);
    assert_eq!(sel(&o), "w1/t10");
    assert!(!row(&o, "w1/t10").unwrap().expanded);
    assert!(row(&o, "w1/p100").is_none());
    // Down skips the hidden panes.
    let _ = o.key(OverviewKey::Down);
    assert_eq!(sel(&o), "w1/t11");
    let _ = o.key(OverviewKey::Up);
    // Right expands, and on an expanded node goes to its first child.
    let _ = o.key(OverviewKey::Right);
    assert_eq!(sel(&o), "w1/t10");
    assert!(row(&o, "w1/t10").unwrap().expanded);
    let _ = o.key(OverviewKey::Tab);
    assert_eq!(sel(&o), "w1/p100");
    // Collapsing the group above the selection selects that group.
    let _ = select(&mut o, "here");
    let _ = o.key(OverviewKey::Left);
    assert_eq!(sel(&o), "here");
    assert_eq!(o.rows()[0].id.0, "here");
    assert!(row(&o, "w1").is_none());
    // Home, End and the page keys stay within the rows.
    let _ = o.key(OverviewKey::End);
    assert_eq!(o.selected_index(), Some(o.rows().len() - 1));
    let _ = o.key(OverviewKey::PageDown);
    assert_eq!(o.selected_index(), Some(o.rows().len() - 1));
    let _ = o.key(OverviewKey::Home);
    assert_eq!(o.selected_index(), Some(0));
    let _ = o.key(OverviewKey::PageUp);
    assert_eq!(o.selected_index(), Some(0));
    // Left on a top-level row that is collapsed does nothing.
    assert!(o.key(OverviewKey::Left).is_empty());
}

#[test]
fn a_refresh_keeps_selection_and_expanded_rows() {
    let mut o = model();
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![
            tsession(1, "work", Some(NOW)),
            tsession(2, "play", Some(NOW - 1)),
        ]),
        NOW,
    );
    // Sessions are collapsed until expanded.
    assert!(row(&o, "d:local/s1/p100").is_none());
    let _ = select(&mut o, "d:local/s1");
    let _ = o.key(OverviewKey::Right);
    let _ = select(&mut o, "d:local/s1/p101");
    let refreshed = o.key(OverviewKey::Refresh);
    assert!(refreshed.contains(&OverviewEffect::AskTree(OverviewTarget::Local)));
    // The answer changes titles and order: the selection and what was
    // expanded stay.
    let mut s1 = tsession(1, "work", Some(NOW - 5));
    s1.tabs[0].panes[1].title = "shell, renamed".into();
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(2, "play", Some(NOW)), s1]),
        NOW,
    );
    assert_eq!(sel(&o), "d:local/s1/p101");
    assert_eq!(row(&o, "d:local/s1/p101").unwrap().title, "shell, renamed");
    assert!(row(&o, "d:local/s1").unwrap().expanded);
    assert!(!row(&o, "d:local/s2").unwrap().expanded);
    // A pane that is gone gives the selection to the row at its place.
    let at = o.selected_index().unwrap();
    let mut s1 = tsession(1, "work", Some(NOW - 5));
    s1.tabs[0].panes.remove(1);
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(2, "play", Some(NOW)), s1]),
        NOW,
    );
    assert_eq!(o.selected_index(), Some(at));
    // The local windows refresh the same way.
    let _ = select(&mut o, "w1/p102");
    let _ = o.local_changed(here(), NOW);
    assert_eq!(sel(&o), "w1/p102");
}

#[test]
fn enter_targets_per_row_kind() {
    let mut o = model();
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW))]),
        NOW,
    );
    let _ = select(&mut o, "d:local/s1");
    let _ = o.key(OverviewKey::Right);
    let cases = [
        (
            "w1/p101",
            Target::FocusLocal {
                window: WindowId(1),
                tab: TabId(10),
                pane: PaneId(101),
            },
        ),
        (
            "w1/t11",
            Target::FocusLocal {
                window: WindowId(1),
                tab: TabId(11),
                pane: PaneId(102),
            },
        ),
        (
            "w1",
            Target::FocusLocal {
                window: WindowId(1),
                tab: TabId(10),
                pane: PaneId(100),
            },
        ),
        (
            "w1/p103",
            Target::RestoreParkedLocal {
                window: WindowId(1),
                pane: PaneId(103),
            },
        ),
        (
            "d:local/s1",
            Target::OpenSession {
                daemon: OverviewTarget::Local,
                session: "work".into(),
                focus: None,
                note: None,
            },
        ),
        (
            "d:local/s1/p101",
            Target::OpenSession {
                daemon: OverviewTarget::Local,
                session: "work".into(),
                focus: Some(SessionFocus::Pane {
                    tab: WireTab(10),
                    pane: WirePane(101),
                }),
                note: None,
            },
        ),
        (
            "d:local/s1/t10",
            Target::OpenSession {
                daemon: OverviewTarget::Local,
                session: "work".into(),
                focus: Some(SessionFocus::Pane {
                    tab: WireTab(10),
                    pane: WirePane(100),
                }),
                note: None,
            },
        ),
        (
            "d:local/s1/p102",
            Target::OpenSession {
                daemon: OverviewTarget::Local,
                session: "work".into(),
                focus: Some(SessionFocus::Parked(WirePane(102))),
                note: None,
            },
        ),
    ];
    for (id, want) in cases {
        let _ = select(&mut o, id);
        let e = o.key(OverviewKey::Enter);
        assert_eq!(go(&e), Some(want), "{id}");
        assert_eq!(e.last(), Some(&OverviewEffect::Close), "{id}");
    }
    // The same session open in a window here: that window.
    let mut w = here();
    w.push(LocalWindow {
        session: Some(SessionKey {
            daemon: OverviewTarget::Local,
            name: "work".into(),
            read_only: false,
        }),
        ..window(
            2,
            "work",
            vec![tab(20, "editor", vec![pane(200, "", None)])],
            vec![],
        )
    });
    let _ = o.local_changed(w, NOW);
    let _ = select(&mut o, "d:local/s1/p102");
    assert_eq!(
        go(&o.key(OverviewKey::Enter)),
        Some(Target::FocusSessionWindow {
            window: WindowId(2),
            focus: Some(SessionFocus::Parked(WirePane(102))),
        })
    );
    let _ = select(&mut o, "d:local/s1");
    assert_eq!(
        go(&o.key(OverviewKey::Enter)),
        Some(Target::FocusSessionWindow {
            window: WindowId(2),
            focus: None,
        })
    );
    // Prompt rows open their prompt; a group toggles; a notice does
    // nothing.
    let _ = select(&mut o, "prompt:host");
    assert_eq!(
        o.key(OverviewKey::Enter),
        [OverviewEffect::Prompt(PromptKind::AnotherHost)]
    );
    let _ = select(&mut o, "prompt:account");
    assert_eq!(
        o.key(OverviewKey::Enter),
        [OverviewEffect::Prompt(PromptKind::AnotherAccount)]
    );
    let _ = select(&mut o, "w1/parked");
    let e = o.key(OverviewKey::Enter);
    assert!(go(&e).is_none());
    assert!(!row(&o, "w1/parked").unwrap().expanded);
    let _ = o.tree_arrived(&OverviewTarget::Local, Err("It failed.".into()), NOW);
    let _ = select(&mut o, "d:local/notice0");
    assert!(o.key(OverviewKey::Enter).is_empty());
    // Without accounts there is no account row.
    let o = Overview::new(None, false, None);
    assert!(row(&o, "prompt:account").is_none());
    assert!(row(&o, "prompt:host").is_some());
}

#[test]
fn sessions_open_here_are_merged() {
    let mut o = model();
    let mut w = here();
    let attached = |id, name: &str, daemon, read_only| LocalWindow {
        session: Some(SessionKey {
            daemon,
            name: name.into(),
            read_only,
        }),
        ..window(
            id,
            name,
            vec![tab(id * 10, "t", vec![pane(id * 100, "x", None)])],
            vec![],
        )
    };
    w.push(attached(2, "work", OverviewTarget::Local, true));
    w.push(attached(3, "far", OverviewTarget::Ssh("box".into()), false));
    let _ = o.local_changed(w, NOW);
    // Before the daemon answers, the session window is listed here.
    assert!(row(&o, "w2").is_some());
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![
            tsession(1, "work", Some(NOW - 3_600_000)),
            tsession(4, "fresh", Some(NOW)),
        ]),
        NOW,
    );
    // Listed once: under its daemon, marked open here, first in order. The
    // mark is a badge the person sees, not only a field.
    assert!(row(&o, "w2").is_none());
    let rows = titles(&o);
    let at = |t: &str| rows.iter().position(|r| r.trim() == t).unwrap();
    assert!(at("work") < at("fresh"), "{rows:?}");
    let s = row(&o, "d:local/s1").unwrap();
    assert!(matches!(
        s.kind,
        NodeKind::Session {
            open_here: Some(WindowId(2)),
            ..
        }
    ));
    assert!(s.badges.contains(&Badge::ReadOnly));
    assert!(s.badges.contains(&Badge::OtherWindow), "{:?}", s.badges);
    assert!(!s.badges.contains(&Badge::Detached), "{:?}", s.badges);
    assert_eq!(Badge::OtherWindow.text(), "another window");
    assert!(
        s.detail.contains("idle for 1 hour") && s.detail.contains("detached"),
        "{}",
        s.detail
    );
    // A host that has not been asked: its window stays here, and the host
    // is listed (collapsed).
    assert!(row(&o, "w3").is_some());
    assert!(row(&o, "d:ssh:box").is_some_and(|r| !r.expanded));
    let _ = o.tree_arrived(
        &OverviewTarget::Ssh("box".into()),
        tree(vec![tsession(9, "far", None)]),
        NOW,
    );
    assert!(row(&o, "w3").is_none());
}

#[test]
fn a_flat_answer_lists_sessions_without_previews() {
    let mut o = model();
    let e = o.tree_arrived(
        &OverviewTarget::Local,
        Ok(OverviewTree::Flat(vec![
            info(1, "work", None),
            info(2, "old", None),
        ])),
        NOW,
    );
    assert!(e.contains(&OverviewEffect::Redraw));
    let notice = row(&o, "d:local/notice0").unwrap();
    assert_eq!(notice.title, NO_PREVIEW_OLDER);
    let s = row(&o, "d:local/s1").unwrap();
    assert!(!s.expandable, "a leaf");
    let e = select(&mut o, "d:local/s1");
    assert!(
        !e.iter().any(|e| matches!(e, OverviewEffect::AskPreview(_))),
        "{e:?}"
    );
    let p = o.preview().unwrap();
    assert_eq!(p.source, None);
    assert_eq!(p.error.as_deref(), Some(NO_PREVIEW_OLDER));
    // Enter still opens it.
    assert_eq!(
        go(&o.key(OverviewKey::Enter)),
        Some(Target::OpenSession {
            daemon: OverviewTarget::Local,
            session: "work".into(),
            focus: None,
            note: None,
        })
    );
}

#[test]
fn a_host_is_connected_only_when_expanded() {
    let mut o = Overview::new(None, true, None);
    let e = o.start();
    assert_eq!(
        e[..2],
        [
            OverviewEffect::Connect(OverviewTarget::Local),
            OverviewEffect::AskTree(OverviewTarget::Local)
        ]
    );
    let paired = OverviewTarget::Paired {
        sel: "ab".repeat(16),
        via: None,
        name: "buildbox".into(),
    };
    let ssh = OverviewTarget::Ssh("box".into());
    let account = OverviewTarget::Account("dana".into());
    let e = o.add_daemons(&[account.clone(), paired.clone(), ssh.clone()]);
    let mut w = vec![LocalWindow {
        session: Some(SessionKey {
            daemon: OverviewTarget::Ssh("far".into()),
            name: "x".into(),
            read_only: false,
        }),
        ..window(1, "x", vec![], vec![])
    }];
    w[0].active_tab = None;
    let mut e2 = o.local_changed(w, NOW);
    e2.extend(e);
    assert!(
        !e2.iter()
            .any(|e| matches!(e, OverviewEffect::Connect(_) | OverviewEffect::AskTree(_))),
        "{e2:?}"
    );
    assert_eq!(o.connected(), [OverviewTarget::Local]);
    // In order: the local daemon, hosts, paired daemons, accounts.
    let daemons: Vec<String> = o
        .rows()
        .iter()
        .filter(|r| matches!(r.kind, NodeKind::Daemon { .. }))
        .map(|r| r.id.0.clone())
        .collect();
    assert_eq!(
        daemons,
        [
            "d:local".to_owned(),
            "d:ssh:box".into(),
            "d:ssh:far".into(),
            format!("d:paired:{}:None", "ab".repeat(16)),
            "d:account:dana".into()
        ]
    );
    // Refresh asks only the connected one.
    let e = o.key(OverviewKey::Refresh);
    assert!(e.contains(&OverviewEffect::AskTree(OverviewTarget::Local)));
    assert!(!e.contains(&OverviewEffect::AskTree(ssh.clone())));
    // Expanding a host connects it, once.
    let _ = select(&mut o, "d:ssh:box");
    let e = o.key(OverviewKey::Right);
    assert_eq!(
        e[..2],
        [
            OverviewEffect::Connect(ssh.clone()),
            OverviewEffect::AskTree(ssh.clone())
        ]
    );
    assert_eq!(
        row(&o, "d:ssh:box/notice0").map(|r| r.title.as_str()),
        Some(CONNECTING)
    );
    let _ = o.key(OverviewKey::Left);
    let e = o.key(OverviewKey::Right);
    assert!(!e.iter().any(|e| matches!(e, OverviewEffect::Connect(_))));
    // Enter on a host connects it too; a host named in a prompt is
    // connected, expanded and selected.
    let _ = select(&mut o, "d:account:dana");
    let e = o.key(OverviewKey::Enter);
    assert!(e.contains(&OverviewEffect::Connect(account)));
    let typed = OverviewTarget::Ssh("new".into());
    let e = o.add_and_open(typed.clone());
    assert!(e.contains(&OverviewEffect::Connect(typed)));
    assert_eq!(sel(&o), "d:ssh:new");
    assert!(row(&o, "d:ssh:new").unwrap().expanded);
    assert!(!o.connected().contains(&paired));
    // A failure is its sentence under the host.
    let _ = o.tree_arrived(
        &ssh,
        Err("Cannot list sessions: ssh: connect refused.".into()),
        NOW,
    );
    assert_eq!(
        row(&o, "d:ssh:box/notice0").unwrap().title,
        "Cannot list sessions: ssh: connect refused."
    );
}

#[test]
fn a_late_preview_of_another_pane_is_dropped() {
    let mut o = model();
    let a = PaneSource::Local {
        window: WindowId(1),
        pane: PaneId(100),
    };
    let b = PaneSource::Local {
        window: WindowId(1),
        pane: PaneId(101),
    };
    // The opening window's focused pane is selected first.
    assert_eq!(sel(&o), "w1/p100");
    let e = select(&mut o, "w1/p101");
    assert!(e.contains(&OverviewEffect::AskPreview(b.clone())));
    assert!(!o.preview_arrived(&a, Ok(PreviewOk { cols: 1, rows: 1 })));
    assert_eq!(o.preview().unwrap().source, Some(b.clone()));
    assert!(!o.preview().unwrap().ready);
    assert!(o.preview_arrived(&b, Ok(PreviewOk { cols: 90, rows: 30 })));
    let p = o.preview().unwrap();
    assert!(p.ready);
    assert_eq!(p.header, "cargo \u{b7} ~ \u{b7} zsh \u{b7} 90\u{d7}30");
    // A tab previews its focused pane; that pane's own row keeps the
    // preview (no new request).
    let e = select(&mut o, "w1/t10");
    assert!(e.contains(&OverviewEffect::AskPreview(a.clone())));
    let e = select(&mut o, "w1/p100");
    assert!(!e.iter().any(|e| matches!(e, OverviewEffect::AskPreview(_))));
    // A failure is its sentence.
    assert!(o.preview_arrived(&a, Err("No preview: it went away.".into())));
    assert_eq!(
        o.preview().unwrap().error.as_deref(),
        Some("No preview: it went away.")
    );
    // A remote pane's header has the session's idle time and clients.
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW - 120_000))]),
        NOW,
    );
    let _ = select(&mut o, "d:local/s1");
    let _ = o.key(OverviewKey::Right);
    let _ = select(&mut o, "d:local/s1/p101");
    let r = PaneSource::Remote {
        daemon: OverviewTarget::Local,
        session: SessionId(1),
        pane: WirePane(101),
    };
    assert!(o.preview_arrived(
        &r,
        Ok(PreviewOk {
            cols: 120,
            rows: 40
        })
    ));
    assert_eq!(
        o.preview().unwrap().header,
        "shell \u{b7} ~/work \u{b7} bash \u{b7} 120\u{d7}40 \u{b7} idle for 2 minutes \u{b7} detached"
    );
}

#[test]
fn row_text_is_cleaned_and_bounded() {
    let mut o = Overview::new(Some("/home/me".into()), true, None);
    let mut w = here();
    w[0].tabs[0].panes[0].title = format!("\x1b[31mred\u{202e} {}", "x".repeat(500));
    w[0].tabs[0].panes[1].title = String::new();
    w[0].tabs[0].panes[1].program = String::new();
    w[0].tabs[1].title = "\u{7}".into();
    w[0].tabs[0].panes[0].cwd = Some(format!("/home/me/{}", "d/".repeat(300)));
    let _ = o.local_changed(w, NOW);
    let r = row(&o, "w1/p100").unwrap();
    assert!(r.title.starts_with("[31mred x"), "{:?}", r.title);
    assert!(!r.title.chars().any(|c| c.is_control() || c == '\u{202e}'));
    assert_eq!(r.title.chars().count(), TITLE_CHARS);
    assert!(r.detail.starts_with("~/d/d/"), "{}", r.detail);
    assert!(r.detail.chars().count() < FOLDER_CHARS + 20);
    // Nothing to show: "Pane n" and "Tab n".
    assert_eq!(row(&o, "w1/p101").unwrap().title, "Pane 2");
    assert_eq!(row(&o, "w1/t11").unwrap().title, "Tab 2");
    // A host's folders are not shortened with this machine's home, and
    // what came over the wire is cleaned as well.
    let ssh = OverviewTarget::Ssh("box".into());
    let _ = o.add_and_open(ssh.clone());
    let mut s = tsession(1, "s\u{1b}]0;x\u{7}", None);
    s.tabs[0].panes[0].cwd = Some("/home/me/w\u{200f}ork".into());
    s.tabs[0].name = Some("named\ttab".into());
    let _ = o.tree_arrived(&ssh, tree(vec![s]), NOW);
    let srow = row(&o, "d:ssh:box/s1").unwrap();
    assert_eq!(srow.title, "s]0;x");
    let _ = select(&mut o, "d:ssh:box/s1");
    let _ = o.key(OverviewKey::Right);
    assert_eq!(row(&o, "d:ssh:box/s1/t10").unwrap().title, "named tab");
    assert!(
        row(&o, "d:ssh:box/s1/p100")
            .unwrap()
            .detail
            .starts_with("/home/me/work \u{b7} bash")
    );
    // A failure sentence is cut too.
    let _ = o.tree_arrived(&ssh, Err("e".repeat(1000)), NOW);
    assert_eq!(
        row(&o, "d:ssh:box/notice0").unwrap().title.chars().count(),
        SENTENCE_CHARS
    );
    // The filter has a length limit and takes no control characters.
    typed(&mut o, &"a".repeat(100));
    assert_eq!(o.filter().chars().count(), FILTER_CHARS);
    let _ = o.key(OverviewKey::Esc);
    assert!(o.key(OverviewKey::Char('\u{1b}')).is_empty());
    assert!(o.filter().is_empty());
}

#[test]
fn a_truncated_tree_says_so() {
    let mut o = model();
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        Ok(OverviewTree::Tree {
            sessions: vec![tsession(1, "work", None)],
            truncated: true,
        }),
        NOW,
    );
    assert_eq!(row(&o, "d:local/notice0").unwrap().title, TRUNCATED);
    assert!(row(&o, "d:local/s1").is_some());
    // An empty answer says there are no sessions.
    let _ = o.tree_arrived(&OverviewTarget::Local, tree(vec![]), NOW);
    assert_eq!(row(&o, "d:local/notice0").unwrap().title, NO_SESSIONS);
    // Past the node budget the rest is left out with the same notice.
    let many: Vec<TreeSession> = (1..=(MAX_NODES as u64 / 6 + 10))
        .map(|i| tsession(i, &format!("s{i}"), None))
        .collect();
    let _ = o.tree_arrived(&OverviewTarget::Local, tree(many), NOW);
    assert_eq!(row(&o, "d:local/notice0").unwrap().title, TRUNCATED);
}

#[test]
fn esc_clears_the_filter_then_closes() {
    let mut o = model();
    typed(&mut o, "logs");
    assert_eq!(o.filter(), "logs");
    let e = o.key(OverviewKey::Esc);
    assert!(!e.contains(&OverviewEffect::Close));
    assert!(o.filter().is_empty());
    assert_eq!(o.key(OverviewKey::Esc), [OverviewEffect::Close]);
    // Backspace edits the filter; with nothing to remove it does nothing.
    typed(&mut o, "ab");
    let _ = o.key(OverviewKey::Backspace);
    assert_eq!(o.filter(), "a");
    let _ = o.key(OverviewKey::Backspace);
    assert!(o.key(OverviewKey::Backspace).is_empty());
}

// ------------------------------------------------------------- round 7

use crabitty_session_proto::msg::Role;
use crabitty_session_proto::sharing::RosterWho;

/// This process's tag in these tests.
const ME: [u8; PROCESS_TAG_LEN] = [1; PROCESS_TAG_LEN];
/// Another process of this application.
const OTHER: [u8; PROCESS_TAG_LEN] = [2; PROCESS_TAG_LEN];

fn view(client: u64, kind: ClientKind, process: Option<[u8; PROCESS_TAG_LEN]>) -> ShownView {
    ShownView {
        client: ClientId(client),
        kind,
        who: RosterWho::Owner,
        role: Role::ReadWrite,
        connected: true,
        process,
        window: process.map(|_| client),
        raise: process.is_some(),
    }
}

fn shown(session: u64, views: Vec<ShownView>) -> ShownSession {
    ShownSession {
        session: SessionId(session),
        views,
    }
}

fn effects_bring(e: &[OverviewEffect]) -> Option<BringTarget> {
    e.iter().find_map(|e| match e {
        OverviewEffect::Bring(b) => Some(b.clone()),
        _ => None,
    })
}

#[test]
fn expand_opens_sessions_and_tabs_as_set() {
    // Broken: sessions would open collapsed with "all" (the old look), or
    // "sessions" and "none" would show what "all" shows.
    let mut o = model_all();
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW))]),
        NOW,
    );
    // "all": every session, tab and parked group of this computer open;
    // the panes show without a key.
    assert!(row(&o, "d:local/s1").unwrap().expanded);
    assert!(row(&o, "d:local/s1/t10").unwrap().expanded);
    assert!(row(&o, "d:local/s1/p101").is_some());
    assert!(row(&o, "d:local/s1/p102").is_some(), "the parked pane");
    assert!(row(&o, "w1/p100").is_some());
    // Another host stays closed until opened: opening it asks that host.
    let _ = o.add_daemons(&[OverviewTarget::Ssh("box".into())]);
    assert!(!row(&o, "d:ssh:box").unwrap().expanded);
    assert!(!o.connected().contains(&OverviewTarget::Ssh("box".into())));
    // "sessions": sessions open, their tabs and parked groups closed.
    o.configure(OverviewExpand::Sessions, OverviewEnter::Window);
    assert!(row(&o, "d:local/s1").unwrap().expanded);
    assert!(!row(&o, "d:local/s1/t10").unwrap().expanded);
    assert!(row(&o, "d:local/s1/p101").is_none());
    assert!(!row(&o, "d:local/s1/parked").unwrap().expanded);
    assert!(!row(&o, "w1/t10").unwrap().expanded);
    // "none": sessions closed, as before.
    o.configure(OverviewExpand::None, OverviewEnter::Window);
    assert!(!row(&o, "d:local/s1").unwrap().expanded);
    assert!(row(&o, "d:local/s1/t10").is_none());
    // The person's own choice wins over the setting.
    let _ = select(&mut o, "d:local/s1");
    let _ = o.key(OverviewKey::Right);
    o.configure(OverviewExpand::None, OverviewEnter::Window);
    assert!(row(&o, "d:local/s1").unwrap().expanded);
}

#[test]
fn choices_are_kept_for_the_next_opening_and_bounded() {
    // Broken: a row the person closed would open again at the next
    // opening, or the memory would grow without end.
    let mut o = model_all();
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW))]),
        NOW,
    );
    let _ = select(&mut o, "d:local/s1");
    let _ = o.key(OverviewKey::Left);
    assert!(!row(&o, "d:local/s1").unwrap().expanded);
    let kept = o.memory().clone();
    assert_eq!(kept.get(&NodeId("d:local/s1".into())), Some(false));
    // A new overview given the memory shows the row closed.
    let mut again = Overview::new(Some("/home/me".into()), true, Some(WindowId(1)));
    again.set_memory(kept);
    let _ = again.start();
    let _ = again.local_changed(here(), NOW);
    let _ = again.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW))]),
        NOW,
    );
    assert!(!row(&again, "d:local/s1").unwrap().expanded);
    // At most OPEN_MEMORY_MAX choices; the oldest goes first, a choice
    // made again becomes the newest.
    let mut m = OpenMemory::default();
    m.set(NodeId("first".into()), true);
    for i in 0..OPEN_MEMORY_MAX {
        m.set(NodeId(format!("n{i}")), false);
    }
    assert_eq!(m.len(), OPEN_MEMORY_MAX);
    assert_eq!(m.get(&NodeId("first".into())), None, "the oldest went");
    m.set(NodeId("n0".into()), true);
    m.set(NodeId("new".into()), true);
    assert_eq!(m.get(&NodeId("n0".into())), Some(true), "kept: made again");
    assert_eq!(m.get(&NodeId("n1".into())), None);
    assert_eq!(m.len(), OPEN_MEMORY_MAX);
}

#[test]
fn session_rows_say_where_they_are_shown() {
    // Broken: a session open in this window, in another window, in other
    // clients or nowhere would look the same.
    let mut o = model_all();
    o.set_process(ME);
    let mut w = here();
    w.push(LocalWindow {
        session: Some(SessionKey {
            daemon: OverviewTarget::Local,
            name: "mine".into(),
            read_only: false,
        }),
        ..window(
            1,
            "mine",
            vec![tab(30, "t", vec![pane(300, "x", None)])],
            vec![],
        )
    });
    w[0].id = WindowId(5);
    w.push(LocalWindow {
        session: Some(SessionKey {
            daemon: OverviewTarget::Local,
            name: "next".into(),
            read_only: false,
        }),
        ..window(
            2,
            "next",
            vec![tab(40, "t", vec![pane(400, "x", None)])],
            vec![],
        )
    });
    let _ = o.local_changed(w, NOW);
    let mut busy = info(3, "busy", Some(NOW));
    busy.clients = 3;
    let sessions = vec![
        TreeSession {
            info: info(1, "mine", Some(NOW)),
            ..tsession(1, "mine", Some(NOW))
        },
        tsession(2, "next", Some(NOW)),
        TreeSession {
            info: busy,
            ..tsession(3, "busy", Some(NOW))
        },
        tsession(4, "idle", Some(NOW)),
    ];
    let _ = o.tree_arrived(&OverviewTarget::Local, tree(sessions), NOW);
    let badges = |o: &Overview, id: &str| row(o, id).unwrap().badges.clone();
    // An older daemon (no list of views): this window, another window and
    // the client count as before.
    assert!(badges(&o, "d:local/s1").contains(&Badge::ThisWindow));
    assert!(badges(&o, "d:local/s2").contains(&Badge::OtherWindow));
    assert!(
        !badges(&o, "d:local/s3")
            .iter()
            .any(|b| matches!(b, Badge::Elsewhere { .. }))
    );
    assert!(!badges(&o, "d:local/s3").contains(&Badge::Detached));
    assert!(badges(&o, "d:local/s4").contains(&Badge::Detached));
    // The daemon says who shows them: this process's own views are not
    // counted again; the others are, with their kinds once each.
    let _ = o.shown_arrived(
        &OverviewTarget::Local,
        vec![
            shown(1, vec![view(10, ClientKind::Gui, Some(ME))]),
            shown(
                3,
                vec![
                    view(11, ClientKind::Tui, None),
                    view(12, ClientKind::Mobile, None),
                    view(13, ClientKind::Tui, None),
                ],
            ),
        ],
    );
    let elsewhere = Badge::Elsewhere {
        n: 3,
        kinds: vec![ClientKind::Tui, ClientKind::Mobile],
    };
    assert_eq!(
        badges(&o, "d:local/s1"),
        vec![Badge::ThisWindow],
        "its own view is not another client"
    );
    assert!(badges(&o, "d:local/s3").contains(&elsewhere));
    assert_eq!(
        elsewhere.text(),
        "open in 3 other clients: terminal client, phone"
    );
    assert_eq!(
        Badge::Elsewhere {
            n: 1,
            kinds: vec![ClientKind::Mobile]
        }
        .text(),
        "open in 1 other client: phone"
    );
    assert!(badges(&o, "d:local/s4").contains(&Badge::Detached));
    assert_eq!(Badge::Detached.text(), "detached");
    assert_eq!(Badge::ThisWindow.text(), "this window");
    // A view that is not connected shows nothing.
    let mut gone = view(14, ClientKind::Tui, None);
    gone.connected = false;
    let _ = o.shown_arrived(&OverviewTarget::Local, vec![shown(4, vec![gone])]);
    assert!(badges(&o, "d:local/s4").contains(&Badge::Detached));
}

#[test]
fn enter_raises_another_process_window_or_opens_one_with_a_note() {
    // Broken: Enter would open a second window although another window of
    // the application shows the session, or the new window would not say
    // where else it is open.
    let mut o = model_all();
    o.set_process(ME);
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![
            tsession(1, "work", Some(NOW)),
            tsession(2, "far", Some(NOW)),
        ]),
        NOW,
    );
    let _ = o.shown_arrived(
        &OverviewTarget::Local,
        vec![
            shown(
                1,
                vec![
                    view(20, ClientKind::Gui, Some(OTHER)),
                    view(21, ClientKind::Mobile, None),
                ],
            ),
            shown(
                2,
                vec![
                    view(22, ClientKind::Tui, None),
                    view(23, ClientKind::Mobile, None),
                ],
            ),
        ],
    );
    let note = "Also open in: another window, a phone.";
    let _ = select(&mut o, "d:local/s1/p101");
    let e = o.key(OverviewKey::Enter);
    assert!(
        !e.contains(&OverviewEffect::Close),
        "it waits for the daemon: {e:?}"
    );
    assert_eq!(
        go(&e),
        Some(Target::RaiseElsewhere {
            daemon: OverviewTarget::Local,
            session: SessionId(1),
            client: ClientId(20),
            focus: Some((WireTab(10), WirePane(101))),
            open: Box::new(Target::OpenSession {
                daemon: OverviewTarget::Local,
                session: "work".into(),
                focus: Some(SessionFocus::Pane {
                    tab: WireTab(10),
                    pane: WirePane(101),
                }),
                note: Some(note.into()),
            }),
        })
    );
    // Nothing to raise: a window of its own that says where else.
    let _ = select(&mut o, "d:local/s2");
    assert_eq!(
        go(&o.key(OverviewKey::Enter)),
        Some(Target::OpenSession {
            daemon: OverviewTarget::Local,
            session: "far".into(),
            focus: None,
            note: Some("Also open in: the terminal client on this computer, a phone.".into()),
        })
    );
    // The note for a host names the host, and counts.
    let v = [
        view(1, ClientKind::Tui, None),
        view(2, ClientKind::Tui, None),
    ];
    let refs: Vec<&ShownView> = v.iter().collect();
    assert_eq!(
        also_open_note(&OverviewTarget::Ssh("box".into()), &refs).as_deref(),
        Some("Also open in: 2 terminal clients on box.")
    );
    assert_eq!(also_open_note(&OverviewTarget::Local, &[]), None);
}

#[test]
fn bring_targets_per_row_kind() {
    // Broken: a tab row would bring its focused pane only, a parked pane
    // would not be offered, or a row of a plain window would be sent to a
    // daemon that does not know it.
    let mut o = model_all();
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW))]),
        NOW,
    );
    let cases = [
        ("d:local/s1", MoveWhat::Session(SessionId(1)), "work", false),
        (
            "d:local/s1/t10",
            MoveWhat::Tab {
                session: SessionId(1),
                tab: WireTab(10),
            },
            "editor",
            true,
        ),
        (
            "d:local/s1/p101",
            MoveWhat::Pane {
                session: SessionId(1),
                pane: WirePane(101),
                beside: None,
                axis: None,
            },
            "shell",
            false,
        ),
        (
            "d:local/s1/p102",
            MoveWhat::Pane {
                session: SessionId(1),
                pane: WirePane(102),
                beside: None,
                axis: None,
            },
            "job",
            false,
        ),
    ];
    for (id, what, label, single) in cases {
        let _ = select(&mut o, id);
        let b = effects_bring(&o.key(OverviewKey::Bring)).unwrap_or_else(|| panic!("{id}"));
        assert_eq!(b.what, what, "{id}");
        assert_eq!(b.label, label, "{id}");
        assert_eq!(b.single_tab, single, "{id}");
        assert_eq!(b.session_name, "work");
        assert_eq!(b.daemon, OverviewTarget::Local);
    }
    // A row of this process's windows: the sentence, nothing sent.
    for id in ["w1", "w1/t10", "w1/p100", "w1/p103"] {
        let _ = select(&mut o, id);
        assert_eq!(
            o.key(OverviewKey::Bring),
            [OverviewEffect::Refuse(BRING_NOT_LISTED)],
            "{id}"
        );
    }
    // A group, a daemon, a prompt: nothing.
    for id in ["here", "d:local", "prompt:host"] {
        let _ = select(&mut o, id);
        assert!(o.key(OverviewKey::Bring).is_empty(), "{id}");
    }
}

#[test]
fn space_brings_only_while_the_filter_is_empty() {
    // Broken: a space typed into a filter would bring the row, or Space
    // on an empty filter would type a space.
    let mut o = model_all();
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW))]),
        NOW,
    );
    let _ = select(&mut o, "d:local/s1");
    let e = o.key(OverviewKey::Char(' '));
    assert!(effects_bring(&e).is_some(), "{e:?}");
    assert!(o.filter().is_empty());
    typed(&mut o, "wo");
    let e = o.key(OverviewKey::Char(' '));
    assert!(effects_bring(&e).is_none(), "{e:?}");
    assert_eq!(o.filter(), "wo ");
    // `?` too: the key sheet with an empty filter, a letter otherwise.
    let _ = o.key(OverviewKey::Char('?'));
    assert_eq!(o.filter(), "wo ?");
    assert!(!o.help_open());
    let _ = o.key(OverviewKey::Esc);
    let _ = o.key(OverviewKey::Char('?'));
    assert!(o.help_open());
    // Esc hides the sheet first, then closes.
    assert!(!o.key(OverviewKey::Esc).contains(&OverviewEffect::Close));
    assert!(!o.help_open());
    assert_eq!(o.key(OverviewKey::Esc), [OverviewEffect::Close]);
}

#[test]
fn enter_here_swaps_enter_and_shift_enter() {
    // Broken: `enter = "here"` would leave Enter going to a window, or
    // Enter on a row with nothing to bring would do nothing.
    let mut o = model_all();
    o.configure(OverviewExpand::All, OverviewEnter::Here);
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW))]),
        NOW,
    );
    let _ = select(&mut o, "d:local/s1/t10");
    assert!(effects_bring(&o.key(OverviewKey::Enter)).is_some());
    let e = o.key(OverviewKey::Bring);
    assert!(matches!(go(&e), Some(Target::OpenSession { .. })), "{e:?}");
    // A row of this window has nothing to bring: Enter goes there.
    let _ = select(&mut o, "w1/p101");
    assert!(matches!(
        go(&o.key(OverviewKey::Enter)),
        Some(Target::FocusLocal { .. })
    ));
    // The default: Enter goes, Shift+Enter brings.
    o.configure(OverviewExpand::All, OverviewEnter::Window);
    let _ = select(&mut o, "d:local/s1/t10");
    assert!(go(&o.key(OverviewKey::Enter)).is_some());
    assert!(effects_bring(&o.key(OverviewKey::Bring)).is_some());
}

#[test]
fn delete_and_f2_per_row_kind() {
    // Broken: Delete or F2 would act on the wrong thing (a pane's row
    // renaming the pane, a session's row closing a tab), or on a group.
    let mut o = model_all();
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW))]),
        NOW,
    );
    let _ = select(&mut o, "d:local/s1");
    assert_eq!(
        o.key(OverviewKey::Delete),
        [OverviewEffect::End(RowRef::Session {
            daemon: OverviewTarget::Local,
            id: SessionId(1),
            name: "work".into(),
            open_here: None,
            programs: Some(0),
            running: false,
            dormant: false,
            tmux: false,
        })]
    );
    let tab = RowRef::SessionTab {
        daemon: OverviewTarget::Local,
        session: SessionId(1),
        name: "work".into(),
        tab: WireTab(10),
        pane: Some(WirePane(100)),
        open_here: None,
    };
    let _ = select(&mut o, "d:local/s1/t10");
    assert_eq!(
        o.key(OverviewKey::Delete),
        [OverviewEffect::End(tab.clone())]
    );
    assert_eq!(o.key(OverviewKey::Rename), [OverviewEffect::Rename(tab)]);
    // A pane's row: Delete closes the pane, F2 renames its tab.
    let _ = select(&mut o, "d:local/s1/p101");
    assert!(matches!(
        &o.key(OverviewKey::Delete)[..],
        [OverviewEffect::End(RowRef::SessionPane {
            pane: WirePane(101),
            tab: Some(_),
            ..
        })]
    ));
    assert!(matches!(
        &o.key(OverviewKey::Rename)[..],
        [OverviewEffect::Rename(RowRef::SessionTab {
            tab: WireTab(10),
            pane: Some(WirePane(101)),
            ..
        })]
    ));
    // A parked pane has no tab to rename.
    let _ = select(&mut o, "d:local/s1/p102");
    assert_eq!(
        o.key(OverviewKey::Rename),
        [OverviewEffect::Refuse(NOTHING_TO_RENAME)]
    );
    // This process's windows: the pane, the tab, the window.
    let _ = select(&mut o, "w1/p101");
    assert_eq!(
        o.key(OverviewKey::Delete),
        [OverviewEffect::End(RowRef::LocalPane {
            window: WindowId(1),
            tab: Some(TabId(10)),
            pane: PaneId(101),
        })]
    );
    assert_eq!(
        o.key(OverviewKey::Rename),
        [OverviewEffect::Rename(RowRef::LocalTab {
            window: WindowId(1),
            tab: TabId(10),
        })]
    );
    let _ = select(&mut o, "w1/p103");
    assert_eq!(
        o.key(OverviewKey::Delete),
        [OverviewEffect::End(RowRef::LocalPane {
            window: WindowId(1),
            tab: None,
            pane: PaneId(103),
        })]
    );
    let _ = select(&mut o, "w1");
    assert_eq!(
        o.key(OverviewKey::Rename),
        [OverviewEffect::Rename(RowRef::LocalWindow {
            window: WindowId(1)
        })]
    );
    // Groups and daemons: nothing.
    for id in ["here", "d:local", "w1/parked"] {
        let _ = select(&mut o, id);
        assert!(o.key(OverviewKey::Delete).is_empty(), "{id}");
        assert!(o.key(OverviewKey::Rename).is_empty(), "{id}");
    }
}

#[test]
fn the_end_all_row_runs_its_action() {
    // Broken: the row would be missing under this computer's sessions, or
    // Enter on it would do nothing.
    let mut o = model_all();
    assert!(row(&o, "d:local/end-all").is_none(), "no session, no row");
    let _ = o.tree_arrived(
        &OverviewTarget::Local,
        tree(vec![tsession(1, "work", Some(NOW))]),
        NOW,
    );
    let r = row(&o, "d:local/end-all").unwrap();
    assert_eq!(r.title, END_ALL_TITLE);
    let at = o
        .rows()
        .iter()
        .position(|r| r.id.0 == "d:local/end-all")
        .unwrap();
    assert!(
        o.rows()[at - 1].id.0.starts_with("d:local/s1"),
        "the last row of this computer's sessions"
    );
    let _ = select(&mut o, "d:local/end-all");
    assert_eq!(
        o.key(OverviewKey::Enter),
        [
            OverviewEffect::Action(END_ALL_ACTION),
            OverviewEffect::Close
        ]
    );
    // Not under another host.
    let ssh = OverviewTarget::Ssh("box".into());
    let _ = o.add_and_open(ssh.clone());
    let _ = o.tree_arrived(&ssh, tree(vec![tsession(2, "far", None)]), NOW);
    assert!(row(&o, "d:ssh:box/end-all").is_none());
}

#[test]
fn the_hint_has_two_lines_and_the_sheet_every_key() {
    // Broken: the hint would still say only "Enter: go there", would not
    // follow `enter = "here"`, or the sheet would leave a key out.
    let [a, b] = hint_lines(OverviewEnter::Window, false);
    assert_eq!(
        a,
        "Enter: go there \u{b7} Shift+Enter: bring here \u{b7} Del: end \u{b7} F2: rename"
    );
    assert_eq!(
        b,
        "\u{2190}/\u{2192}: fold \u{b7} type to filter \u{b7} ?: all keys \u{b7} Esc: close"
    );
    let [a, _] = hint_lines(OverviewEnter::Here, true);
    assert!(
        a.starts_with("Enter: bring here \u{b7} Shift+Enter: go there"),
        "{a}"
    );
    assert!(a.contains("\u{2318}\u{232b}: end"), "{a}");
    let sheet = key_sheet(OverviewEnter::Window, false);
    for key in [
        "Enter:",
        "Shift+Enter:",
        "Space",
        "Delete:",
        "F2:",
        "Right-click:",
        "Up,",
        "Right or Tab:",
        "Left:",
        "Typing:",
        "Ctrl+R:",
        "?:",
        "Esc:",
    ] {
        assert!(
            sheet.iter().any(|l| l.starts_with(key)),
            "{key} in {sheet:?}"
        );
    }
    assert!(
        key_sheet(OverviewEnter::Here, true)
            .iter()
            .any(|l| l.starts_with("Command+Backspace:"))
    );
    for line in sheet.iter().chain([a, b].iter()) {
        assert!(!line.contains("  ") && !line.contains('\n'), "{line:?}");
    }
}
