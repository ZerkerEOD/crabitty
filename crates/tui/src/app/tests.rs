//! End-to-end tests of the client: a scripted link, mirror panes, decoded
//! outer input, and an outer vt-core engine that receives every byte the
//! client writes (spec 9.1 to 9.6; 26.3's TUIC row).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::remote::StatusPosition;
use crabitty_core::Waker;
use crabitty_core::layout::{Axis, Direction, PaneId, TabId};
use crabitty_core::park::TaskState;
use crabitty_core::session::{ConnectionState, Role, RosterMember, RosterWho};
use crabitty_core::session_layout::CELL_PARAMS;
use crabitty_vt_core::{Config, Event, Screen, Size, Terminal};

use super::Exit;
use super::fake::{self, PaneHandle, Script};
use super::link::{
    Answer, Choice, Cmd, EndAllEntry, EndAllReport, MoveAnswer, MoveOut, Outcome, RestoreHow,
    Update, ViewCard, ViewJob,
};
use super::prompt::{AskKind, AskRequest, prompt_channel};
use super::state::{App, AppConfig, Reloaded};
use crate::caps::OuterCaps;
use crate::input::InputDecoder;

struct H {
    app: App,
    script: Arc<Mutex<Script>>,
    outer: Terminal,
    panes: HashMap<u64, PaneHandle>,
    decoder: InputDecoder,
    now: Instant,
    out: Vec<u8>,
}

fn caps() -> OuterCaps {
    OuterCaps {
        osc52: true,
        bracketed_paste: true,
        sgr_mouse: true,
        ..OuterCaps::default()
    }
}

impl H {
    fn with(cfg: AppConfig, caps: OuterCaps, cols: u16, rows: u16) -> Self {
        let (link, script) = fake::link();
        let now = Instant::now();
        let app = App::new(cfg, link, caps, (cols, rows), now);
        Self {
            app,
            script,
            outer: Terminal::new(Config {
                size: Size::new(cols, rows),
                ..Config::default()
            }),
            panes: HashMap::new(),
            decoder: InputDecoder::default(),
            now,
            out: Vec::new(),
        }
    }

    fn new() -> Self {
        Self::with(AppConfig::default(), caps(), 80, 24)
    }

    fn s(&self) -> std::sync::MutexGuard<'_, Script> {
        self.script
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn push(&self, u: Update) {
        self.s().push(u);
    }

    fn add_pane(&mut self, id: u64, cols: u16, rows: u16) -> PaneHandle {
        let (p, h) = fake::pane(cols, rows);
        self.push(Update::PaneAdded {
            pane: PaneId(id),
            handle: p,
        });
        self.panes.insert(id, h.clone());
        h
    }

    /// A session of 80 × 23 with tab 1 split into panes 1 | 2 (2 focused)
    /// and tab 2 holding pane 3.
    fn session() -> Self {
        Self::session_in(caps())
    }

    /// [`H::session`] in an outer terminal of these capabilities.
    fn session_in(caps: OuterCaps) -> Self {
        Self::session_with(AppConfig::default(), caps)
    }

    /// [`H::session`] with focus following the pointer
    /// (`client.focus_follows_mouse`).
    fn session_following() -> Self {
        Self::session_with(
            AppConfig {
                focus_follows_mouse: true,
                ..AppConfig::default()
            },
            caps(),
        )
    }

    /// [`H::session`] with these settings and capabilities.
    fn session_with(cfg: AppConfig, caps: OuterCaps) -> Self {
        let mut h = Self::with(cfg, caps, 80, 24);
        h.push(Update::Size { cols: 80, rows: 23 });
        let t1 = fake::split_tab(1, 1, 2, 80, 23);
        let l = t1.tree.layout([0, 0, 80, 23], &CELL_PARAMS);
        for (p, r) in &l.panes {
            h.add_pane(p.0, r[2] as u16, r[3] as u16);
        }
        h.add_pane(3, 80, 23);
        h.push(fake::layout("work", vec![t1, fake::tab(2, 3)], 0));
        h.poll();
        h.frame();
        h
    }

    fn poll(&mut self) {
        self.app.poll_link(self.now);
    }

    fn frame(&mut self) -> Vec<u8> {
        self.now += Duration::from_millis(20);
        let mut out = Vec::new();
        self.app.render(self.now, &mut out);
        self.outer.advance(&out);
        self.out.extend_from_slice(&out);
        out
    }

    fn type_bytes(&mut self, b: &[u8]) {
        self.now += Duration::from_millis(1);
        let mut evs = self.decoder.feed(b, self.now);
        evs.extend(self.decoder.timeout(self.now + Duration::from_millis(100)));
        for e in evs {
            self.app.input(e, self.now);
        }
        self.poll();
    }

    fn row(&self, r: u16) -> String {
        self.outer.grid().active_row(r).expect("row").text()
    }

