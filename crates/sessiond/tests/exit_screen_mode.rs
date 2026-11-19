//! Exit test 1's screen-mode repetition (spec 23.5 item 1, 23.2 "screen
//! mode", 4.4, 6.5), which a client of the same build cannot provoke: the
//! real daemon on its private socket and the real client library, whose
//! transport rewrites the client's `ClientHello` to claim another engine
//! conformance revision (`support::LocalDialer::with_conformance_rev`; the
//! rest of the connection is untouched). The daemon then streams every
//! pane of that client as screens; the client's link reports
//! `Connected { screen_mode: true }`, and after every update its pane's
//! visible screen (text, cell styles and flags, cursor, which screen)
//! equals the daemon's active screen. A byte-mode client attached beside
//! it stays exact (full `SavedState` with history).
//!
//! Not covered: history paging in screen mode (screen-mode snapshots carry
//! no rows scrolled since the previous one, 26.3.1, integration owner).

mod support;

use std::time::{Duration, Instant};

use crabitty_core::session::{ConnectionState, SessionLink};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::ClientKind;
use crabitty_sessiond::testing::{TestDaemon, TestOptions};
use crabitty_vt_core::Terminal;
use support::{Client, LocalDialer, T, assert_pane_equal, corpus_lines};

/// The active screen as compared: per row the text and each cell's style
/// and flags, the cursor, and whether the alternate screen is shown.
fn screen(t: &Terminal) -> Vec<String> {
    let g = t.grid();
    let mut out = Vec::new();
    let mut r = 0u16;
    while let Some(row) = g.active_row(r) {
        let mut line = row.text();
        line.push_str(" |");
        for c in row.cells() {
            line.push_str(&format!(" {:?}/{:?}", c.style(), c.flags()));
        }
        out.push(line);
        r += 1;
    }
    let c = t.cursor();
    out.push(format!(
        "cursor {},{} visible {} alt {}",
        c.row,
        c.col,
        c.visible,
        !std::ptr::eq(t.grid(), t.primary_grid())
    ));
    out
}

fn assert_screen_equal(td: &TestDaemon, c: &mut Client, w: PaneId, what: &str) {
    let core = c.core_of(w);
    c.wait(&format!("{what}: pane {w:?} mirrored"), |c| {
        c.panes.contains_key(&core)
    });
    let until = Instant::now() + T;
    loop {
        c.pump();
        let theirs = {
            let h = td.handle().panes().get(w).expect("the daemon's pane");
            let p = h.pane();
            let t = p.lock();
            screen(&t)
        };
        let mine = screen(&c.panes[&core].lock());
        if mine == theirs {
            return;
        }
        if Instant::now() >= until {
            let first = mine
                .iter()
                .zip(&theirs)
                .position(|(a, b)| a != b)
                .unwrap_or(0);
            panic!(
                "{what}: the screen-mode mirror differs at line {first}\nclient: {:?}\ndaemon: {:?}",
                mine.get(first),
                theirs.get(first)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_client_of_another_engine_revision_mirrors_in_screen_mode() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .expect("daemon");
    let mut bytes = Client::attach(&td, ClientKind::Gui, "screen", true, 90, 30, |_| {});
    let p = *td.scripts().started().last().expect("a pane");
    td.scripts().output(p, &corpus_lines(0, 60));

    let d = LocalDialer::with_conformance_rev(&td, crabitty_vt_core::CONFORMANCE_REV + 1);
    let mut screen_client = Client::attach_via(d, ClientKind::Tui, "screen", false, 90, 30, |_| {});
    screen_client.wait("the link in screen mode", |c| {
        matches!(
            c.link.info().state,
            ConnectionState::Connected { screen_mode: true }
        )
    });
    assert_screen_equal(&td, &mut screen_client, p, "after the attach");

    // Updates: more coloured output, the alternate screen with a moved and
    // hidden cursor, back to the primary screen.
    td.scripts().output(p, &corpus_lines(60, 12));
    assert_screen_equal(&td, &mut screen_client, p, "after more output");
    td.scripts().output(
        p,
        b"\x1b[?1049h\x1b[2J\x1b[5;10H\x1b[7malternate\x1b[m\x1b[?25l",
    );
    assert_screen_equal(&td, &mut screen_client, p, "on the alternate screen");
    td.scripts().output(p, b"\x1b[?1049l\x1b[?25hback\r\n");
    assert_screen_equal(&td, &mut screen_client, p, "back on the primary screen");
    assert!(
        matches!(
            screen_client.link.info().state,
            ConnectionState::Connected { screen_mode: true }
        ),
        "the link left screen mode"
    );

    // The byte-mode client beside it is still exact, history included.
    assert!(matches!(
        bytes.link.info().state,
        ConnectionState::Connected { screen_mode: false }
    ));
    assert_pane_equal(&td, &mut bytes, p, "the byte-mode client beside");
}
