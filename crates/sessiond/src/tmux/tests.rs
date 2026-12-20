//! Tests of the tmux integration against the scripted fake server
//! (`fake.rs`): the engine (intents, layouts, seeds, flow control, hostile
//! servers), the twelve facts, and the daemon's adoption.
//!
//! Nothing here ran against a real tmux: none is installed on the
//! development machine or the CI host. The live tests are in
//! `tests/exit_tmux.rs` and skip without tmux 3.2 or later.

use std::collections::BTreeMap;

use crabitty_core::session_layout::{IdentityIds, SessionLayout};
use crabitty_session_proto::Limits;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{Axis, Dir, Intent, IntentOutcome, Launch, ParkReason};
use crabitty_session_proto::layout::LayoutDoc;

use super::engine::{self, Engine, Event, GAP_MARKER, Options, Target};
use super::facts;
use super::fake::FakeTmux;

/// Runs the engine against the fake until neither has anything to say.
fn pump(e: &mut Engine, t: &mut FakeTmux) -> Vec<Event> {
    let mut events = Vec::new();
    for _ in 0..200 {
        let from_tmux = t.take_out();
        if !from_tmux.is_empty() {
            e.feed(&from_tmux);
        }
        events.extend(e.take_events());
        let to_tmux = e.take_commands();
        if !to_tmux.is_empty() {
            t.input(&to_tmux);
        }
        if from_tmux.is_empty() && to_tmux.is_empty() {
            return events;
        }
    }
    panic!("the engine and the fake did not settle");
}

/// A fake with session `main`: window 0 split side by side (two panes),
/// window 1 one pane; screens filled.
fn two_windows() -> FakeTmux {
    let mut t = FakeTmux::new();
    let (s, w, p) = t.add_session("main", 80, 24);
    let _ = s;
    t.input(b"");
    // Split by the fake's own command path (not through the engine).
    t.attached = Some(s);
    t.input(format!("split-window -t '%{p}' -h\n").as_bytes());
    t.input(format!("new-window -t '${s}'\n").as_bytes());
    t.input(format!("select-window -t '@{w}'\n").as_bytes());
    let _ = t.take_out();
    t.received.clear();
    t.keys.clear();
    for (id, pane) in &mut t.panes {
        pane.history = 2;
        pane.lines = vec![
            format!("old {id} a"),
            format!("old {id} b"),
            format!("\x1b[1mscreen\x1b[0m {id}"),
        ];
        pane.cursor = (3, 1);
    }
    t.attached = None;
    t
}

fn attached(t: &mut FakeTmux, target: Target) -> (Engine, Vec<Event>) {
    let mut e = Engine::new(Options::new(target, SessionId(7)));
    t.attach(Some("main"));
    let ev = pump(&mut e, t);
    (e, ev)
}

fn last_doc(ev: &[Event]) -> LayoutDoc {
    ev.iter()
        .rev()
        .find_map(|e| match e {
            Event::Layout(d) => Some(d.clone()),
            _ => None,
        })
        .expect("a layout document")
}