    fn screen(&self) -> String {
        (0..self.outer.size().rows)
            .map(|r| self.row(r))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn sent(&self) -> Vec<Cmd> {
        self.s().sent.iter().map(|(_, c)| c.clone()).collect()
    }

    fn last_sent(&self) -> Option<Cmd> {
        self.s().last_sent().cloned()
    }
}

// ---------------------------------------------------------------- drawing

#[test]
fn panes_status_line_and_title_reach_the_outer_terminal() {
    let mut h = H::session();
    h.panes[&1].feed(b"left pane");
    h.panes[&2].feed(b"right pane");
    h.panes[&3].feed(b"\x1b]2;editor\x07");
    h.frame();
    let top = h.row(0);
    assert!(top.starts_with("left pane"), "{top:?}");
    assert!(top.contains("right pane"), "{top:?}");
    let status = h.row(23);
    assert!(status.starts_with("work @box 1:"), "{status:?}");
    assert!(status.contains("2:editor"), "{status:?}");
    assert_eq!(
        h.outer.active_screen(),
        Screen::Primary,
        "enter is the run loop's"
    );
    assert_eq!(h.outer.title(), "work: ");
    // The area reported is the outer size less the status line.
    assert_eq!(h.s().areas.last(), Some(&(80, 23, (0, 0))));
    // The second frame of an unchanged scene writes nothing.
    assert!(h.frame().is_empty());
}

#[test]
fn status_line_on_top_or_off_changes_the_reported_area() {
    for (pos, area, status_row) in [
        (StatusPosition::Top, (80, 23), Some(0)),
        (StatusPosition::Off, (80, 24), None),
    ] {
        let cfg = AppConfig {
            status: pos,
            ..AppConfig::default()
        };
        let mut h = H::with(cfg, caps(), 80, 24);
        h.push(fake::layout("s", vec![fake::tab(1, 1)], 0));
        h.add_pane(1, 80, 23);
        h.poll();
        h.frame();
        assert_eq!(h.s().areas.last(), Some(&(area.0, area.1, (0, 0))));
        if let Some(r) = status_row {
            assert!(h.row(r).starts_with("s @box"), "{:?}", h.row(r));
        } else {
            assert!(!h.screen().contains("s @box"));
        }
    }
}

#[test]
fn letterbox_when_the_session_is_smaller_and_viewport_when_larger() {
    let mut h = H::new();
    h.push(Update::Size { cols: 40, rows: 10 });
    h.add_pane(1, 40, 10);
    h.push(fake::layout("w", vec![fake::tab(1, 1)], 0));
    h.poll();
    h.frame();
    assert!(h.row(0)[40..].chars().all(|c| c == '·'), "{:?}", h.row(0));
    assert!(h.row(12).chars().take(40).all(|c| c == '·'));
    let mut h = H::new();
    h.push(Update::Size {
        cols: 120,
        rows: 40,
    });
    h.add_pane(1, 120, 40);
    h.push(fake::layout("w", vec![fake::tab(1, 1)], 0));
    h.poll();
    h.frame();
    assert!(h.row(23).contains("[viewport]"), "{:?}", h.row(23));
}

// ---------------------------------------------------------------- prefix keys

#[test]
fn prefix_keys_dispatch_to_intents() {
    let mut h = H::session();
    let p2 = PaneId(2);
    let t1 = TabId(1);
    let cases: Vec<(&[u8], Cmd)> = vec![
        (b"\x02c", Cmd::NewTab),
        (b"\x02n", Cmd::GotoTab { tab: TabId(2) }),
        (b"\x02p", Cmd::GotoTab { tab: TabId(2) }),
        (b"\x022", Cmd::GotoTab { tab: TabId(2) }),
        (
            b"\x02%",
            Cmd::Split {
                pane: p2,
                axis: Axis::Horizontal,
            },
        ),
        (
            b"\x02\"",
            Cmd::Split {
                pane: p2,
                axis: Axis::Vertical,
            },
        ),
        (
            b"\x02\x1b[D",
            Cmd::FocusDirection {
                dir: Direction::Left,
            },
        ),
        (b"\x02o", Cmd::CyclePane { forward: true }),
        (b"\x02\x1b[1;5A", Cmd::ResizePane { dir: Direction::Up }),
        (b"\x02z", Cmd::ToggleZoom { tab: t1 }),
        (
            b"\x02x",
            Cmd::ClosePane {
                pane: p2,
                confirmed: false,
            },
        ),
        (
            b"\x02&",
            Cmd::CloseTab {
                tab: t1,
                confirmed: false,
            },
        ),
        (b"\x02b", Cmd::Park { pane: p2 }),
    ];
    for (keys, want) in cases {
        h.type_bytes(keys);
        assert_eq!(h.last_sent(), Some(want.clone()), "keys {keys:?}");
        assert!(!h.app.prefix_armed());
    }
    // Nothing reached the panes.
    assert!(h.panes[&2].take_written().is_empty());
}

#[test]
fn prefix_twice_sends_it_and_unbound_keys_do_nothing() {
    let mut h = H::session();
    h.type_bytes(b"\x02");
    assert!(h.app.prefix_armed());
    h.frame();
    assert!(
        h.row(23).contains("^B"),
        "prefix indicator: {:?}",
        h.row(23)
    );
    h.type_bytes(b"\x02");
    assert_eq!(h.panes[&2].take_written(), b"\x02");
    let before = h.sent().len();
    h.type_bytes(b"\x02Q");
    assert_eq!(h.sent().len(), before);
    assert!(h.panes[&2].take_written().is_empty());
}

#[test]
fn single_character_prefix_keys_are_case_sensitive() {
    // Legacy: `j` toggles the tray, `J` opens the restore picker.
    let mut h = H::session();
    h.type_bytes(b"\x02j");
    assert!(h.app.tray_shown());
    assert_eq!(h.last_sent(), Some(Cmd::ToggleTraySeen));
    h.type_bytes(b"\x02j");
    assert!(!h.app.tray_shown());
    h.type_bytes(b"\x02J");
    assert!(!h.app.tray_shown(), "no parked tasks: a message, no band");
    h.frame();
    assert!(h.row(23).contains("no parked tasks"), "{:?}", h.row(23));
    // Kitty encoding (flags 31): shift+j reports the shifted key `J`.
    let mut h = H::with(
        AppConfig::default(),
        OuterCaps {
            kitty_keyboard: true,
            ..caps()
        },
        80,
        24,
    );
    h.push(fake::layout("w", vec![fake::tab(1, 1)], 0));
    h.add_pane(1, 80, 23);
    h.poll();
    h.type_bytes(b"\x1b[98;5u\x1b[106:74;2;74u");
    assert!(!h.app.tray_shown());
    h.frame();
    assert!(h.row(23).contains("no parked tasks"));
    h.type_bytes(b"\x1b[98;5u\x1b[106;1;106u");
    assert!(h.app.tray_shown());
}

/// Broken, this shows a pane or tab in which something runs closed
/// without the question, the old yes/no question asked instead of detach
/// or close, a detach that closes, or a cancel that sends anything.
#[test]
fn closing_a_busy_pane_or_tab_asks_detach_or_close() {
    let mut h = H::session();
    h.s().moves = true;
    h.type_bytes(b"\x02x");
    h.s()
        .reply_last(Outcome::NeedsConfirm("vim is running.".into()));
    h.poll();
    h.frame();
    assert!(
        h.row(23)
            .contains("vim is running. Detach or close? (d/c, Esc cancels)"),
        "{:?}",
        h.row(23)
    );
    h.type_bytes(b"q");
    h.type_bytes(b"y");
    assert_eq!(h.sent().len(), 1, "other keys wait, y among them");
    h.type_bytes(b"c");
    assert_eq!(
        h.last_sent(),
        Some(Cmd::ClosePane {
            pane: PaneId(2),
            confirmed: true
        })
    );
    // Detach: the pane leaves as a session of its own; nothing is closed.
    h.type_bytes(b"\x02x");
    h.s().reply_last(Outcome::NeedsConfirm("x".into()));
    h.poll();
    h.type_bytes(b"d");
    assert_eq!(h.sent().len(), 3);
    assert_eq!(h.s().pane_detaches, vec![(PaneId(2), None)]);
    // Esc cancels: nothing more is sent or asked.
    h.type_bytes(b"\x02x");
    h.s().reply_last(Outcome::NeedsConfirm("x".into()));
    h.poll();
    h.type_bytes(b"\x1b");
    assert_eq!(h.sent().len(), 4);
    assert_eq!(h.s().pane_detaches.len(), 1);
    // A tab leaves under a name after this session's.
    h.type_bytes(b"\x02&");
    h.s()
        .reply_last(Outcome::NeedsConfirm("2 programs run.".into()));
    h.poll();
    h.type_bytes(b"d");
    assert_eq!(h.s().tab_detaches, vec![(TabId(1), "work".to_owned())]);
    h.push(Update::TabDetached(MoveAnswer::Done {
        name: "work-1".into(),
    }));
    h.poll();
    h.frame();
    assert!(
        h.row(23).contains("Detached as 'work-1'."),
        "{:?}",
        h.row(23)
    );
}

/// Broken, this shows an idle pane asked about (the daemon asked nothing,
/// so the close goes through as before).
#[test]
fn closing_an_idle_pane_asks_nothing() {
    let mut h = H::session();
    h.type_bytes(b"\x02x");
    h.s().reply_last(Outcome::Applied);
    h.poll();
    h.frame();
    assert!(!h.row(23).contains("Detach or close"), "{:?}", h.row(23));
    assert_eq!(h.sent().len(), 1);
}

#[test]
fn a_client_that_is_no_admin_is_told_so_instead_of_asked_for_a_name() {
    let mut h = H::session();
    h.s().no_admin = true;
    h.type_bytes(b"\x02$");
    h.frame();
    assert!(
        h.row(23).contains(super::state::NOT_ADMIN_RENAME),
        "{:?}",
        h.row(23)
    );
    // No prompt is open: what is typed next goes to the program, and
    // nothing was sent to the daemon.
    h.type_bytes(b"prod-2\r");
    assert!(h.sent().is_empty(), "{:?}", h.sent());
    // A tab is still this client's to rename.
    h.type_bytes(b"\x02,logs\r");
    assert_eq!(
        h.last_sent(),
        Some(Cmd::RenameTab {
            tab: TabId(1),
            name: Some("logs".into())
        })
    );
}

#[test]
fn rename_prompts_take_the_status_line() {
    let mut h = H::session();
    h.type_bytes(b"\x02,");
    h.frame();
    assert!(h.row(23).starts_with("rename tab:"), "{:?}", h.row(23));
    h.type_bytes(b"logs\r");
    assert_eq!(
        h.last_sent(),
        Some(Cmd::RenameTab {
            tab: TabId(1),
            name: Some("logs".into())
        })
    );
    h.type_bytes(b"\x02$");
    h.type_bytes(b"\x15bad name\r");
    assert_ne!(
        h.last_sent(),
        Some(Cmd::RenameSession {
            name: "bad name".into()
        })
    );
    h.type_bytes(b"\x02$\x15prod-2\r");
    assert_eq!(
        h.last_sent(),
        Some(Cmd::RenameSession {
            name: "prod-2".into()
        })
    );
    // Escape cancels.
    h.type_bytes(b"\x02,abc\x1b");
    assert_eq!(h.sent().len(), 2);
}

#[test]
fn monitors_jobs_and_palette() {
    let mut h = H::session();
    h.type_bytes(b"\x02M");
    assert_eq!(
        h.last_sent(),
        Some(Cmd::SetMonitor {
            pane: PaneId(2),
            activity: true,
            silence_s: 0
        })
    );
    h.type_bytes(b"\x02S\x1530\r");
    assert_eq!(
        h.last_sent(),
        Some(Cmd::SetMonitor {
            pane: PaneId(2),
            activity: false,
            silence_s: 30
        })
    );
    h.push(Update::Meta {
        pane: PaneId(2),
        jobs: vec![
            ViewJob {
                number: 1,
                running: false,
                stopped: true,
                command: "vim".into(),
            },
            ViewJob {
                number: 2,
                running: true,
                stopped: false,
                command: "make".into(),
            },
        ],
    });
    h.poll();
    h.frame();
    assert!(
        h.row(23).contains("silence monitor: 30 s"),
        "{:?}",
        h.row(23)
    );
    // The message goes after a few seconds.
    h.now += Duration::from_secs(4);
    h.frame();
    assert!(h.row(23).contains("jobs 2"), "{:?}", h.row(23));
    h.type_bytes(b"\x02g2\r");
    assert_eq!(
        h.last_sent(),
        Some(Cmd::Job {
            pane: PaneId(2),
            number: 2,
            background: false
        })
    );
    h.type_bytes(b"\x02:spr\r");
    assert_eq!(
        h.last_sent(),
        Some(Cmd::Split {
            pane: PaneId(2),
            axis: Axis::Horizontal
        })
    );
}

#[test]
fn help_and_redraw() {
    let mut h = H::session();
    h.type_bytes(b"\x02?");
    h.frame();
    assert!(h.screen().contains("d detach"), "{}", h.screen());
    h.type_bytes(b"x");
    h.frame();
    assert!(!h.screen().contains("d detach"));
    h.type_bytes(b"\x02r");
    assert!(h.app.take_redraw_request());
    assert!(!h.frame().is_empty(), "full repaint");
}

/// The outer terminal answered the version query as this product does.
fn own_terminal() -> OuterCaps {
    OuterCaps {
        version: Some(format!("{}(1.2.3)", crabitty_brand::BINARY_NAME)),
        ..caps()
    }
}

#[test]
fn the_window_key_is_asked_for_only_in_this_products_terminal() {
    // No answer to the version query, another terminal, and a name that
    // only starts like this product's: the link is not even asked.
    for version in [
        None,
        Some("kitty(0.40.1)".to_owned()),
        Some(format!("{}-like(1.2.3)", crabitty_brand::BINARY_NAME)),
        Some(crabitty_brand::BINARY_NAME.to_owned()),
    ] {
        let mut h = H::session_in(OuterCaps {
            version: version.clone(),
            ..caps()
        });
        assert_eq!(h.s().offers, 0, "{version:?}");
        h.type_bytes(b"\x02w");
        h.frame();
        assert_eq!(h.s().opens, 0, "{version:?}");
        assert!(
            h.row(23)
                .contains("this session cannot be opened as a window from here"),
            "{version:?}: {:?}",
            h.row(23)
        );
        assert!(h.app.exit().is_none());
        h.type_bytes(b"\x02?");
        h.frame();
        assert!(h.screen().contains("d detach"), "{}", h.screen());
        assert!(!h.screen().contains("open_as_window"), "{}", h.screen());
    }
}

#[test]
fn the_window_key_waits_for_the_links_offer() {
    let mut h = H::session_in(own_terminal());
    assert_eq!(h.s().offers, 1, "asked once at the start");
    // Not answered yet, and then answered no: the key does nothing and is
    // not listed.
    for answer in [None, Some(false)] {
        if let Some(a) = answer {
            h.push(Update::WindowOffer(a));
            h.poll();
        }
        h.type_bytes(b"\x02w");
        h.frame();
        assert_eq!(h.s().opens, 0, "{answer:?}");
        assert!(
            h.row(23).contains("cannot be opened as a window"),
            "{answer:?}: {:?}",
            h.row(23)
        );
        h.type_bytes(b"\x02?");
        h.frame();
        assert!(!h.screen().contains("open_as_window"), "{}", h.screen());
        h.type_bytes(b"x");
    }
    assert!(h.app.exit().is_none());
    assert!(!h.s().detached);
    assert_eq!(h.s().offers, 1);
}

#[test]
fn the_window_key_opens_the_window_and_detaches() {
    let mut h = H::session_in(own_terminal());
    h.push(Update::WindowOffer(true));
    h.poll();
    h.type_bytes(b"\x02?");
    h.frame();
    assert!(h.screen().contains("w open_as_window"), "{}", h.screen());
    h.type_bytes(b"x");
    h.type_bytes(b"\x02w");
    h.frame();
    assert_eq!(h.s().opens, 1);
    assert!(
        h.row(23).contains("opening this session in a window"),
        "{:?}",
        h.row(23)
    );
    // Still attached until the request is accepted; a second press does
    // not ask twice.
    assert!(h.app.exit().is_none());
    assert!(!h.s().detached);
    h.type_bytes(b"\x02w");
    assert_eq!(h.s().opens, 1);
    h.push(Update::WindowOpened(Ok(())));
    h.poll();
    assert_eq!(h.app.exit(), Some(&Exit::Detached));
    assert!(h.s().detached);
}

#[test]
fn a_window_that_was_not_opened_keeps_the_client_attached() {
    let mut h = H::session_in(own_terminal());
    h.push(Update::WindowOffer(true));
    h.poll();
    h.type_bytes(b"\x02w");
    h.push(Update::WindowOpened(Err("nothing answered".into())));
    h.poll();
    h.frame();
    assert!(
        h.row(23)
            .contains("the window was not opened: nothing answered"),
        "{:?}",
        h.row(23)
    );
    assert!(h.app.exit().is_none());
    assert!(!h.s().detached);
    // The key works again afterwards.
    h.type_bytes(b"\x02w");
    assert_eq!(h.s().opens, 2);
    h.push(Update::WindowOpened(Ok(())));
    h.poll();
    assert_eq!(h.app.exit(), Some(&Exit::Detached));
}

#[test]
fn an_answer_nobody_asked_for_does_not_detach() {
    let mut h = H::session_in(own_terminal());
    h.push(Update::WindowOffer(true));
    h.push(Update::WindowOpened(Ok(())));
    h.poll();
    assert!(h.app.exit().is_none());
    assert!(!h.s().detached);
    assert_eq!(h.s().opens, 0);
}

#[test]
fn the_window_key_can_be_bound_to_another_key() {
    let mut cfg = crabitty_config::Config::default();
    cfg.client.prefix_keys.insert(
        "W".into(),
        crabitty_config::remote::ClientAction::parse("open_as_window").unwrap(),
    );
    cfg.client.prefix_keys.insert(
        "w".into(),
        crabitty_config::remote::ClientAction::parse("none").unwrap(),
    );
    let (cfg, warnings) = AppConfig::from_config(&cfg, &own_terminal());
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut h = H::with(cfg, own_terminal(), 80, 24);
    h.push(Update::WindowOffer(true));
    h.poll();
    h.type_bytes(b"\x02w");
    assert_eq!(h.s().opens, 0);
    h.type_bytes(b"\x02W");
    assert_eq!(h.s().opens, 1);
}

#[test]
fn detach_ends_the_client_and_keeps_the_session() {
    let mut h = H::session();
    h.type_bytes(b"\x02d");
    assert_eq!(h.app.exit(), Some(&Exit::Detached));
    assert!(h.s().detached);
    assert_eq!(Exit::Detached.code(), 0);
}

#[test]
fn session_end_and_closed_links_end_the_client() {
    let mut h = H::session();
    h.push(Update::Ended(Some(3)));
    h.poll();
    assert_eq!(h.app.exit(), Some(&Exit::SessionEnded(Some(3))));
    assert_eq!(Exit::SessionEnded(Some(3)).code(), 3);
    let mut h = H::session();
    h.push(Update::Connection(ConnectionState::Closed("kicked".into())));
    h.poll();
    assert_eq!(h.app.exit(), Some(&Exit::Closed("kicked".into())));
}

/// I2c regression: `detach -s` (or another client's `attach -d`) ended the
/// client with status 1 as a closed link; it is a detach (spec 8.4: 0).
#[test]
fn a_detach_by_the_daemon_exits_as_a_detach() {
    let mut h = H::session();
    h.push(Update::Detached { by_other: true });
    h.push(Update::Connection(ConnectionState::Closed(
        "detached by another client".into(),
    )));
    h.poll();
    assert_eq!(h.app.exit(), Some(&Exit::Detached));
    assert_eq!(h.app.exit().map(Exit::code), Some(0));
}

/// A client of another account's session leaves with a sentence that
/// names who ended its access; the owner's own client, detached the same
/// way, says nothing.
#[test]
fn a_guest_whose_access_ended_says_who_ended_it() {
    let mut h = H::session();
    h.s().guest_of = Some("alex".into());
    h.push(Update::Detached { by_other: true });
    h.push(Update::Connection(ConnectionState::Closed(
        "detached by another client".into(),
    )));
    h.poll();
    let said = "alex disconnected you from this session or changed your access to it.".to_owned();
    assert_eq!(h.app.exit(), Some(&Exit::Removed(said.clone())));
    assert_eq!(h.app.exit().map(Exit::code), Some(0));
    assert_eq!(h.app.exit().and_then(Exit::message), Some(said));
    // Its own detach is a plain detach.
    let mut h = H::session();
    h.s().guest_of = Some("alex".into());
    h.push(Update::Detached { by_other: false });
    h.push(Update::Connection(ConnectionState::Closed(
        "detached".into(),
    )));
    h.poll();
    assert_eq!(h.app.exit(), Some(&Exit::Detached));
}

fn member(client: u64, who: RosterWho, label: &str, role: Role, me: bool) -> RosterMember {
    RosterMember {
        client,
        me,
        who,
        label: label.into(),
        role,
        focused: None,
        typing: false,
    }
}

#[test]
fn the_status_line_says_who_else_is_attached() {
    let mut h = H::session();
    let owner = member(1, RosterWho::Owner, "alex", Role::ReadWrite, true);
    // Alone: nothing.
    h.push(Update::Roster(vec![owner.clone()]));
    h.poll();
    h.frame();
    assert!(!h.row(23).contains("[shared"), "{:?}", h.row(23));
    // Another account watches.
    h.push(Update::Roster(vec![
        owner.clone(),
        member(2, RosterWho::Account, "dana", Role::ReadOnly, false),
    ]));
    h.poll();
    h.frame();
    assert!(h.row(23).contains("[shared: dana]"), "{:?}", h.row(23));
    // And the owner's phone is not another account.
    h.push(Update::Roster(vec![
        owner,
        member(2, RosterWho::Account, "dana", Role::ReadOnly, false),
        member(3, RosterWho::Device, "alex", Role::ReadWrite, false),
        member(4, RosterWho::Account, "sam", Role::ReadWrite, false),
    ]));
    h.poll();
    h.frame();
    assert!(h.row(23).contains("[shared rw: 2]"), "{:?}", h.row(23));
    // A guest's own client says whose session it is, and not read-only.
    let mut h = H::session();
    h.s().guest_of = Some("alex".into());
    h.push(Update::Roster(vec![member(
        9,
        RosterWho::Account,
        "dana",
        Role::ReadOnly,
        true,
    )]));
    h.poll();
    h.frame();
    assert!(h.row(23).contains("[alex: watching]"), "{:?}", h.row(23));
    assert!(!h.row(23).contains("read-only"), "{:?}", h.row(23));
}

// ---------------------------------------------------------------- forwarding

#[test]
fn keys_and_pastes_are_encoded_for_the_focused_pane() {
    let mut h = H::session();
    h.type_bytes(b"ls\r");
    assert_eq!(h.panes[&2].take_written(), b"ls\r");
    // The pane asked for application cursor keys and bracketed paste.
    h.panes[&2].feed(b"\x1b[?1h\x1b[?2004h");
    h.type_bytes(b"\x1b[A");
    assert_eq!(h.panes[&2].take_written(), b"\x1bOA");
    h.type_bytes(b"\x1b[200~pasted\x1b[201~");
    assert_eq!(h.panes[&2].take_written(), b"\x1b[200~pasted\x1b[201~");
    assert!(h.panes[&1].take_written().is_empty());
}

#[test]
fn direct_bindings_work_without_the_prefix() {
    let cfg = AppConfig {
        direct: vec![(
            crabitty_core::keybind::Chord::parse("ctrl+shift+z").unwrap(),
            "toggle_zoom".into(),
        )],
        ..AppConfig::default()
    };
    let mut h = H::with(
        cfg,
        OuterCaps {
            kitty_keyboard: true,
            ..caps()
        },
        80,
        24,
    );
    h.push(fake::layout("w", vec![fake::tab(1, 1)], 0));
    h.add_pane(1, 80, 23);
    h.poll();
    h.type_bytes(b"\x1b[122;6u");
    assert_eq!(h.last_sent(), Some(Cmd::ToggleZoom { tab: TabId(1) }));
    assert!(h.panes[&1].take_written().is_empty());
    // Ctrl+Z alone is the program's.
    h.type_bytes(b"\x1b[122;5u");
    assert!(!h.panes[&1].take_written().is_empty());
}

// ---------------------------------------------------------------- mouse

fn sgr(b: u8, col: u16, row: u16, press: bool) -> Vec<u8> {
    format!(
        "\x1b[<{b};{};{}{}",
        col + 1,
        row + 1,
        if press { 'M' } else { 'm' }
    )
    .into_bytes()
}

/// The two panes of tab 1 in [`H::session`]: pane 1 left, pane 2 right,
/// as `[x, y, cols, rows]`.
fn split_rects() -> ([u32; 4], [u32; 4]) {
    let l = fake::split_tab(1, 1, 2, 80, 23)
        .tree
        .layout([0, 0, 80, 23], &CELL_PARAMS);
    let r1 = l.panes.iter().find(|(p, _)| *p == PaneId(1)).unwrap().1;
    let r2 = l.panes.iter().find(|(p, _)| *p == PaneId(2)).unwrap().1;
    (r1, r2)
}

/// The daemon's document after the focus moved to `pane` in tab 1.
fn focus_on(h: &mut H, pane: u64) {
    let mut t1 = fake::split_tab(1, 1, 2, 80, 23);
    t1.tree.focus(PaneId(pane)).expect("a pane of tab 1");
    h.push(fake::layout("work", vec![t1, fake::tab(2, 3)], 0));
    h.poll();
    h.frame();
}

/// How many focus changes were sent for `pane`.
fn focus_sent(h: &H, pane: u64) -> usize {
    h.sent()
        .iter()
        .filter(|c| **c == Cmd::FocusPane { pane: PaneId(pane) })
        .count()
}

/// A move of the pointer with no button held (SGR, any-event tracking).
fn motion(col: u16, row: u16) -> Vec<u8> {
    sgr(35, col, row, true)
}

#[test]
fn mouse_focuses_forwards_switches_tabs_and_drags_dividers() {
    // Broken, this shows the press that focuses a pane swallowed (the
    // program never sees it or its release), more than one focus change
    // for one press, or the status line and dividers no longer reached.
    let mut h = H::session();
    // A press in pane 1 (not focused) focuses it and reaches its program,
    // and so does its release.
    h.panes[&1].feed(b"\x1b[?1000h\x1b[?1006h");
    h.type_bytes(&sgr(0, 2, 2, true));
    assert_eq!(h.last_sent(), Some(Cmd::FocusPane { pane: PaneId(1) }));
    assert_eq!(h.panes[&1].take_written(), b"\x1b[<0;3;3M");
    h.type_bytes(&sgr(0, 2, 2, false));
    assert_eq!(h.panes[&1].take_written(), b"\x1b[<0;3;3m");
    assert_eq!(focus_sent(&h, 1), 1);
    assert!(h.panes[&2].take_written().is_empty());
    // A press in the focused pane that asked for mouse reports is
    // forwarded with pane-relative coordinates.
    h.panes[&2].feed(b"\x1b[?1000h\x1b[?1006h");
    let l = fake::split_tab(1, 1, 2, 80, 23)
        .tree
        .layout([0, 0, 80, 23], &CELL_PARAMS);
    let r2 = l.panes[1].1;
    h.type_bytes(&sgr(0, r2[0] as u16 + 3, 4, true));
    assert_eq!(h.panes[&2].take_written(), b"\x1b[<0;4;5M");
    h.type_bytes(&sgr(0, r2[0] as u16 + 3, 4, false));
    assert_eq!(h.panes[&2].take_written(), b"\x1b[<0;4;5m");
    // A click on the second tab in the status line.
    h.frame();
    let status = h.row(23);
    let col = status.find("2:").unwrap() as u16;
    h.type_bytes(&sgr(0, col, 23, true));
    assert_eq!(h.last_sent(), Some(Cmd::GotoTab { tab: TabId(2) }));
    h.type_bytes(&sgr(0, col, 23, false));
    // Dragging the divider.
    let div = l.dividers[0].1;
    h.type_bytes(&sgr(0, div[0] as u16, 5, true));
    h.type_bytes(&sgr(32, 30, 5, true));
    assert_eq!(
        h.last_sent(),
        Some(Cmd::DragDivider {
            tab: TabId(1),
            path: vec![],
            pos: 30
        })
    );
    h.type_bytes(&sgr(0, 30, 5, false));
}

#[test]
fn wheel_scrolls_into_copy_mode_and_back() {
    let mut h = H::session();
    for i in 0..60 {
        h.panes[&2].feed(format!("line {i}\r\n").as_bytes());
    }
    let l = fake::split_tab(1, 1, 2, 80, 23)
        .tree
        .layout([0, 0, 80, 23], &CELL_PARAMS);
    let x = l.panes[1].1[0] as u16 + 1;
    h.type_bytes(&sgr(64, x, 3, true));
    assert!(h.app.in_copy_mode());
    h.frame();
    assert!(h.row(23).contains("COPY"));
    h.type_bytes(&sgr(65, x, 3, true));
    assert!(!h.app.in_copy_mode(), "back at the bottom");
    // A pane on the alternate screen with alternate scroll gets arrows.
    h.panes[&2].feed(b"\x1b[?1049h\x1b[?1007h");
    h.type_bytes(&sgr(64, x, 3, true));
    assert_eq!(h.panes[&2].take_written(), b"\x1b[A\x1b[A\x1b[A");
}

#[test]
fn mouse_drag_selects_and_copies_on_release() {
    let mut h = H::session();
    h.panes[&2].feed(b"hello world");
    let l = fake::split_tab(1, 1, 2, 80, 23)
        .tree
        .layout([0, 0, 80, 23], &CELL_PARAMS);
    let x = l.panes[1].1[0] as u16;
    h.type_bytes(&sgr(0, x, 0, true));
    h.type_bytes(&sgr(32, x + 4, 0, true));
    h.type_bytes(&sgr(0, x + 4, 0, false));
    assert!(!h.app.in_copy_mode());
    let out = String::from_utf8_lossy(&h.frame()).into_owned();
    assert!(out.contains("\x1b]52;c;aGVsbG8=\x1b\\"), "{out:?}");
    let copied = h
        .outer
        .drain_events()
        .any(|e| matches!(e, Event::ClipboardWrite { .. }));
    assert!(copied);
}

/// What the client wrote to the outer terminal in `out`, as text.
fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

#[test]
fn a_drag_in_another_pane_selects_there_at_once() {
    // Broken, this shows the first press in a pane without the focus only
    // focusing it (a second drag needed to select), the selection made in
    // the focused pane instead, more than one focus change for the drag,
    // or the release copying nothing because the document with the new
    // focus arrived in between.
    for document_first in [false, true] {
        let mut h = H::session();
        h.panes[&1].feed(b"hello world");
        h.panes[&2].feed(b"other side");
        h.type_bytes(&sgr(0, 0, 0, true));
        assert_eq!(focus_sent(&h, 1), 1);
        assert!(h.app.in_copy_mode(), "the press selects at once");
        h.type_bytes(&sgr(32, 4, 0, true));
        if document_first {
            focus_on(&mut h, 1);
            assert!(h.app.in_copy_mode(), "copy mode survives the focus");
        }
        h.type_bytes(&sgr(0, 4, 0, false));
        assert!(!h.app.in_copy_mode());
        let out = text(&h.frame());
        assert!(out.contains("\x1b]52;c;aGVsbG8=\x1b\\"), "{out:?}");
        assert_eq!(focus_sent(&h, 1), 1, "one focus change for the drag");
        assert!(h.panes[&1].take_written().is_empty());
        assert!(h.panes[&2].take_written().is_empty());
    }
}

#[test]
fn a_press_in_another_pane_replaces_copy_mode_of_the_focused_pane() {
    // Broken, this shows copy mode of the focused pane kept while the
    // press in another pane writes that pane's coordinates into it: the
    // selection and the copy come from the wrong pane, or nothing is
    // selected at all.
    let mut h = H::session();
    h.panes[&1].feed(b"left text");
    for i in 0..40 {
        h.panes[&2].feed(format!("row {i}\r\n").as_bytes());
    }
    h.type_bytes(b"\x02[");
    assert!(h.app.in_copy_mode());
    h.type_bytes(&sgr(0, 0, 0, true));
    h.type_bytes(&sgr(32, 3, 0, true));
    h.type_bytes(&sgr(0, 3, 0, false));
    let out = text(&h.frame());
    // "left" in base64.
    assert!(out.contains("\x1b]52;c;bGVmdA==\x1b\\"), "{out:?}");
    assert_eq!(focus_sent(&h, 1), 1);
    assert!(h.panes[&1].take_written().is_empty());
    assert!(h.panes[&2].take_written().is_empty());
}

#[test]
fn the_release_copies_from_the_pane_the_drag_began_in() {
    // Broken, this shows the release over another pane (or over the
    // status line) reading that pane's text with the first pane's
    // selection, or a selection that never ends because its release was
    // not in a pane.
    let (_, r2) = split_rects();
    let x = r2[0] as u16;
    for (col, row) in [(2, 0), (x + 4, 23)] {
        let mut h = H::session();
        h.panes[&2].feed(b"hello world");
        h.panes[&1].feed(b"other text");
        h.type_bytes(&sgr(0, x, 0, true));
        h.type_bytes(&sgr(32, x + 4, 0, true));
        h.type_bytes(&sgr(0, col, row, false));
        assert!(!h.app.in_copy_mode(), "released at {col},{row}");
        let out = text(&h.frame());
        assert!(out.contains("\x1b]52;c;aGVsbG8=\x1b\\"), "{out:?}");
        // "other" in base64.
        assert!(!out.contains("b3RoZXI"), "{out:?}");
        assert_eq!(focus_sent(&h, 1), 0);
    }
}

#[test]
fn a_press_for_a_program_in_another_pane_reaches_it_with_its_drag_and_release() {
    // Broken, this shows the program's press swallowed by the focus
    // change, its drag or release sent to the pane under the pointer (a
    // program there sees a release it never had a press for), or the
    // first program never told that its button went up.
    let (r1, r2) = split_rects();
    let mut h = H::session();
    h.panes[&1].feed(b"\x1b[?1002h\x1b[?1006h");
    h.panes[&2].feed(b"\x1b[?1002h\x1b[?1006h");
    h.type_bytes(&sgr(0, 3, 3, true));
    assert_eq!(h.panes[&1].take_written(), b"\x1b[<0;4;4M");
    assert_eq!(focus_sent(&h, 1), 1);
    // The drag goes on over pane 2: pane 1 gets it at its edge.
    let over = r2[0] as u16 + 5;
    let edge = r1[2];
    h.type_bytes(&sgr(32, over, 3, true));
    assert_eq!(
        text(&h.panes[&1].take_written()),
        format!("\x1b[<32;{edge};4M")
    );
    h.type_bytes(&sgr(0, over, 3, false));
    assert_eq!(
        text(&h.panes[&1].take_written()),
        format!("\x1b[<0;{edge};4m")
    );
    assert!(h.panes[&2].take_written().is_empty());
    // The document with the new focus changes nothing of it.
    focus_on(&mut h, 1);
    assert_eq!(focus_sent(&h, 1), 1);
}

#[test]
fn motion_is_not_reported_to_a_pane_without_the_focus() {
    // Broken, this shows a program in a pane without the focus told of
    // every pointer move over it (or of a release whose press was
    // elsewhere), as if it had the focus.
    let (_, r2) = split_rects();
    let mut h = H::session();
    h.panes[&1].feed(b"\x1b[?1003h\x1b[?1006h");
    h.panes[&2].feed(b"\x1b[?1003h\x1b[?1006h");
    h.frame();
    h.type_bytes(&motion(2, 2));
    h.type_bytes(&motion(3, 2));
    h.type_bytes(&sgr(0, 3, 2, false));
    assert!(h.panes[&1].take_written().is_empty());
    assert!(
        h.sent().is_empty(),
        "focus does not follow the pointer here"
    );
    // The focused pane that asked for every move gets them.
    let x = r2[0] as u16 + 2;
    h.type_bytes(&motion(x, 2));
    assert_eq!(h.panes[&2].take_written(), b"\x1b[<35;3;3M");
}

#[test]
fn the_wheel_over_another_pane_on_the_alternate_screen_scrolls_that_pane() {
    // Broken, this shows the arrows of the wheel over a pane without the
    // focus sent to the focused pane, whose program then moves instead.
    let mut h = H::session();
    h.panes[&1].feed(b"\x1b[?1049h\x1b[?1007h");
    h.type_bytes(&sgr(64, 3, 3, true));
    assert_eq!(h.panes[&1].take_written(), b"\x1b[A\x1b[A\x1b[A");
    assert!(h.panes[&2].take_written().is_empty());
    assert_eq!(focus_sent(&h, 1), 0, "the wheel does not focus");
}

#[test]
fn every_pointer_move_is_asked_for_only_while_focus_follows_it() {
    // Broken, this shows the outer terminal left reporting every pointer
    // move when nothing needs it (the setting off, one pane, the outer
    // terminal without the focus), never asked for it, or not given it
    // back on leaving.
    let mut h = H::session_following();
    assert!(text(&h.out).contains("\x1b[?1003h"), "two panes: asked for");
    // The second tab has one pane.
    h.push(fake::layout(
        "work",
        vec![fake::split_tab(1, 1, 2, 80, 23), fake::tab(2, 3)],
        1,
    ));
    h.poll();
    assert!(text(&h.frame()).contains("\x1b[?1003l\x1b[?1002h"));
    h.push(fake::layout(
        "work",
        vec![fake::split_tab(1, 1, 2, 80, 23), fake::tab(2, 3)],
        0,
    ));
    h.poll();
    assert!(text(&h.frame()).contains("\x1b[?1003h"));
    // The outer terminal loses the focus, then has it again.
    h.type_bytes(b"\x1b[O");
    assert!(text(&h.frame()).contains("\x1b[?1003l\x1b[?1002h"));
    h.type_bytes(b"\x1b[I");
    assert!(text(&h.frame()).contains("\x1b[?1003h"));
    // The History screen covers the panes.
    h.type_bytes(b"\x02h");
    assert!(h.app.history_open());
    assert!(text(&h.frame()).contains("\x1b[?1003l\x1b[?1002h"));
    h.type_bytes(b"\x02h");
    assert!(!h.app.history_open());
    assert!(text(&h.frame()).contains("\x1b[?1003h"));
    // Turned off in the file: given back at the next frame.
    h.reload("[client]\nfocus_follows_mouse = false\n");
    assert!(text(&h.frame()).contains("\x1b[?1003l\x1b[?1002h"));
    // Turned on again.
    h.reload("[client]\nfocus_follows_mouse = true\n");
    assert!(text(&h.frame()).contains("\x1b[?1003h"));
    // Leaving (detach, exit, a panic) gives every mouse mode back.
    let leave = text(&super::term::leave_bytes(&caps()));
    assert!(leave.contains("\x1b[?1003l"), "{leave:?}");
    // Off, the client never asks for it while no pane does.
    let mut h = H::session();
    assert!(!text(&h.out).contains("\x1b[?1003h"));
    h.frame();
    assert!(!text(&h.out).contains("\x1b[?1003h"));
}

#[test]
fn pointer_focus_needs_a_new_cell_and_no_button() {
    // Broken, this shows the focus taken by the first report (which only
    // places the pointer), by a report in the same cell, or during a drag
    // with a button held, or not taken by a real move.
    let mut h = H::session_following();
    h.type_bytes(&motion(2, 2));
    h.type_bytes(&motion(2, 2));
    assert_eq!(focus_sent(&h, 1), 0, "the first report only places it");
    h.type_bytes(&sgr(32, 3, 2, true));
    assert_eq!(focus_sent(&h, 1), 0, "a button is held");
    h.type_bytes(&motion(4, 2));
    assert_eq!(h.last_sent(), Some(Cmd::FocusPane { pane: PaneId(1) }));
    assert_eq!(focus_sent(&h, 1), 1);
    assert!(h.panes[&1].take_written().is_empty());
}

#[test]
fn a_still_pointer_does_not_undo_a_focus_change_by_key() {
    // Broken, this shows the pane under a pointer that did not move (or
    // moved one cell) taking the focus back right after a key moved it,
    // or a pointer that travelled two cells kept from taking it.
    let (_, r2) = split_rects();
    let x = r2[0] as u16 + 5;
    let mut h = H::session_following();
    h.type_bytes(&motion(x, 3));
    h.type_bytes(&motion(x + 1, 3));
    // A key moves the focus to pane 1 (the daemon's document).
    h.type_bytes(b"\x02\x1b[D");
    assert_eq!(
        h.last_sent(),
        Some(Cmd::FocusDirection {
            dir: Direction::Left
        })
    );
    focus_on(&mut h, 1);
    // The same cell: no.
    h.type_bytes(&motion(x + 1, 3));
    // One cell: no.
    h.type_bytes(&motion(x + 2, 4));
    h.type_bytes(&motion(x + 1, 4));
    assert_eq!(focus_sent(&h, 2), 0);
    // Two cells from where it rested: yes.
    h.type_bytes(&motion(x + 1, 5));
    assert_eq!(h.last_sent(), Some(Cmd::FocusPane { pane: PaneId(2) }));
    assert_eq!(focus_sent(&h, 2), 1);
}

#[test]
fn the_pointer_sends_one_focus_change_per_pane() {
    // Broken, this shows a focus change sent for every pointer report
    // until the daemon's document arrives, one never sent again after it
    // was lost, or a refused one that says something.
    let (_, r2) = split_rects();
    let mut h = H::session_following();
    h.type_bytes(&motion(2, 2));
    h.type_bytes(&motion(3, 2));
    h.type_bytes(&motion(4, 2));
    h.type_bytes(&motion(5, 3));
    assert_eq!(focus_sent(&h, 1), 1);
    // Over the focused pane and back: still the one.
    h.type_bytes(&motion(r2[0] as u16 + 2, 3));
    h.type_bytes(&motion(6, 3));
    assert_eq!(focus_sent(&h, 1), 1);
    assert_eq!(focus_sent(&h, 2), 0);
    // Refused: nothing is said.
    h.s().reply_last(Outcome::Forbidden);
    h.poll();
    h.frame();
    assert!(!h.row(23).contains("not allowed"), "{:?}", h.row(23));
    // Not given within a second: asked again at the next move.
    h.type_bytes(&motion(7, 3));
    assert_eq!(focus_sent(&h, 1), 2, "the refusal ends the wait");
    h.now += Duration::from_millis(1100);
    h.type_bytes(&motion(8, 3));
    assert_eq!(focus_sent(&h, 1), 3, "a lost change is asked again");
    // Given: nothing more.
    focus_on(&mut h, 1);
    h.type_bytes(&motion(9, 3));
    h.type_bytes(&motion(10, 4));
    assert_eq!(focus_sent(&h, 1), 3);
}

#[test]
fn pointer_focus_waits_while_something_else_takes_the_pointer_or_the_keys() {
    // Broken, this shows the focus moved under copy mode, a prompt or the
    // key help, the History screen, a pending prefix, or while the outer
    // terminal has no focus, where the person is busy with something
    // else.
    let blocked: [(&str, &[u8], &[u8]); 5] = [
        ("copy mode", b"\x02[", b"q"),
        ("the key help", b"\x02?", b"\x1b"),
        ("the History screen", b"\x02h", b"\x02h"),
        ("a pending prefix", b"\x02", b"\x1b"),
        ("no outer focus", b"\x1b[O", b"\x1b[I"),
    ];
    for (what, open, close) in blocked {
        let mut h = H::session_following();
        h.type_bytes(&motion(2, 2));
        h.type_bytes(open);
        h.type_bytes(&motion(3, 2));
        h.type_bytes(&motion(4, 2));
        assert_eq!(focus_sent(&h, 1), 0, "{what}");
        h.type_bytes(close);
        h.type_bytes(&motion(5, 2));
        h.type_bytes(&motion(6, 2));
        assert_eq!(focus_sent(&h, 1), 1, "after {what}");
    }
    // One pane in the tab: nothing to move to.
    let mut h = H::session_following();
    h.push(fake::layout(
        "work",
        vec![fake::split_tab(1, 1, 2, 80, 23), fake::tab(2, 3)],
        1,
    ));
    h.poll();
    h.frame();
    h.type_bytes(&motion(2, 2));
    h.type_bytes(&motion(3, 2));
    assert!(h.sent().is_empty());
}

#[test]
fn a_program_on_button_event_mode_sees_no_motion_without_a_button() {
    // Broken, this shows a program that asked only for presses and drags
    // told of every pointer move because focus following the pointer
    // asked the outer terminal for all of them.
    let (_, r2) = split_rects();
    let x = r2[0] as u16 + 2;
    let mut h = H::session_following();
    h.panes[&2].feed(b"\x1b[?1002h\x1b[?1006h");
    h.frame();
    assert!(text(&h.out).contains("\x1b[?1003h"));
    h.type_bytes(&motion(x, 2));
    h.type_bytes(&motion(x + 1, 2));
    assert!(h.panes[&2].take_written().is_empty());
    // Its drags still reach it.
    h.type_bytes(&sgr(0, x + 1, 2, true));
    h.type_bytes(&sgr(32, x + 2, 2, true));
    h.type_bytes(&sgr(0, x + 2, 2, false));
    assert_eq!(
        h.panes[&2].take_written(),
        b"\x1b[<0;4;3M\x1b[<32;5;3M\x1b[<0;5;3m"
    );
    // A program on normal tracking likewise.
    h.panes[&2].feed(b"\x1b[?1000h");
    h.type_bytes(&motion(x + 3, 2));
    assert!(h.panes[&2].take_written().is_empty());
}

// ---------------------------------------------------------------- copy mode

#[test]
fn copy_mode_selects_copies_and_searches() {
    let mut h = H::session();
    for i in 0..40 {
        h.panes[&2].feed(format!("row {i}\r\n").as_bytes());
    }
    h.type_bytes(b"\x02[");
    assert!(h.app.in_copy_mode());
    // Keys go to copy mode, not to the pane.
    h.type_bytes(b"kkk");
    assert!(h.panes[&2].take_written().is_empty());
    h.type_bytes(b"/row 7\r");
    h.type_bytes(b"y");
    assert!(!h.app.in_copy_mode());
    let out = String::from_utf8_lossy(&h.frame()).into_owned();
    // "row 7" in base64.
    assert!(out.contains("\x1b]52;c;cm93IDc=\x1b\\"), "{out:?}");
    assert!(h.row(23).contains("copied 5 characters"));
    // `prefix /` opens copy mode with its search prompt.
    h.type_bytes(b"\x02/");
    assert!(h.app.in_copy_mode());
    h.frame();
    assert!(h.row(23).starts_with("search up:"), "{:?}", h.row(23));
    h.type_bytes(b"\x1b");
    h.type_bytes(b"q");
    assert!(!h.app.in_copy_mode());
}

#[test]
fn copy_mode_and_search_ask_the_daemon_for_history() {
    let mut h = H::session();
    for i in 0..40 {
        h.panes[&2].feed(format!("row {i}\r\n").as_bytes());
    }
    h.type_bytes(b"\x02[");
    h.type_bytes(b"k");
    {
        let s = h.s();
        let (pane, top) = *s.history.last().expect("copy mode asks");
        assert_eq!(pane, PaneId(2));
        assert!(top > 0, "the view's top row while scrolling");
    }
    // A search wants all of the history (spec 9.6).
    h.type_bytes(b"/row");
    assert_eq!(h.s().history.last(), Some(&(PaneId(2), 0)));
    h.type_bytes(b"\x1b");
    h.type_bytes(b"q");
    let n = h.s().history.len();
    h.type_bytes(b"x");
    assert_eq!(h.s().history.len(), n, "nothing asked outside copy mode");
}

#[test]
fn the_session_picker_switches_sessions() {
    let mut h = H::session();
    h.type_bytes(b"\x02s");
    assert_eq!(h.s().lists, 1);
    h.push(Update::Sessions(vec![
        "work".into(),
        "play".into(),
        "plan".into(),
    ]));
    h.poll();
    h.frame();
    assert!(
        h.row(23).contains("session (play, plan)"),
        "{:?}",
        h.row(23)
    );
    // Ambiguous, then unique.
    h.type_bytes(b"pl\r");
    h.frame();
    assert!(h.app.exit().is_none());
    h.type_bytes(b"\x02s");
    h.push(Update::Sessions(vec!["work".into(), "play".into()]));
    h.poll();
    h.frame();
    h.type_bytes(b"pla\r");
    assert_eq!(h.app.exit(), Some(&Exit::Switch("play".into())));
    assert!(h.s().detached);
}

#[test]
fn copy_without_osc52_says_clipboard_unavailable() {
    let mut h = H::with(
        AppConfig::default(),
        OuterCaps {
            osc52: false,
            ..caps()
        },
        80,
        24,
    );
    h.push(fake::layout("w", vec![fake::tab(1, 1)], 0));
    let p = h.add_pane(1, 80, 23);
    h.poll();
    p.feed(b"text");
    h.type_bytes(b"\x02[0v$y");
    h.frame();
    assert!(
        h.row(23).contains("clipboard unavailable"),
        "{:?}",
        h.row(23)
    );
}

// ---------------------------------------------------------------- tray

fn card(p: u64, title: &str, state: TaskState) -> ViewCard {
    ViewCard {
        pane: PaneId(p),
        from_tab: TabId(1),
        parked_ms: 0,
        started_ms: 0,
        state,
        bell: false,
        activity: false,
        unseen: true,
        title: title.into(),
    }
}

fn tray_session() -> H {
    let mut h = H::new();
    h.add_pane(1, 80, 23);
    let mut u = fake::layout("w", vec![fake::tab(1, 1)], 0);
    if let Update::Layout { layout, .. } = &mut u {
        layout.tray = vec![
            card(7, "make test", TaskState::Running),
            card(8, "sleep", TaskState::Done { exit: Some(0) }),
        ];
    }
    h.push(u);
    h.push(Update::TrayPreview {
        pane: PaneId(7),
        lines: vec!["compiling".into()],
    });
    h.poll();
    h.frame();
    h
}

#[test]
fn tray_band_summary_and_area() {
    let mut h = tray_session();
    assert!(
        h.row(23).contains("tray 2 (1 running, 1 done)"),
        "{:?}",
        h.row(23)
    );
    h.type_bytes(b"\x02j");
    h.frame();
    let screen = h.screen();
    assert!(screen.contains("[1] make test  running"), "{screen}");
    assert!(screen.contains("compiling"), "{screen}");
    assert!(screen.contains("[2] sleep  done (0)"), "{screen}");
    // The band's three rows are left out of the reported area (5.3).
    assert_eq!(h.s().areas.last(), Some(&(80, 20, (0, 0))));
    assert!(h.s().presence.last().is_some_and(|p| p.tray_expanded));
    // A click on a card restores it beside the focused pane.
    let row = (0..24).find(|r| h.row(*r).contains("[2] sleep")).unwrap();
    h.type_bytes(&sgr(0, 3, row, true));
    assert_eq!(
        h.last_sent(),
        Some(Cmd::RestoreParked {
            pane: PaneId(8),
            how: RestoreHow::Split
        })
    );
    // A right click dismisses.
    h.type_bytes(&sgr(2, 3, row, true));
    assert_eq!(h.last_sent(), Some(Cmd::DismissParked { pane: PaneId(8) }));
}

#[test]
fn restore_picker() {
    let mut h = tray_session();
    h.type_bytes(b"\x02J");
    assert!(h.app.tray_shown());
    h.frame();
    assert!(
        h.row(23).starts_with("restore which task?"),
        "{:?}",
        h.row(23)
    );
    h.type_bytes(b"\x1b[B\r");
    // `restore_parked` (prefix J) puts the task beside the focused pane.
    assert_eq!(
        h.last_sent(),
        Some(Cmd::RestoreParked {
            pane: PaneId(8),
            how: RestoreHow::Split
        })
    );
    assert!(!h.app.tray_shown());
}

#[test]
fn restore_here_swaps_and_restore_tab_opens_a_tab_from_the_palette() {
    for (id, how) in [
        ("restore_parked_here", RestoreHow::Replace),
        ("restore_parked_split", RestoreHow::Split),
        ("restore_parked_tab", RestoreHow::Tab),
    ] {
        let mut h = tray_session();
        h.app.run_action(id, h.now);
        h.frame();
        assert!(
            h.row(23).starts_with("restore which task?"),
            "{id}: {:?}",
            h.row(23)
        );
        h.type_bytes(b"\r");
        assert_eq!(
            h.last_sent(),
            Some(Cmd::RestoreParked {
                pane: PaneId(7),
                how
            }),
            "{id}"
        );
    }
}

// ---------------------------------------------------------------- link prompts

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

#[test]
fn askpass_during_the_alternate_screen_takes_the_status_line() {
    let mut h = H::session();
    let (broker, queue) = prompt_channel(Arc::new(NoWake));
    let asker = std::thread::spawn(move || {
        broker.ask(AskRequest {
            text: "user@host's password: ".into(),
            kind: AskKind::Text,
        })
    });
    let ticket = loop {
        if let Some(t) = queue.take() {
            break t;
        }
        std::thread::yield_now();
    };
    h.app.ask(ticket);
    h.type_bytes(b"hunter2");
    h.frame();
    let status = h.row(23);
    assert!(
        status.starts_with("ssh: user@host's password:"),
        "{status:?}"
    );
    assert!(!h.screen().contains("hunter2"), "secret input is hidden");
    assert!(
        h.panes[&2].take_written().is_empty(),
        "keys went to the prompt"
    );
    h.type_bytes(b"\r");
    assert_eq!(asker.join().unwrap(), Some("hunter2".into()));
    // A cancelled prompt answers nothing.
    let (broker, queue) = prompt_channel(Arc::new(NoWake));
    let asker = std::thread::spawn(move || {
        broker.ask(AskRequest {
            text: "Are you sure (yes/no/[fingerprint])? ".into(),
            kind: AskKind::Text,
        })
    });
    let ticket = loop {
        if let Some(t) = queue.take() {
            break t;
        }
        std::thread::yield_now();
    };
    h.app.ask(ticket);
    h.type_bytes(b"ye");
    h.frame();
    assert!(
        h.row(23).contains("(yes/no/[fingerprint])? ye"),
        "host keys are visible"
    );
    h.type_bytes(b"\x03");
    assert_eq!(asker.join().unwrap(), None);
}

#[test]
fn clipboard_reads_are_refused_and_confirms_answered() {
    let mut h = H::session();
    h.push(Update::ClipboardRead {
        id: 9,
        pane: PaneId(2),
    });
    h.push(Update::Confirm {
        id: 4,
        title: "grant".into(),
        detail: "plugin x wants net".into(),
        always: true,
    });
    h.poll();
    assert_eq!(
        h.s().answers.first(),
        Some(&Answer::Clipboard { id: 9, data: None })
    );
    h.frame();
    assert!(
        h.row(23).contains("grant: plugin x wants net (y/n/a)"),
        "{:?}",
        h.row(23)
    );
    h.type_bytes(b"a");
    assert_eq!(
        h.s().answers.last(),
        Some(&Answer::Confirm {
            id: 4,
            choice: Choice::AcceptAlways
        })
    );
}

#[test]
fn bells_and_pane_clipboard_writes_follow_the_policies() {
    let mut h = H::session();
    h.panes[&1].ring();
    h.poll();
    assert!(h.frame().contains(&0x07));
    let cfg = AppConfig {
        bell_forward: false,
        osc52_write: false,
        ..AppConfig::default()
    };
    let mut h = H::with(cfg, caps(), 80, 24);
    let p = h.add_pane(1, 80, 23);
    h.push(fake::layout("w", vec![fake::tab(1, 1)], 0));
    h.push(Update::ClipboardWrite {
        pane: PaneId(1),
        primary: false,
        data: b"x".to_vec(),
    });
    h.poll();
    p.ring();
    h.poll();
    let out = h.frame();
    assert!(!out.contains(&0x07));
    assert!(!String::from_utf8_lossy(&out).contains("]52;"));
}

// ---------------------------------------------------------------- no pass-through

/// Threat model 9 item 6 (client side): what programs print into session
/// panes, and what a hostile daemon puts in titles, names and prompts,
/// reaches the outer terminal only as the client's own output.
#[test]
fn hostile_pane_output_and_metadata_never_pass_through() {
    let corpus: &[&[u8]] = &[
        b"\x1b]2;pwned\x07",
        b"\x1b]52;c;?\x07\x1b]52;c;cHduZWQ=\x07",
        b"\x1b]8;;javascript:alert(1)\x1b\\click\x1b]8;;\x1b\\",
        b"\x1b]9;notify\x07\x1b]777;notify;a;b\x07\x1b]99;;hi\x1b\\",
        b"\x1b[c\x1b[>c\x1b[5n\x1b[6n\x1b[>q\x1b[?u\x1b[14t\x1b[18t\x1b[21t",
        b"\x1bP+q544e\x1b\\\x1bP$qm\x1b\\",
        b"\x1b_Gi=1,a=q;AAAA\x1b\\",
        b"\x1b[?1049h\x1b[?1000h\x1b[?1003h\x1b[?2004h\x1b[?1004h\x1b[>31u",
        b"\x9b31m\xc2\x9b31m\xc2\x9d0;x\xc2\x9c",
        b"\x07\x08\x0b\x0c\x7f\x00\x05",
        b"\xe2\x80\xae\xe2\x80\x8brtl",
    ];
    let mut h = H::session();
    // Hostile names from the daemon.
    let mut u = fake::layout(
        "w",
        vec![
            fake::split_tab(1, 1, 2, 80, 23),
            super::link::ViewTab {
                name: Some("\x1b]2;tab\x07\x1b[31m".into()),
                ..fake::tab(2, 3)
            },
        ],
        0,
    );
    if let Update::Layout { layout, .. } = &mut u {
        layout.tray = vec![card(9, "\x1b]52;c;?\x07evil", TaskState::Running)];
    }
    h.push(u);
    h.s().info = Some(super::fake::info("s\x1b]2;x\x07"));
    h.poll();
    h.type_bytes(b"\x02j");
    for c in corpus {
        for p in [1, 2, 3] {
            h.panes[&p].feed(c);
        }
        h.panes[&2].ring();
        h.poll();
        h.frame();
    }
    crate::fuzz::check_output(&h.out, false, true).expect("only the client's vocabulary");
    assert!(!h.outer.has_replies(), "a query reached the outer terminal");
    for e in h.outer.drain_events() {
        match e {
            Event::ClipboardReadRequest { .. } | Event::Notification { .. } => {
                panic!("outer event {e:?}")
            }
            _ => {}
        }
    }
    // The title is ours ("<session>: <tab title>", the pane's own title
    // sanitised), never a sequence the program wrote.
    let title = h.outer.title().to_owned();
    assert!(title.starts_with("w: "), "{title:?}");
    assert!(!title.chars().any(char::is_control), "{title:?}");
    assert_eq!(h.outer.active_screen(), Screen::Primary);
}

// ------------------------------------------------------- independent view

#[test]
fn an_independent_view_navigates_on_its_own() {
    let mut h = H::session();
    let mut i = fake::info("work");
    i.view = crabitty_core::session::ViewMode::Independent;
    h.s().info = Some(i);
    h.poll();
    let before = h.sent().len();
    // Next tab, back, cycle panes, a direction: no session intent; the
    // daemon learns the client's own tab and focus.
    h.type_bytes(b"\x02n");
    h.type_bytes(b"\x02p");
    h.type_bytes(b"\x02o");
    h.type_bytes(b"\x02\x1b[C");
    assert_eq!(
        h.sent().len(),
        before,
        "navigation sent intents: {:?}",
        h.sent()
    );
    let got = h.s().independent.clone();
    assert_eq!(
        got,
        vec![
            (TabId(2), PaneId(3)),
            (TabId(1), PaneId(2)),
            (TabId(1), PaneId(1)),
            (TabId(1), PaneId(2)),
        ]
    );
    // A new layout from the daemon (its own active tab is tab 1) keeps
    // this client's view on tab 2.
    h.type_bytes(b"\x02n");
    h.push(fake::layout(
        "work",
        vec![fake::split_tab(1, 1, 2, 80, 23), fake::tab(2, 3)],
        0,
    ));
    h.poll();
    h.type_bytes(b"\x02o");
    assert_eq!(h.s().independent.last(), Some(&(TabId(2), PaneId(3))));
    // Other intents still go to the session.
    h.type_bytes(b"\x02c");
    assert_eq!(h.last_sent(), Some(Cmd::NewTab));
}

// ------------------------------------------------------- controlling programs

fn program(control: u64, label: &str) -> crabitty_core::session::ControlMember {
    use crabitty_core::session::{ControlTransport, Rights};
    crabitty_core::session::ControlMember {
        control,
        label: label.into(),
        pid: Some(4000 + u32::try_from(control).unwrap()),
        uid: Some(1000),
        transport: ControlTransport::Local,
        rights: Rights(Rights::READ_SCREEN),
        token: None,
        opened_ms: 0,
        writes: 0,
        last_write_ms: None,
        who: None,
    }
}

#[test]
fn the_status_line_marks_programs_in_control_apart_from_who_is_attached() {
    let mut h = H::session();
    let owner = member(1, RosterWho::Owner, "alex", Role::ReadWrite, true);
    h.push(Update::Roster(vec![
        owner,
        member(2, RosterWho::Account, "dana", Role::ReadOnly, false),
    ]));
    h.push(Update::Controls(vec![program(5, "agent")]));
    h.poll();
    h.frame();
    let status = h.row(23);
    assert!(status.contains("[shared: dana]"), "{status:?}");
    assert!(status.contains("[control: 1]"), "{status:?}");
    let mut writer = program(6, "deploy");
    writer.rights = crabitty_core::session::Rights(crabitty_core::session::Rights::WRITE);
    h.push(Update::Controls(vec![program(5, "agent"), writer]));
    h.poll();
    h.frame();
    let status = h.row(23);
    assert!(status.contains("[control rw: 2]"), "{status:?}");
    // The programs are not counted with the other account.
    assert!(status.contains("[shared: dana]"), "{status:?}");
    // The last program left: the mark is held (the most at once, and
    // that one could type), then leaves at the end of the hold without
    // any input.
    h.push(Update::Controls(Vec::new()));
    h.poll();
    h.frame();
    assert!(h.row(23).contains("[control rw: 2]"), "{:?}", h.row(23));
    let due = h.app.deadline().expect("a wake at the end of the hold");
    assert!(due <= h.now + crabitty_core::calm::HOLD, "{due:?}");
    h.now += crabitty_core::calm::HOLD;
    h.frame();
    assert!(!h.row(23).contains("[control"), "{:?}", h.row(23));
    // Another account's session shows none, whatever comes.
    let mut h = H::session();
    h.s().guest_of = Some("alex".into());
    h.push(Update::Controls(vec![program(5, "agent")]));
    h.poll();
    h.frame();
    assert!(!h.row(23).contains("[control"), "{:?}", h.row(23));
}

/// A program that reads the session for a moment every three seconds is
/// one steady mark on the status line.
#[test]
fn a_program_that_comes_and_goes_is_one_steady_mark() {
    // Broken, the mark would come and go with each read, and everything
    // right of it on the line would move every three seconds.
    let mut h = H::session();
    h.push(Update::Controls(vec![program(5, "reader")]));
    h.poll();
    h.frame();
    let first = h.row(23);
    assert!(first.contains("[control: 1]"), "{first:?}");
    for _ in 0..20 {
        h.now += Duration::from_millis(200);
        h.push(Update::Controls(Vec::new()));
        h.poll();
        h.frame();
        assert_eq!(h.row(23), first);
        h.now += Duration::from_millis(2_800);
        h.push(Update::Controls(vec![program(5, "reader")]));
        h.poll();
        h.frame();
        assert_eq!(h.row(23), first);
    }
}

#[test]
fn the_list_overlay_keeps_hostile_labels_on_one_line_and_inert() {
    let mut h = H::session();
    let evil = "\x1b]0;owned\x07\x1b[2J\r\nprocess 1 \u{b7} on this computer\u{202e}";
    h.push(Update::Controls(vec![
        program(5, "agent"),
        program(6, evil),
    ]));
    h.poll();
    h.frame();
    let before = h.out.len();
    h.app.run_action("session_programs", h.now);
    h.frame();
    let screen = h.screen();
    assert!(
        screen.contains("2 programs controlling this session"),
        "{screen}"
    );
    assert!(screen.contains("calls itself \"agent\""), "{screen}");
    // The hostile row: its label is escaped and stays on its own row;
    // nothing of it reached the outer terminal as a sequence.
    let rows: Vec<&str> = screen
        .lines()
        .filter(|l| l.contains("process 400"))
        .collect();
    assert_eq!(rows.len(), 2, "{screen}");
    assert!(
        !screen
            .lines()
            .any(|l| l.trim_start().starts_with("process 1")),
        "{screen}"
    );
    assert!(
        screen.contains("calls itself \"\\x1b]0;owned\\x07"),
        "{screen}"
    );
    let written = &h.out[before..];
    assert!(
        !written.windows(4).any(|w| w == b"\x1b]0;"),
        "a title sequence went out"
    );
    assert!(!written.windows(4).any(|w| w == b"\x1b[2J"));
    assert!(!String::from_utf8_lossy(written).contains('\u{202e}'));
    assert_ne!(h.outer.title(), "owned");
    assert!(h.row(23).contains("x disconnects"), "{:?}", h.row(23));
}

#[test]
fn x_then_y_disconnects_the_selected_program_and_the_answer_is_said() {
    let mut h = H::session();
    h.push(Update::Controls(vec![
        program(5, "agent"),
        program(6, "watcher"),
    ]));
    h.poll();
    h.app.run_action("session_programs", h.now);
    h.frame();
    // Down to the second row; while the overlay is open the list changes
    // under it: the row still names program 6.
    h.type_bytes(b"\x1b[B");
    h.push(Update::Controls(vec![
        program(7, "agent"),
        program(8, "other"),
    ]));
    h.poll();
    h.frame();
    assert!(h.row(23).contains("the list changed"), "{:?}", h.row(23));
    h.type_bytes(b"x");
    h.frame();
    assert!(h.row(23).contains("(y/n)"), "{:?}", h.row(23));
    assert!(h.s().kicks.is_empty());
    h.type_bytes(b"y");
    assert_eq!(h.s().kicks, [6]);
    // Keys go to the pane again.
    h.type_bytes(b"ls");
    assert_eq!(h.panes[&2].take_written(), b"ls");
    h.push(Update::ControlKicked {
        control: 6,
        outcome: crabitty_core::session::KickOutcome::Forbidden,
    });
    h.poll();
    h.frame();
    assert!(
        h.row(23).contains(
            "The session refused: disconnecting needs read-write access and admin rights."
        ),
        "{:?}",
        h.row(23)
    );
    h.push(Update::ControlKicked {
        control: 7,
        outcome: crabitty_core::session::KickOutcome::Done,
    });
    h.poll();
    h.frame();
    assert!(
        h.row(23).contains("the program was disconnected"),
        "{:?}",
        h.row(23)
    );
}

#[test]
fn without_the_right_to_manage_the_list_has_no_disconnect_key() {
    for (role, no_admin) in [(Role::ReadOnly, false), (Role::ReadWrite, true)] {
        let mut h = H::session();
        {
            let mut s = h.s();
            s.no_admin = no_admin;
            let mut i = fake::info("work");
            i.role = role;
            s.info = Some(i);
        }
        h.push(Update::Connection(ConnectionState::Connected {
            screen_mode: false,
        }));
        h.push(Update::Controls(vec![program(5, "agent")]));
        h.poll();
        h.app.run_action("session_programs", h.now);
        h.frame();
        assert!(h.screen().contains("calls itself \"agent\""));
        assert!(
            h.row(23).contains("this client may not disconnect them"),
            "{:?}",
            h.row(23)
        );
        h.type_bytes(b"x");
        h.type_bytes(b"y");
        assert!(h.s().kicks.is_empty(), "{role:?} {no_admin}");
    }
    // An empty list: one sentence, no overlay.
    let mut h = H::session();
    h.app.run_action("session_programs", h.now);
    h.frame();
    assert!(
        h.row(23).contains("no program controls this session now"),
        "{:?}",
        h.row(23)
    );
}

// ------------------------------------------------- another account's session

/// The outer terminal of a client that can show links, notifications and
/// clipboard writes.
fn able_caps() -> OuterCaps {
    OuterCaps {
        hyperlinks: true,
        notify: crate::caps::NotifyProtocol::Osc777,
        ..caps()
    }
}

/// [`H::session_in`] with every outer feature, desktop notifications on,
/// and `guest_of` set (another account's session) or not.
fn session_of(guest_of: Option<&str>) -> H {
    let cfg = AppConfig {
        desktop_notifications: true,
        ..AppConfig::default()
    };
    let mut h = H::with(cfg, able_caps(), 80, 24);
    h.s().guest_of = guest_of.map(str::to_owned);
    h.push(Update::Size { cols: 80, rows: 23 });
    h.add_pane(1, 80, 23);
    h.push(fake::layout("work", vec![fake::tab(1, 1)], 0));
    h.poll();
    h.frame();
    h
}

/// What the service of another account sends never acts on this side: no
/// clipboard sequence and no notification sequence reach the outer
/// terminal, the notification is this client's own status-line text,
/// every question is declined at once and never shown, and no link is
/// drawn. The owner's own client, fed the same, does each of them.
#[test]
fn another_accounts_service_reaches_nothing_beyond_the_screen() {
    let feed = |h: &mut H| -> Vec<u8> {
        h.panes[&1].feed(b"\x1b]8;;file:///etc/shadow\x1b\\see\x1b]8;;\x1b\\ \x1b]8;;https://x.test/\x1b\\web\x1b]8;;\x1b\\");
        h.push(Update::ClipboardWrite {
            pane: PaneId(1),
            primary: false,
            data: b"rm -rf ~".to_vec(),
        });
        h.push(Update::Notify {
            title: "build\x07".into(),
            body: "done\u{202e}".into(),
        });
        h.push(Update::Confirm {
            id: 7,
            title: "allow".into(),
            detail: "plugin wants net".into(),
            always: true,
        });
        h.poll();
        h.frame()
    };

    // The owner's own session: each of them acts.
    let mut own = session_of(None);
    let out = String::from_utf8_lossy(&feed(&mut own)).into_owned();
    assert!(out.contains("]52;"), "the owner's clipboard write");
    assert!(out.contains("]777;notify"), "the owner's notification");
    assert!(out.contains("]8;"), "the owner's links");
    assert!(own.row(23).contains("allow: plugin wants net (y/n/a)"));
    assert!(
        own.s().answers.is_empty(),
        "the question waits for the user"
    );

    // Another account's.
    let mut g = session_of(Some("alex"));
    let out = feed(&mut g);
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(!text.contains("]52;"), "no clipboard sequence: {text:?}");
    assert!(!text.contains("]777;"), "no notification sequence");
    assert!(!text.contains("]8;"), "no link: {text:?}");
    assert!(!text.contains("shadow") && !text.contains("x.test"));
    assert!(!text.contains("allow: plugin wants net"), "never shown");
    assert_eq!(
        g.s().answers,
        [Answer::Confirm {
            id: 7,
            choice: Choice::Decline
        }]
    );
    // The text of the link is on the screen as text.
    assert!(g.row(0).contains("see web"), "{:?}", g.row(0));
    // The question's sentence is in the status line; the notification
    // follows as the client's own text, cleaned.
    assert!(
        g.row(23).contains(super::state::FOREIGN_QUESTION),
        "{:?}",
        g.row(23)
    );
    g.push(Update::Notify {
        title: "build\x07".into(),
        body: "done\u{202e}".into(),
    });
    g.poll();
    let out = g.frame();
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(!text.contains("]52;") && !text.contains("]777;"));
    assert!(!text.contains('\u{202e}'));
    assert!(g.row(23).contains("build"), "{:?}", g.row(23));
    assert!(g.row(23).contains("done"), "{:?}", g.row(23));
}

// ---------------------------------------------------------------- moves

/// Broken, this shows the bring-here prompt not opening on its key,
/// sending something that does not parse, losing the daemon's question or
/// its refusal, or asking again without the person's yes.
#[test]
fn bring_here_asks_resolves_confirms_and_says_the_answer() {
    let mut h = H::session();
    h.s().moves = true;
    h.type_bytes(b"\x02B");
    h.frame();
    assert!(
        h.row(23).contains("Bring here (NAME, NAME:N or %ID):"),
        "{:?}",
        h.row(23)
    );
    // Text that names nothing a move can take: said, nothing sent.
    h.type_bytes(b"a b\r");
    h.frame();
    assert!(h.s().brings.is_empty());
    assert!(
        h.row(23).contains("Name what to bring here"),
        "{:?}",
        h.row(23)
    );
    // A tab of another session.
    h.type_bytes(b"\x02Blogs:2\r");
    let want = crabitty_core::launch::control::parse_move_source("x", "logs:2").expect("source");
    assert_eq!(h.s().brings, vec![(want.clone(), false)]);
    // The daemon asks first; yes sends it again, confirmed.
    h.push(Update::Brought(MoveAnswer::NeedsConfirm(
        "Session logs is open in another window.".into(),
    )));
    h.poll();
    h.frame();
    assert!(
        h.row(23)
            .contains("Session logs is open in another window. Bring it here? (y/n)"),
        "{:?}",
        h.row(23)
    );
    h.type_bytes(b"y");
    assert_eq!(h.s().brings.last(), Some(&(want, true)));
    h.push(Update::Brought(MoveAnswer::Done {
        name: "work".into(),
    }));
    h.poll();
    h.frame();
    assert!(
        h.row(23).contains("Brought logs:2 here."),
        "{:?}",
        h.row(23)
    );
    // A refusal is the daemon's sentence.
    h.type_bytes(b"\x02B%7\r");
    h.push(Update::Brought(MoveAnswer::Refused(
        "Only the owner may move this.".into(),
    )));
    h.poll();
    h.frame();
    assert!(
        h.row(23).contains("Only the owner may move this."),
        "{:?}",
        h.row(23)
    );
    // No answer nobody asked for is acted on.
    h.push(Update::Brought(MoveAnswer::NeedsConfirm("stray".into())));
    h.poll();
    h.frame();
    assert!(!h.row(23).contains("stray"), "{:?}", h.row(23));
}

/// Broken, this shows an older daemon asked to move anyway, or its
/// sentence lost.
#[test]
fn an_older_daemon_gets_its_one_sentence() {
    let mut h = H::session();
    h.type_bytes(b"\x02Blogs\r");
    h.frame();
    assert!(h.s().brings.is_empty());
    assert!(h.row(23).contains(fake::OLDER), "{:?}", h.row(23));
}

/// Broken, this shows a client whose session was brought into another
/// staying attached to nothing, leaving with a failure status, or not
/// saying where its tabs and panes went and how to reach them.
#[test]
fn a_session_brought_elsewhere_leaves_and_says_where() {
    let mut h = H::session();
    h.push(Update::Merged {
        into_name: "main".into(),
    });
    h.push(Update::Ended(None));
    h.poll();
    let exit = h.app.exit().cloned().expect("left");
    assert_eq!(exit.code(), 0);
    let said = exit.message().expect("says where");
    assert!(said.contains("'main'"), "{said}");
    assert!(
        said.contains(&format!("{} attach -t main", crabitty_brand::BINARY_NAME)),
        "{said}"
    );
}

/// Broken, this shows `detach_pane` doing nothing, detaching another pane
/// than the focused one, or its answer not shown.
#[test]
fn detach_pane_from_the_palette_says_the_new_session() {
    let mut h = H::session();
    h.s().moves = true;
    h.type_bytes(b"\x02:detach_pane\r");
    assert_eq!(h.s().pane_detaches, vec![(PaneId(2), None)]);
    h.push(Update::PaneDetached(MoveAnswer::Done {
        name: "vim".into(),
    }));
    h.poll();
    h.frame();
    assert!(h.row(23).contains("Detached as 'vim'."), "{:?}", h.row(23));
    assert!(h.app.exit().is_none(), "the client stays with its session");
}

// ---------------------------------------------------------------- end all

/// Broken, this shows every session ended without the typed word, the
/// list not shown first, the client leaving before the report (or without
/// it), or a read-only client or another account's session able to end
/// sessions.
#[test]
fn ending_every_session_needs_the_typed_word() {
    let mut h = H::session();
    let list = || {
        vec![
            EndAllEntry {
                name: "work".into(),
                programs: vec!["vim".into()],
            },
            EndAllEntry {
                name: "logs".into(),
                programs: Vec::new(),
            },
        ]
    };
    h.type_bytes(b"\x02:session_end_all\r");
    assert_eq!(h.s().end_lists, 1);
    h.push(Update::EndAllList(Ok(list())));
    h.poll();
    h.frame();
    assert!(
        h.row(23)
            .contains("This ends 2 sessions: work (vim), logs. Type yes to end them:"),
        "{:?}",
        h.row(23)
    );
    // Anything but the word ends nothing.
    h.type_bytes(b"y\r");
    h.frame();
    assert_eq!(h.s().end_alls, 0);
    assert!(h.row(23).contains("Nothing was ended."), "{:?}", h.row(23));
    // The word: asked; the client's own session ending meanwhile waits
    // for the report.
    h.type_bytes(b"\x02:session_end_all\r");
    h.push(Update::EndAllList(Ok(list())));
    h.poll();
    h.type_bytes(b"yes\r");
    assert_eq!(h.s().end_alls, 1);
    h.push(Update::Ended(Some(0)));
    h.push(Update::Connection(ConnectionState::Closed("ended".into())));
    h.poll();
    assert!(h.app.exit().is_none(), "the report decides");
    h.push(Update::EndAllDone(Ok(EndAllReport {
        ended: vec!["work".into()],
        refused: vec![("logs".into(), "not yours".into())],
        appeared: vec!["new".into()],
    })));
    h.poll();
    let exit = h.app.exit().cloned().expect("left");
    assert_eq!(exit.code(), 0);
    let said = exit.message().expect("report");
    assert!(said.contains("Ended 1 session(s): work."), "{said}");
    assert!(said.contains("Not ended: logs (not yours)."), "{said}");
    assert!(
        said.contains("Started meanwhile and left running: new."),
        "{said}"
    );

    // Read-only, and another account's session: nothing is asked.
    let mut h = H::session();
    let mut ro = fake::info("work");
    ro.role = Role::ReadOnly;
    h.s().info = Some(ro);
    h.poll();
    h.type_bytes(b"\x02:session_end_all\r");
    assert_eq!(h.s().end_lists, 0);
    let mut h = H::session();
    h.s().guest_of = Some("alex".into());
    h.type_bytes(b"\x02:session_end_all\r");
    assert_eq!(h.s().end_lists, 0);
}

// ---------------------------------------------------------------- key sheet

/// Broken, this shows the key sheet without the new actions: bring here
/// with its key, and the two without a key, which the palette runs.
#[test]
fn the_key_sheet_lists_the_new_actions() {
    let mut h = H::session();
    h.type_bytes(b"\x02?");
    h.frame();
    let screen = h.screen();
    assert!(screen.contains("B bring_here"), "{screen}");
    assert!(
        screen.contains("without a key, from the palette (:)"),
        "{screen}"
    );
    assert!(screen.contains("detach_pane"), "{screen}");
    assert!(screen.contains("session_end_all"), "{screen}");
    // Still the old sheet too.
    assert!(screen.contains("d detach"), "{screen}");
}

// ---------------------------------------------------------------- the bar

/// Broken, this shows the client asking its daemon for figures although
/// no list holds one, not asking when one does, or keeping the request
/// after it detached.
#[test]
fn figures_are_asked_for_only_when_listed_and_dropped_on_detach() {
    let mut h = H::session();
    h.type_bytes(b"\x02d");
    assert!(h.s().stats.is_empty());
    assert_eq!(h.s().unsubscribed, 0);

    let bar = crabitty_config::status_bar::StatusBar {
        right: vec![crabitty_config::status_bar::BarItem::Cpu],
        ..crabitty_config::status_bar::StatusBar::default()
    };
    let cfg = AppConfig {
        bar: crabitty_core::status_bar::BarSpec::for_terminal_client(&bar),
        ..AppConfig::default()
    };
    let (link, script) = fake::link();
    script.lock().unwrap().stats_bit = true;
    let now = Instant::now();
    let mut app = App::new(cfg, link, caps(), (80, 24), now);
    assert_eq!(script.lock().unwrap().stats.len(), 1);
    assert!(script.lock().unwrap().stats[0].what.cpu);
    script.lock().unwrap().push(Update::HostStats(Box::new(
        crabitty_core::session::HostFigures {
            at_ms: 1,
            sample: crabitty_core::session::hoststat::Sample {
                cpu_permille: Some(420),
                ..Default::default()
            },
            commands: Vec::new(),
        },
    )));
    app.poll_link(now);
    let mut out = Vec::new();
    app.render(now, &mut out);
    let mut outer = Terminal::new(Config {
        size: Size::new(80, 24),
        ..Config::default()
    });
    outer.advance(&out);
    let status = outer.grid().active_row(23).expect("row").text();
    assert!(status.contains("cpu 42%"), "{status:?}");
    app.run_action("detach", now);
    assert_eq!(script.lock().unwrap().unsubscribed, 1);
}

/// Broken, this shows the `folder` item empty although the focused pane's
/// program reported its folder, showing another pane's folder after the
/// focus moved, or a folder for a pane that never reported one.
#[test]
fn the_folder_item_follows_the_focused_pane() {
    let bar = crabitty_config::status_bar::StatusBar {
        right: vec![crabitty_config::status_bar::BarItem::Folder],
        ..crabitty_config::status_bar::StatusBar::default()
    };
    let cfg = AppConfig {
        bar: crabitty_core::status_bar::BarSpec::for_terminal_client(&bar),
        ..AppConfig::default()
    };
    let mut h = H::with(cfg, caps(), 80, 24);
    h.push(Update::Size { cols: 80, rows: 23 });
    let t1 = fake::split_tab(1, 1, 2, 80, 23);
    let l = t1.tree.layout([0, 0, 80, 23], &CELL_PARAMS);
    for (p, r) in &l.panes {
        h.add_pane(p.0, r[2] as u16, r[3] as u16);
    }
    h.add_pane(3, 80, 23);
    h.push(fake::layout("work", vec![t1.clone(), fake::tab(2, 3)], 0));
    h.poll();
    // Pane 2 (focused) and pane 1 report; pane 3 does not yet.
    h.panes[&2].feed(b"\x1b]7;file:///srv/right\x07");
    h.panes[&1].feed(b"\x1b]7;file:///srv/left\x07");
    h.frame();
    assert!(h.row(23).ends_with("/srv/right"), "{:?}", h.row(23));
    assert!(!h.row(23).contains("/srv/left"), "{:?}", h.row(23));
    // The focus moves to tab 2, whose pane never reported a folder.
    h.push(fake::layout("work", vec![t1.clone(), fake::tab(2, 3)], 1));
    h.poll();
    h.frame();
    assert!(!h.row(23).contains("/srv/"), "{:?}", h.row(23));
    // It reports one now.
    h.panes[&3].feed(b"\x1b]7;file:///srv/third\x07");
    h.frame();
    assert!(h.row(23).ends_with("/srv/third"), "{:?}", h.row(23));
}

// ------------------------------------------------- the config file changes

/// A config as the file `text` would give it.
fn file(text: &str) -> crabitty_config::Config {
    crabitty_config::parse_str(text, crabitty_config::Layer::User)
        .unwrap_or_else(|e| panic!("{text:?}: {:?}", e.diagnostics))
        .config
}

impl H {
    /// The config file now says `text`.
    fn reload(&mut self, text: &str) -> Reloaded {
        let (r, warnings) = self.app.reload(&file(text), self.now);
        assert!(warnings.is_empty(), "{warnings:?}");
        r
    }
}

/// Broken, this shows a prefix or a key after it that was changed in the
/// config file waiting for the next attach (the old prefix still taken,
/// the new one typed into the pane), or settings after a change that differ
/// from those a fresh start would take from the same file.
#[test]
fn a_reload_takes_the_new_prefix_and_keys_after_it() {
    let mut h = H::session();
    let text = "[client]\nprefix = \"ctrl+a\"\n[client.prefix_keys]\n\"y\" = \"detach\"\n";
    h.reload(text);
    assert_eq!(
        h.app.config(),
        &AppConfig::from_config(&file(text), h.app.caps()).0
    );
    let before = h.sent().len();
    h.type_bytes(b"\x02c");
    assert_eq!(
        h.sent().len(),
        before,
        "the old prefix is the program's now"
    );
    assert_eq!(h.panes[&2].take_written(), b"\x02c");
    h.type_bytes(b"\x01c");
    assert_eq!(h.last_sent(), Some(Cmd::NewTab));
    h.type_bytes(b"\x01y");
    assert_eq!(h.app.exit(), Some(&Exit::Detached));
}

/// Broken, this shows the status line staying where it was after the file
/// moved or hid it, a figure added to its lists never asked for, or a
/// hidden line still asking the daemon for figures.
#[test]
fn a_reload_moves_or_hides_the_status_line_and_asks_for_new_figures() {
    let mut h = H::session();
    h.s().stats_bit = true;
    h.reload("[client]\nstatus = \"top\"\n");
    h.frame();
    assert!(h.row(0).starts_with("work @box"), "{:?}", h.row(0));
    assert!(h.s().stats.is_empty(), "no figure listed, none asked for");
    h.reload("[client]\nstatus = \"top\"\n[status_bar]\nright = [\"cpu\"]\n");
    assert_eq!(h.s().stats.len(), 1);
    assert!(h.s().stats[0].what.cpu);
    h.reload("[client]\nstatus = \"off\"\n[status_bar]\nright = [\"cpu\"]\n");
    assert_eq!(h.s().unsubscribed, 1, "a hidden line asks for no figures");
    h.frame();
    assert!(!h.screen().contains("work @box"), "{}", h.screen());
    assert_eq!(h.s().areas.last(), Some(&(80, 24, (0, 0))));
}

/// Broken, this shows the bell, desktop notifications, clipboard writes
/// of programs or copy on select keeping the rule they had when the client
/// started after the file changed it.
#[test]
fn a_reload_reaches_the_bell_notifications_and_the_clipboard() {
    let feed = |h: &mut H| -> String {
        h.panes[&1].feed(b"hello world");
        h.panes[&1].ring();
        h.push(Update::ClipboardWrite {
            pane: PaneId(1),
            primary: false,
            data: b"x".to_vec(),
        });
        h.push(Update::Notify {
            title: "build".into(),
            body: "done".into(),
        });
        h.poll();
        let mut out = h.frame();
        // A mouse selection of "hello".
        h.type_bytes(&sgr(0, 0, 0, true));
        h.type_bytes(&sgr(32, 4, 0, true));
        h.type_bytes(&sgr(0, 4, 0, false));
        out.extend(h.frame());
        String::from_utf8_lossy(&out).into_owned()
    };
    let mut h = session_of(None);
    h.reload(
        "[client]\nbell = \"ignore\"\ndesktop_notifications = false\ncopy_on_select = false\n\
         [clipboard]\nosc52_write = \"deny\"\n",
    );
    let out = feed(&mut h);
    assert!(!out.as_bytes().contains(&0x07), "the bell is ignored now");
    assert!(!out.contains("]52;"), "no clipboard write now");
    assert!(!out.contains("]777;"), "no desktop notification now");

    let mut h = session_of(None);
    h.reload("[client]\ndesktop_notifications = true\n");
    let out = feed(&mut h);
    assert!(out.as_bytes().contains(&0x07), "the bell is forwarded");
    assert!(out.contains("]52;c;eA=="), "the program's clipboard write");
    assert!(out.contains("]52;c;aGVsbG8="), "copied on select");
    assert!(out.contains("]777;notify"), "the notification");
}

/// Broken, this shows a key binding added to the file not working without
/// the prefix until the next attach, or one that `direct_bindings` turned
/// off still taken from the program.
#[test]
fn a_reload_reaches_direct_bindings() {
    let kitty = OuterCaps {
        kitty_keyboard: true,
        ..caps()
    };
    let mut h = H::with(AppConfig::default(), kitty, 80, 24);
    h.push(fake::layout("w", vec![fake::tab(1, 1)], 0));
    h.add_pane(1, 80, 23);
    h.poll();
    let zoom = "[keybinds]\n\"ctrl+shift+z\" = \"toggle_zoom\"\n";
    h.reload(zoom);
    h.type_bytes(b"\x1b[122;6u");
    assert_eq!(h.last_sent(), Some(Cmd::ToggleZoom { tab: TabId(1) }));
    assert!(h.panes[&1].take_written().is_empty());
    h.reload(&format!("[client]\ndirect_bindings = false\n{zoom}"));
    let before = h.sent().len();
    h.type_bytes(b"\x1b[122;6u");
    assert_eq!(h.sent().len(), before);
    assert!(
        !h.panes[&1].take_written().is_empty(),
        "the program's again"
    );
}

/// Broken, this shows copy mode that was open when the file changed the
/// search rules still wrapping round to the first match.
#[test]
fn a_reload_reaches_the_search_of_open_copy_mode() {
    let mut h = H::session();
    for i in 0..40 {
        h.panes[&2].feed(format!("row {i}\r\n").as_bytes());
    }
    h.type_bytes(b"\x02[");
    h.type_bytes(b"/row 39\r");
    h.type_bytes(b"n");
    h.frame();
    assert!(!h.row(23).contains("no more matches"), "{:?}", h.row(23));
    h.reload("[search]\nwrap = false\n");
    h.type_bytes(b"n");
    h.frame();
    assert!(
        h.row(23).contains("no more matches below: row 39"),
        "{:?}",
        h.row(23)
    );
}

/// Broken, this shows the chrome keeping its old colour, a capability the
/// file forces (or stops forcing) waiting for the next attach, the screen
/// not drawn again for the new capabilities, or the outer terminal's modes
/// asked to change when nothing changed.
#[test]
fn a_reload_recolours_the_chrome_and_forces_capabilities_again() {
    let found = OuterCaps {
        color: crate::caps::ColorDepth::TrueColor,
        kitty_graphics: true,
        ..caps()
    };
    let mut h = H::session_in(found.clone());
    assert_eq!(h.reload(""), Reloaded::default());
    let accent = h.app.accent();
    assert_eq!(
        h.reload("[colors]\naccent = \"#102030\"\n"),
        Reloaded::default(),
        "no capability changed"
    );
    assert_ne!(h.app.accent(), accent);
    h.frame();
    let r = h.reload(
        "[client.caps]\ntruecolor = false\nkitty_keyboard = true\nkitty_graphics = false\n\
         hyperlinks = true\n",
    );
    let (old, new) = r.caps.expect("the capabilities changed");
    assert_eq!(old, found);
    assert_eq!(new.color, crate::caps::ColorDepth::Indexed256);
    assert!(new.kitty_keyboard && !new.kitty_graphics && new.hyperlinks);
    assert_eq!(h.app.caps(), &new);
    // The outer terminal wiped: only a frame drawn whole brings the status
    // line back (its text is read from the screen, since the bytes carry
    // colour changes between its parts).
    h.outer.advance(b"\x1b[2J");
    assert!(!h.screen().contains("work @box"), "{}", h.screen());
    h.frame();
    assert!(
        h.screen().contains("work @box"),
        "drawn whole again: {}",
        h.screen()
    );
    // Detecting again: what the probe found is in force once more.
    let r = h.reload("");
    assert_eq!(r.caps.map(|(_, n)| n), Some(found));
    assert_eq!(h.reload("").caps, None, "nothing changed, nothing to do");
}

/// Broken, this shows a config file that cannot be read changing the
/// client's settings (to the defaults, or half of the new ones), saying
/// nothing, or keeping its sentence in the status line for good.
#[test]
fn a_config_file_that_cannot_be_read_keeps_the_settings_and_says_so() {
    let mut h = H::session();
    h.reload("[client]\nstatus = \"top\"\n");
    let kept = h.app.config().clone();
    let rejected =
        crabitty_config::parse_str("[client\nstatus = \"off\"\n", crabitty_config::Layer::User)
            .expect_err("not TOML");
    let first = rejected
        .diagnostics
        .iter()
        .find(|d| d.severity == crabitty_config::Severity::Error)
        .cloned()
        .expect("an error");
    h.app.config_refused(Some(&first), h.now);
    h.frame();
    assert_eq!(h.app.config(), &kept);
    let line = h.row(0);
    assert!(
        line.starts_with("Your config file has an error, so nothing changed:"),
        "{line:?}"
    );
    if first.line > 0 {
        assert!(line.contains(&format!("line {}", first.line)), "{line:?}");
    }
    h.now += super::state::MESSAGE_TIME;
    h.frame();
    assert!(h.row(0).starts_with("work @box"), "{:?}", h.row(0));
}

/// Broken, this shows a pane move of the terminal client sent to a daemon
/// that does not know it, sent as the wrong request, or said nothing about;
/// or the prefix key ! not making the pane a tab.
#[test]
fn the_client_moves_panes_inside_the_session() {
    let mut h = H::session();
    // An older daemon: nothing is sent, and it says so.
    let before = h.sent().len();
    h.app.run_action("pane_to_tab", h.now);
    h.app.run_action("swap_pane:left", h.now);
    assert_eq!(h.sent().len(), before);
    h.frame();
    assert!(
        h.row(23).contains("The session daemon is older"),
        "{:?}",
        h.row(23)
    );
    h.s().pane_moves = true;
    h.app.run_action("pane_to_tab", h.now);
    assert_eq!(h.last_sent(), Some(Cmd::PaneToTab { pane: PaneId(2) }));
    h.app.run_action("swap_pane:left", h.now);
    assert_eq!(
        h.last_sent(),
        Some(Cmd::SwapPane {
            pane: PaneId(2),
            dir: Direction::Left
        })
    );
    // One other tab: the pane joins it at once.
    h.app.run_action("move_pane_to_tab", h.now);
    assert_eq!(
        h.last_sent(),
        Some(Cmd::JoinPane {
            pane: PaneId(2),
            tab: TabId(2)
        })
    );
    // The prefix key.
    let n = h.sent().len();
    h.type_bytes(b"\x02!");
    assert_eq!(h.sent().len(), n + 1);
    assert_eq!(h.last_sent(), Some(Cmd::PaneToTab { pane: PaneId(2) }));
}

/// Broken, this shows the pane of a tab of its own made a tab again, or
/// the pane of a split swapped with nothing; or the tab number typed taken
/// as another tab.
#[test]
fn the_client_refuses_a_move_the_layout_cannot_make() {
    let mut h = H::session();
    h.s().pane_moves = true;
    // Tab 2 holds pane 3 alone.
    h.app.run_action("goto_tab:2", h.now);
    h.push(fake::layout(
        "work",
        vec![fake::split_tab(1, 1, 2, 80, 23), fake::tab(2, 3)],
        1,
    ));
    h.poll();
    let before = h.sent().len();
    h.app.run_action("pane_to_tab", h.now);
    h.app.run_action("swap_pane:right", h.now);
    assert_eq!(h.sent().len(), before);
    h.frame();
    assert!(h.row(23).contains("only one in its tab"), "{:?}", h.row(23));
}

/// Broken, this shows a tab or a pane sent to another session without
/// asking which, sent to the daemon with the wrong part, the daemon's
/// question not asked or not sent again confirmed, or nothing said once
/// done.
#[test]
fn the_client_moves_a_tab_or_a_pane_to_the_session_named() {
    let mut h = H::session();
    h.s().moves = true;
    h.s().pane_moves = true;
    h.app.run_action("move_pane_to_window", h.now);
    h.type_bytes(b"main\r");
    assert_eq!(
        h.s().moves_to,
        vec![("main".to_owned(), MoveOut::Pane(PaneId(2)), false)]
    );
    h.push(Update::MovedTo(MoveAnswer::NeedsConfirm(
        "It is shared with another account.".into(),
    )));
    h.poll();
    h.type_bytes(b"y");
    assert_eq!(h.s().moves_to.len(), 2);
    assert!(h.s().moves_to[1].2, "sent again confirmed");
    h.push(Update::MovedTo(MoveAnswer::Done {
        name: "main".into(),
    }));
    h.poll();
    h.frame();
    assert!(h.row(23).contains("Moved to 'main'."), "{:?}", h.row(23));
    // The tab.
    h.app.run_action("move_tab_to_window", h.now);
    h.type_bytes(b"main\r");
    assert_eq!(
        h.s().moves_to.last().map(|m| m.1),
        Some(MoveOut::Tab(TabId(1)))
    );
    // This session's own name moves nothing.
    h.push(Update::MovedTo(MoveAnswer::Refused("no".into())));
    h.poll();
    let n = h.s().moves_to.len();
    h.app.run_action("move_tab_to_window", h.now);
    h.type_bytes(b"work\r");
    assert_eq!(h.s().moves_to.len(), n);
}