fn intent_result(ev: &[Event], id: u64) -> IntentOutcome {
    ev.iter()
        .find_map(|e| match e {
            Event::IntentDone { id: i, outcome } if *i == id => Some(outcome.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for intent {id}: {ev:?}"))
}

#[test]
fn attach_lists_captures_and_shows_every_window() {
    let mut t = two_windows();
    let (e, ev) = attached(&mut t, Target::Attached);
    assert!(e.is_live());
    assert!(matches!(
        ev.iter().find(|x| matches!(x, Event::Ready { .. })),
        Some(Event::Ready { .. })
    ));
    let doc = last_doc(&ev);
    doc.validate(&Limits::default()).unwrap();
    assert_eq!(doc.name, "tmux:main");
    assert_eq!(doc.tabs.len(), 2);
    assert_eq!(doc.panes.len(), 3);
    assert_eq!(doc.tabs[0].name.as_deref(), Some("main"));
    assert_eq!(doc.tabs[1].name.as_deref(), Some("shell"));
    // Every pane was added, seeded once, before any output applies.
    let added = ev
        .iter()
        .filter(|x| matches!(x, Event::PaneAdded { .. }))
        .count();
    let seeds = ev
        .iter()
        .filter(|x| matches!(x, Event::Seed { .. }))
        .count();
    assert_eq!((added, seeds), (3, 3));
    // The commands, in order: version, flow control, lists, captures.
    assert_eq!(t.received[0], "display-message -p '#{version}'");
    assert_eq!(t.received[1], "refresh-client -f pause-after=5");
    assert!(t.received[2].starts_with("list-windows -t '$0' -F "));
    assert!(t.received[3].starts_with("list-panes -s -t '$0' -F "));
    let captures: Vec<&String> = t
        .received
        .iter()
        .filter(|l| l.starts_with("capture-pane"))
        .collect();
    assert_eq!(captures.len(), 3);
    assert!(captures.iter().all(|c| c.contains("-S -2 -E ")));
}

#[test]
fn the_document_reproduces_tmux_pane_sizes() {
    let mut t = two_windows();
    let (e, ev) = attached(&mut t, Target::Attached);
    let doc = last_doc(&ev);
    let layout = SessionLayout::from_doc(&doc, &mut IdentityIds).unwrap();
    // Our cell layout of the first tab gives tmux's sizes exactly.
    let w = *t.windows.keys().next().unwrap();
    let sizes = t.pane_sizes(w);
    let ours: BTreeMap<u32, (u16, u16)> = layout
        .pane_sizes(doc.cols, doc.rows)
        .into_iter()
        .filter_map(|(p, s)| Some((e.tmux_pane(PaneId(p.0))?, s)))
        .filter(|(p, _)| sizes.contains_key(p))
        .collect();
    assert_eq!(ours, sizes);
}

#[test]
fn seeds_carry_history_then_screen_then_the_cursor() {
    let mut t = two_windows();
    let (_, ev) = attached(&mut t, Target::Attached);
    let Some(Event::Seed { bytes, .. }) = ev.iter().find(|x| matches!(x, Event::Seed { .. }))
    else {
        panic!("no seed");
    };
    let s = String::from_utf8_lossy(bytes);
    assert!(s.starts_with("old "), "{s:?}");
    assert!(s.contains("\x1b[1mscreen"), "{s:?}");
    assert!(s.ends_with("\x1b[0m\x1b[2;4H"), "{s:?}");
}

#[test]
fn output_before_the_capture_is_dropped_and_after_it_applies() {
    // fact_12 in use.
    let mut t = two_windows();
    let mut e = Engine::new(Options::new(Target::Attached, SessionId(1)));
    t.attach(Some("main"));
    let p = *t.panes.keys().next().unwrap();
    t.print(p, b"early");
    let ev = pump(&mut e, &mut t);
    assert!(!ev.iter().any(|x| matches!(x, Event::Output { .. })));
    assert_eq!(e.dropped_output(), 1);
    t.print(p, b"late\x1b[31m\\");
    let ev = pump(&mut e, &mut t);
    let ours = e.pane_of_tmux(p).unwrap();
    assert_eq!(
        ev,
        vec![Event::Output {
            pane: ours,
            bytes: b"late\x1b[31m\\".to_vec()
        }]
    );
}

#[test]
fn intents_become_id_based_commands() {
    let mut t = two_windows();
    let (mut e, ev) = attached(&mut t, Target::Attached);
    let doc = last_doc(&ev);
    let tab0 = doc.tabs[0].id;
    let tab1 = doc.tabs[1].id;
    let p0 = doc.tabs[0].focused;
    let tp0 = e.tmux_pane(p0).unwrap();
    let w0 = *t.windows.keys().next().unwrap();
    let w1 = *t.windows.keys().nth(1).unwrap();
    t.received.clear();
    let cases: Vec<(Intent, String)> = vec![
        (
            Intent::Split {
                pane: p0,
                axis: Axis::Vertical,
                launch: Launch::default(),
            },
            format!("split-window -t '%{tp0}' -v"),
        ),
        (
            Intent::GotoTab { tab: tab1 },
            format!("select-window -t '@{w1}'"),
        ),
        (
            Intent::RenameTab {
                tab: tab0,
                name: Some("build logs".into()),
            },
            format!("rename-window -t '@{w0}' -- 'build logs'"),
        ),
        (
            Intent::NewTab(Launch::default()),
            "new-window -t '$0'".into(),
        ),
    ];
    for (n, (i, line)) in cases.into_iter().enumerate() {
        t.received.clear();
        let id = n as u64 + 1;
        e.intent(id, &i);
        let ev = pump(&mut e, &mut t);
        assert_eq!(t.received.first(), Some(&line), "{i:?}");
        assert!(
            matches!(intent_result(&ev, id), IntentOutcome::Applied { .. }),
            "{i:?}"
        );
    }
}

#[test]
fn zoom_close_and_focus_follow_tmux() {
    let mut t = two_windows();
    let (mut e, ev) = attached(&mut t, Target::Attached);
    let doc = last_doc(&ev);
    let tab0 = doc.tabs[0].id;
    // Zoom: tmux zooms the focused pane; our document follows, and the
    // zoomed pane's grid is the whole window (fact 4).
    e.intent(1, &Intent::ToggleZoom { tab: tab0 });
    let ev = pump(&mut e, &mut t);
    let d = last_doc(&ev);
    assert_eq!(d.tabs[0].zoomed, Some(d.tabs[0].focused));
    assert!(ev.iter().any(|x| matches!(
        x,
        Event::PaneResized {
            cols: 80,
            rows: 24,
            ..
        }
    )));
    // Focus another pane.
    let other = d.tabs[0]
        .root
        .panes()
        .into_iter()
        .find(|p| *p != d.tabs[0].focused)
        .unwrap();
    t.received.clear();
    e.intent(2, &Intent::FocusPane { pane: other });
    let ev = pump(&mut e, &mut t);
    let tp = e.tmux_pane(other).unwrap();
    assert!(t.received.contains(&format!("select-pane -t '%{tp}'")));
    assert_eq!(last_doc(&ev).tabs[0].focused, other);
    // Closing asks first, then kills by id.
    e.intent(
        3,
        &Intent::ClosePane {
            pane: other,
            confirmed: false,
        },
    );
    let ev = pump(&mut e, &mut t);
    assert!(matches!(
        intent_result(&ev, 3),
        IntentOutcome::NeedsConfirm(_)
    ));
    t.received.clear();
    e.intent(
        4,
        &Intent::ClosePane {
            pane: other,
            confirmed: true,
        },
    );
    let ev = pump(&mut e, &mut t);
    assert_eq!(t.received, vec![format!("kill-pane -t '%{tp}'")]);
    assert!(ev.contains(&Event::PaneGone { pane: other }));
    assert_eq!(last_doc(&ev).panes.len(), 2);
}

#[test]
fn focus_moves_use_our_geometry() {
    let mut t = two_windows();
    let (mut e, ev) = attached(&mut t, Target::Attached);
    let d = last_doc(&ev);
    let focused = d.tabs[0].focused;
    t.received.clear();
    e.intent(1, &Intent::FocusDirection { dir: Dir::Left });
    let _ = pump(&mut e, &mut t);
    let left = d.tabs[0].root.panes()[0];
    assert_ne!(left, focused, "the split's new (right) pane is focused");
    assert_eq!(
        t.received,
        vec![format!("select-pane -t '%{}'", e.tmux_pane(left).unwrap())]
    );
    t.received.clear();
    e.intent(2, &Intent::ResizePane { dir: Dir::Right });
    let ev = pump(&mut e, &mut t);
    assert!(
        t.received[0].starts_with("resize-pane -t '%"),
        "{:?}",
        t.received
    );
    assert!(t.received[0].ends_with(" -R 2"));
    assert!(matches!(
        intent_result(&ev, 2),
        IntentOutcome::Applied { .. }
    ));
}

#[test]
fn unsupported_intents_are_refused_with_a_reason_and_send_nothing() {
    let mut t = two_windows();
    let (mut e, ev) = attached(&mut t, Target::Attached);
    let d = last_doc(&ev);
    let p = d.tabs[0].focused;
    let tab = d.tabs[0].id;
    t.received.clear();
    let refused = [
        Intent::Park {
            pane: p,
            reason: ParkReason::User,
        },
        Intent::ToggleTraySeen,
        Intent::Job {
            pane: p,
            number: 1,
            background: true,
        },
        Intent::DuplicateTab { tab },
        Intent::DragDivider {
            tab,
            path: vec![],
            pos: 3,
        },
        Intent::RenameSession { name: "x".into() },
        Intent::RenameTab { tab, name: None },
        Intent::RespawnPane { pane: p },
        // Pane moves are not mapped to tmux commands: refused with a
        // sentence that says where to do them, and nothing sent.
        Intent::PaneToTab { pane: p },
        Intent::JoinPane {
            pane: p,
            tab,
            beside: None,
            axis: None,
        },
        Intent::SwapPane {
            pane: p,
            dir: crabitty_session_proto::intent::Dir::Left,
        },
    ];
    for (n, i) in refused.iter().enumerate() {
        let reason = engine::unsupported(i).expect("unsupported");
        assert!(!reason.is_empty());
        e.intent(n as u64, i);
        let ev = pump(&mut e, &mut t);
        assert_eq!(
            intent_result(&ev, n as u64),
            IntentOutcome::Failed(reason.into())
        );
    }
    assert!(t.received.is_empty(), "{:?}", t.received);
    // Equalize only maps to tmux's even layouts.
    e.intent(100, &Intent::Equalize { tab });
    let ev = pump(&mut e, &mut t);
    assert!(matches!(
        intent_result(&ev, 100),
        IntentOutcome::Applied { .. }
    ));
    assert!(t.received[0].ends_with("even-horizontal"));
    // Stale ids.
    e.intent(
        101,
        &Intent::GotoTab {
            tab: TabId(u64::MAX),
        },
    );
    let ev = pump(&mut e, &mut t);
    assert_eq!(intent_result(&ev, 101), IntentOutcome::Stale);
}

#[test]
fn names_are_validated_and_never_interpolated() {
    let mut t = two_windows();
    let (mut e, ev) = attached(&mut t, Target::Attached);
    let tab = last_doc(&ev).tabs[0].id;
    t.received.clear();
    for (n, bad) in [
        "it's",
        "a;kill-server",
        "$HOME",
        "#{pane_pid}",
        "-t",
        "x\ny",
        "",
    ]
    .iter()
    .enumerate()
    {
        e.intent(
            n as u64,
            &Intent::RenameTab {
                tab,
                name: Some((*bad).into()),
            },
        );
        let ev = pump(&mut e, &mut t);
        assert!(
            matches!(intent_result(&ev, n as u64), IntentOutcome::Failed(_)),
            "{bad:?}"
        );
    }
    assert!(t.received.is_empty(), "{:?}", t.received);
}

#[test]
fn input_is_hex_and_reaches_the_pane_unchanged() {
    let mut t = two_windows();
    let (mut e, ev) = attached(&mut t, Target::Attached);
    let p = last_doc(&ev).tabs[0].focused;
    let tp = e.tmux_pane(p).unwrap();
    let hostile = b"'; kill-server\n\x1b[201~$(rm -rf ~)\\\x00\xff".to_vec();
    t.received.clear();
    assert!(e.input(p, &hostile));
    let _ = pump(&mut e, &mut t);
    assert!(t.received.iter().all(|l| l.starts_with("send-keys -t '%")));
    assert!(!t.received.iter().any(|l| l.contains("kill-server")));
    assert_eq!(t.keys, vec![(tp, hostile)]);
    // Large input is split into bounded lines.
    t.keys.clear();
    let big = vec![b'x'; 1300];
    assert!(e.input(p, &big));
    let _ = pump(&mut e, &mut t);
    assert_eq!(t.keys.len(), 3);
    assert_eq!(t.keys.iter().map(|k| k.1.len()).sum::<usize>(), 1300);
    // Unknown panes get nothing.
    assert!(!e.input(PaneId(u64::MAX), b"x"));
}

#[test]
fn engine_size_goes_to_refresh_client() {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    e.resize(100, 30);
    let ev = pump(&mut e, &mut t);
    assert_eq!(t.client_sizes, vec!["100x30".to_owned()]);
    let d = last_doc(&ev);
    assert_eq!((d.cols, d.rows), (100, 30));
    assert!(ev.iter().any(|x| matches!(x, Event::PaneResized { .. })));
}

#[test]
fn paused_panes_resume_and_get_a_gap_marker() {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    let p = *t.panes.keys().next().unwrap();
    t.pause(p);
    t.print(p, b"lost");
    let ev = pump(&mut e, &mut t);
    assert!(
        t.received
            .contains(&format!("refresh-client -A '%{p}:continue'"))
    );
    let gap = ev.iter().find_map(|x| match x {
        Event::Gap { bytes, .. } => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    });
    let gap = gap.expect("a gap recapture");
    assert!(gap.contains(GAP_MARKER));
    // The recapture is the screen only (no history again).
    assert!(
        t.received
            .iter()
            .any(|l| l.starts_with(&format!("capture-pane -p -e -t '%{p}' -S 0 ")))
    );
}

#[test]
fn exit_ends_the_engine() {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    e.detach();
    let ev = pump(&mut e, &mut t);
    assert_eq!(
        ev.last(),
        Some(&Event::Ended {
            reason: Some("detached".into())
        })
    );
    assert!(e.is_over());
}

#[test]
fn sessions_with_unsafe_names_are_found_by_id() {
    let mut t = two_windows();
    let (s2, ..) = t.add_session("my work: \"x\"", 80, 24);
    let mut e = Engine::new(Options::new(
        Target::Switch("my work: \"x\"".into()),
        SessionId(1),
    ));
    t.attach(None);
    let ev = pump(&mut e, &mut t);
    assert!(t.received.contains(&format!("switch-client -t '${s2}'")));
    assert!(!t.received.iter().any(|l| l.contains("my work")));
    assert_eq!(last_doc(&ev).name, "tmux:my_work___x_");
}

#[test]
fn old_tmux_is_refused_with_a_pointer_to_the_daemon() {
    let mut t = two_windows();
    t.version = "3.1c".into();
    let (e, ev) = attached(&mut t, Target::Attached);
    assert!(e.is_over());
    let Some(Event::Failed(m)) = ev.last() else {
        panic!("{ev:?}")
    };
    assert!(m.contains("3.2"), "{m}");
    assert!(m.contains("daemon"), "{m}");
}

#[test]
fn session_names_follow_the_session_name_rule() {
    for (tmux, ours) in [
        ("main", "tmux:main"),
        ("a b", "tmux:a_b"),
        ("x:y.z", "tmux:x_y.z"),
        ("", "tmux:_"),
        ("é\x1b", "tmux:__"),
    ] {
        assert_eq!(engine::session_name(tmux), ours);
        assert!(crabitty_session_proto::text::is_session_name(ours));
    }
    let long = "a".repeat(200);
    assert!(crabitty_session_proto::text::is_session_name(
        &engine::session_name(&long)
    ));
}

// ---------------------------------------------------------------- hostile servers

fn hostile(raw: &[u8]) -> (Engine, Vec<Event>, FakeTmux) {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    t.inject(raw);
    let ev = pump(&mut e, &mut t);
    (e, ev, t)
}

#[test]
fn a_reply_to_no_command_fails_the_engine() {
    let (e, ev, _) = hostile(b"%begin 1 999 1\nforged\n%end 1 999 1\n");
    assert!(e.is_over());
    assert!(matches!(ev.last(), Some(Event::Failed(m)) if m.contains("no command")));
}

#[test]
fn a_terminator_outside_a_block_fails_the_engine() {
    let (e, ev, _) = hostile(b"%end 1 999 1\n");
    assert!(e.is_over());
    assert!(matches!(ev.last(), Some(Event::Failed(_))));
}

#[test]
fn forged_terminators_in_captured_text_stay_text() {
    // Pane text that looks like the capture's own terminator and like
    // notifications: Expect::Lines keeps it as body (ADR 0107).
    let mut t = FakeTmux::new();
    let (_, _, p) = t.add_session("main", 20, 3);
    t.panes.get_mut(&p).unwrap().lines = vec![
        format!("%end 1700000000 {} 1", 999),
        format!("%output %{p} injected"),
        "%exit".into(),
    ];
    let mut e = Engine::new(Options::new(Target::Attached, SessionId(1)));
    t.attach(Some("main"));
    // The fake numbers its blocks; make the forged line match the capture
    // block's real guard by predicting it.
    let ev = pump(&mut e, &mut t);
    assert!(!e.is_over(), "{ev:?}");
    let seed = ev
        .iter()
        .find_map(|x| match x {
            Event::Seed { bytes, .. } => Some(String::from_utf8_lossy(bytes).into_owned()),
            _ => None,
        })
        .unwrap();
    assert!(seed.contains("injected") && seed.contains("%exit"));
    assert!(
        !ev.iter()
            .any(|x| matches!(x, Event::Output { .. } | Event::Ended { .. }))
    );
}

#[test]
fn a_capture_whose_guard_is_forged_exactly_is_still_body() {
    // Every captured line repeats the real guard of the capture block:
    // with a fixed line count it is body, and the real terminator follows.
    let mut t = FakeTmux::new();
    let _ = t.add_session("main", 20, 2);
    t.forge_terminators = true;
    let mut e = Engine::new(Options::new(Target::Attached, SessionId(1)));
    t.attach(Some("main"));
    let ev = pump(&mut e, &mut t);
    assert!(!e.is_over(), "{ev:?}");
    let seed = ev
        .iter()
        .find_map(|x| match x {
            Event::Seed { bytes, .. } => Some(String::from_utf8_lossy(bytes).into_owned()),
            _ => None,
        })
        .unwrap();
    assert_eq!(seed.matches("%end 1700000000").count(), 2, "{seed:?}");
}

#[test]
fn a_layout_that_cannot_be_shown_makes_no_panes() {
    // A server with more windows than a document may hold (512 tabs): the
    // document fails validation, and no pane (with its grid) is made for
    // it.
    let mut t = FakeTmux::new();
    let (s, _, _) = t.add_session("main", 20, 5);
    t.attached = Some(s);
    for _ in 0..Limits::default().layout_tabs {
        t.input(format!("new-window -t '${s}'\n").as_bytes());
    }
    let _ = t.take_out();
    t.received.clear();
    t.attached = None;
    let (e, ev) = attached(&mut t, Target::Attached);
    assert!(!e.is_over(), "{ev:?}");
    assert!(!ev.iter().any(|x| matches!(x, Event::PaneAdded { .. })));
    assert!(!ev.iter().any(|x| matches!(x, Event::Layout(_))));
    assert!(
        ev.iter()
            .any(|x| matches!(x, Event::Notice(m) if m.contains("cannot be shown")))
    );
    assert!(!t.received.iter().any(|l| l.starts_with("capture-pane")));
}

#[test]
fn names_from_tmux_lose_control_characters() {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    let w = *t.windows.keys().next().unwrap();
    // `%window-renamed` values are raw bytes after the id.
    t.inject(format!("%window-renamed @{w} \x1b]0;evil\x07\u{202e}x\n").as_bytes());
    let ev = pump(&mut e, &mut t);
    let d = last_doc(&ev);
    let name = d.tabs[0].name.clone().unwrap();
    assert!(
        !name.chars().any(crabitty_session_proto::text::is_forbidden),
        "{name:?}"
    );
    assert!(name.contains("evil"));
    d.validate(&Limits::default()).unwrap();
    // Nothing tmux named is ever sent back.
    assert!(!t.received.iter().any(|l| l.contains("evil")));
}

#[test]
fn output_for_unknown_panes_is_dropped() {
    let (e, ev, _) = hostile(b"%output %999 hello\n%output %4294967295 x\n");
    assert!(!e.is_over());
    assert!(!ev.iter().any(|x| matches!(x, Event::Output { .. })));
}

#[test]
fn unusable_layouts_are_left_out_with_a_notice() {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    let w = *t.windows.keys().nth(1).unwrap();
    // Children that do not tile their parent.
    t.inject(
        format!("%layout-change @{w} abcd,80x24,0,0{{10x24,0,0,40,10x24,50,0,41}} x *\n")
            .as_bytes(),
    );
    let ev = pump(&mut e, &mut t);
    assert!(
        ev.iter()
            .any(|x| matches!(x, Event::Notice(m) if m.contains("cannot show")))
    );
    // The window is left out until tmux's own listing shows a usable
    // layout again (the fake still has the real one).
    let first = ev
        .iter()
        .find_map(|x| match x {
            Event::Layout(d) => Some(d.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(first.tabs.len(), 1);
    assert_eq!(last_doc(&ev).tabs.len(), 2);
    assert!(!e.is_over());
    // A malformed one breaks nothing either.
    t.inject(format!("%layout-change @{w} zzzz *\n").as_bytes());
    let _ = pump(&mut e, &mut t);
    assert!(!e.is_over());
}

#[test]
fn query_output_from_a_pane_produces_no_input() {
    // Engine level: output never turns into a command.
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    let p = *t.panes.keys().next().unwrap();
    t.received.clear();
    t.print(p, b"\x1b[c\x1b[6n\x1b]52;c;?\x07\x1b[21t");
    let _ = pump(&mut e, &mut t);
    assert!(t.received.is_empty(), "{:?}", t.received);
}

// ---------------------------------------------------------------- the twelve facts

#[test]
fn facts_are_twelve_and_numbered() {
    assert_eq!(facts::ALL.len(), 12);
    for (i, f) in facts::ALL.iter().enumerate() {
        assert_eq!(usize::from(f.number), i + 1);
        assert!(!f.claim.is_empty() && !f.relied_on.is_empty());
    }
}

#[test]
fn fact_01_nothing_is_sent_before_the_startup_block() {
    let mut t = two_windows();
    t.startup_block = false;
    let mut e = Engine::new(Options::new(Target::Attached, SessionId(1)));
    e.resize(90, 20);
    t.attach(Some("main"));
    let _ = pump(&mut e, &mut t);
    assert!(t.received.is_empty(), "{:?}", t.received);
    assert!(!e.is_live());
    // When the block comes, the held commands follow the version query.
    t.inject(b"%begin 1 1 0\n%end 1 1 0\n");
    let _ = pump(&mut e, &mut t);
    assert_eq!(t.received[0], "display-message -p '#{version}'");
    assert!(e.is_live());
}

#[test]
fn fact_01_a_refused_attach_fails_with_tmux_text() {
    let mut t = FakeTmux::new();
    let mut e = Engine::new(Options::new(Target::Attached, SessionId(1)));
    t.attach(Some("nope"));
    let ev = pump(&mut e, &mut t);
    assert!(matches!(ev.last(), Some(Event::Failed(m)) if m.contains("can't find session")));
}

#[test]
fn fact_02_the_attached_session_is_learnt_from_session_changed() {
    let mut t = two_windows();
    let (e, _) = attached(&mut t, Target::Attached);
    assert_eq!(e.tmux_session(), Some(0));
    assert_eq!(e.session_name().as_deref(), Some("tmux:main"));
}

#[test]
fn fact_03_output_escapes_are_undone() {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    let p = *t.panes.keys().next().unwrap();
    let all: Vec<u8> = (0u8..=255).collect();
    t.print(p, &all);
    let ev = pump(&mut e, &mut t);
    assert!(ev.contains(&Event::Output {
        pane: e.pane_of_tmux(p).unwrap(),
        bytes: all
    }));
}

#[test]
fn fact_04_zoom_comes_from_the_layout_flags() {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    let w = *t.windows.keys().next().unwrap();
    let l = t.layout(w);
    t.inject(format!("%layout-change @{w} {l} {l} *Z\n").as_bytes());
    let ev = pump(&mut e, &mut t);
    assert!(last_doc(&ev).tabs[0].zoomed.is_some());
}

#[test]
fn fact_05_window_and_session_notifications_update_the_document() {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    let w1 = *t.windows.keys().nth(1).unwrap();
    t.inject(format!("%session-window-changed $0 @{w1}\n").as_bytes());
    let ev = pump(&mut e, &mut t);
    let d = last_doc(&ev);
    assert_eq!(d.active_tab, d.tabs[1].id);
    t.inject(format!("%window-close @{w1}\n").as_bytes());
    let ev = pump(&mut e, &mut t);
    assert_eq!(last_doc(&ev).tabs.len(), 1);
    assert!(ev.iter().any(|x| matches!(x, Event::PaneGone { .. })));
}

#[test]
fn fact_06_layouts_with_nested_rows_and_columns_convert_exactly() {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    let p = *t.panes.keys().next().unwrap();
    let w = *t.windows.keys().next().unwrap();
    // Split the left pane down: a column inside the row.
    e.intent(
        1,
        &Intent::Split {
            pane: e.pane_of_tmux(p).unwrap(),
            axis: Axis::Vertical,
            launch: Launch::default(),
        },
    );
    let ev = pump(&mut e, &mut t);
    let d = last_doc(&ev);
    let layout = SessionLayout::from_doc(&d, &mut IdentityIds).unwrap();
    let sizes = t.pane_sizes(w);
    for (ours, size) in layout.pane_sizes(d.cols, d.rows) {
        if let Some(tp) = e.tmux_pane(PaneId(ours.0))
            && let Some(theirs) = sizes.get(&tp)
        {
            assert_eq!(size, *theirs, "pane %{tp}");
        }
    }
    assert_eq!(d.tabs[0].root.panes().len(), 3);
}

#[test]
fn fact_07_the_client_size_is_sent_as_width_x_height() {
    let mut t = two_windows();
    let mut e = Engine::new(Options::new(Target::Attached, SessionId(1)));
    e.resize(120, 40);
    t.attach(Some("main"));
    let _ = pump(&mut e, &mut t);
    assert!(t.received.contains(&"refresh-client -C 120x40".to_owned()));
}

#[test]
fn fact_08_captures_ask_for_exact_line_counts() {
    let mut t = two_windows();
    let (_, _) = attached(&mut t, Target::Attached);
    // 2 history lines and a 24-row window split in two 40-column panes:
    // -S -2 -E 23 is 26 lines; the parser held the fake to exactly that.
    assert!(t.received.iter().any(|l| l.ends_with("-S -2 -E 23")));
}

#[test]
fn fact_08_a_short_capture_fails_the_engine() {
    let mut t = two_windows();
    let mut e = Engine::new(Options::new(Target::Attached, SessionId(1)));
    t.attach(Some("main"));
    // Answer everything up to the captures normally.
    let mut captured = None;
    for _ in 0..10 {
        let o = t.take_out();
        e.feed(&o);
        let c = e.take_commands();
        if c.starts_with(b"capture-pane") {
            captured = Some(String::from_utf8(c).unwrap());
            break;
        }
        t.input(&c);
    }
    let c = captured.expect("captures");
    // Each capture is followed by its fence, a fresh random value.
    let fence = c
        .lines()
        .find_map(|l| l.strip_prefix("display-message -p '"))
        .and_then(|l| l.strip_suffix('\''))
        .expect("a fence");
    assert_eq!(fence.len(), 32);
    assert!(fence.bytes().all(|b| b.is_ascii_hexdigit()));
    // A server answering the capture with one line and a success: until
    // the fence's reply it is undecided, then refused (a capture that
    // succeeded has exactly the asked line count).
    e.feed(b"%begin 1 500 1\none\n%end 1 500 1\n");
    assert!(!e.is_over());
    e.feed(format!("%begin 1 501 1\n{fence}\n%end 1 501 1\n").as_bytes());
    assert!(e.is_over());
    assert!(
        matches!(e.take_events().last(), Some(Event::Failed(m)) if m.contains("another length"))
    );
}

#[test]
fn fact_08_a_pane_that_closes_before_its_capture_fails_alone() {
    // The race between the pane listing and the capture: tmux reports the
    // layout change, then `%error` for the capture. Only that pane goes;
    // the session stays live and the others are seeded.
    let mut t = two_windows();
    let gone = *t.panes.keys().next().unwrap();
    t.vanish_on_capture.insert(gone);
    let (mut e, ev) = attached(&mut t, Target::Attached);
    assert!(e.is_live(), "{ev:?}");
    assert!(!ev.iter().any(|x| matches!(x, Event::Failed(_))));
    let seeds = ev
        .iter()
        .filter(|x| matches!(x, Event::Seed { .. }))
        .count();
    assert_eq!(seeds, 2);
    assert!(ev.iter().any(|x| matches!(x, Event::PaneGone { .. })));
    let doc = last_doc(&ev);
    assert_eq!(doc.panes.len(), 2);
    assert_eq!(e.pane_of_tmux(gone), None);
    // The link goes on: output of another pane applies.
    let other = *t.panes.keys().next().unwrap();
    t.print(other, b"still here");
    let ev = pump(&mut e, &mut t);
    assert!(ev.iter().any(|x| matches!(x, Event::Output { .. })));
}

#[test]
fn fact_09_ids_and_names_are_single_quoted_words() {
    let mut t = two_windows();
    let (mut e, ev) = attached(&mut t, Target::Attached);
    let tab = last_doc(&ev).tabs[0].id;
    t.received.clear();
    e.intent(
        1,
        &Intent::RenameTab {
            tab,
            name: Some("a b c".into()),
        },
    );
    let _ = pump(&mut e, &mut t);
    assert!(t.received[0].ends_with("-- 'a b c'"));
    let w = *t.windows.keys().next().unwrap();
    assert_eq!(t.windows[&w].name, "a b c");
}

#[test]
fn fact_10_send_keys_hex_round_trips_every_byte() {
    let mut t = two_windows();
    let (mut e, ev) = attached(&mut t, Target::Attached);
    let p = last_doc(&ev).tabs[0].focused;
    let all: Vec<u8> = (0u8..=255).collect();
    assert!(e.input(p, &all));
    let _ = pump(&mut e, &mut t);
    assert_eq!(t.keys[0].1, all);
}

#[test]
fn fact_11_pause_after_is_set_and_paused_panes_continue() {
    let mut t = two_windows();
    let (mut e, _) = attached(&mut t, Target::Attached);
    assert_eq!(t.pause_after.as_deref(), Some("pause-after=5"));
    let p = *t.panes.keys().next().unwrap();
    t.pause(p);
    let _ = pump(&mut e, &mut t);
    assert!(!t.paused.contains(&p));
}

#[test]
fn fact_12_the_version_is_read_from_one_line() {
    let mut t = two_windows();
    t.version = "next-3.6".into();
    let (e, ev) = attached(&mut t, Target::Attached);
    assert!(ev.iter().any(
        |x| matches!(x, Event::Ready { version } if version.major == 3 && version.minor == 6)
    ));
    assert!(e.is_live());
    let mut t = two_windows();
    t.version = "openbsd-7.4".into();
    let (e, ev) = attached(&mut t, Target::Attached);
    assert!(e.is_over());
    assert!(matches!(ev.last(), Some(Event::Failed(m)) if m.contains("assumption 12")));
}
