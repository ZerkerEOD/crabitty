//! Exit test 2 of spec 23.5, `exit_resume`: the real daemon and the real
//! client library; a transport wrapper (the client's dialer keeps the
//! socket's shutdown handle) drops the connection at 200 random points
//! during floods, resizes and image transfers. After each resume the
//! client's panes equal the daemon's exactly (all history paged in), so no
//! record was lost or applied twice, and the resumes keep the panes (no
//! fresh pane, spec 6.10).

mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use crabitty_core::session::SessionLink;
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
use crabitty_session_proto::msg::ClientKind;
use crabitty_sessiond::testing::{TestDaemon, TestOptions};
use support::{Client, Rng, assert_pane_equal, corpus_lines, image};

const DROPS: usize = 200;

#[test]
fn resume_after_two_hundred_drops_is_exact() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .expect("daemon");
    let mut c = Client::attach(&td, ClientKind::Gui, "resume", true, 100, 30, |_| {});
    let p1 = *td.scripts().started().last().expect("a pane");
    let c1 = c.core_of(p1);
    let o = c.intent(Intent::Split {
        pane: PaneId(c1.0),
        axis: Axis::Horizontal,
        launch: Launch::default(),
    });
    assert!(matches!(o, IntentOutcome::Applied { .. }), "{o:?}");
    let p2 = *td.scripts().started().last().expect("a pane");
    let panes = [p1, p2];
    let s = td.scripts().clone();
    s.output(p1, &corpus_lines(0, 200));
    for p in panes {
        assert_pane_equal(&td, &mut c, p, "before the drops");
    }
    let before: Vec<_> = c.panes.keys().copied().collect();

    let mut rng = Rng(0x5eed_1234_abcd_0001);
    let mut line = 200;
    for k in 0..DROPS {
        let restored = c.transport.restored.load(Ordering::Relaxed);
        let delay = Duration::from_millis(rng.below(25));
        let what = rng.below(10);
        let pane = panes[usize::try_from(rng.below(2)).unwrap()];
        let n = 5 + usize::try_from(rng.below(40)).unwrap();
        let from = line;
        line += n;
        let img = u32::try_from(k).unwrap() + 100;
        let feeder = {
            let s = s.clone();
            std::thread::spawn(move || {
                for chunk in corpus_lines(from, n).chunks(97) {
                    s.output(pane, chunk);
                    std::thread::sleep(Duration::from_micros(300));
                }
                if what == 0 {
                    s.output(pane, &image(img, 16, 8, u8::try_from(img % 251).unwrap()));
                    s.output(pane, b"\r\n");
                }
            })
        };
        if what == 1 {
            let cols = 60 + u16::try_from(rng.below(60)).unwrap();
            let rows = 15 + u16::try_from(rng.below(25)).unwrap();
            c.link.report_area(cols, rows, (8, 16));
        }
        std::thread::sleep(delay);
        c.dialer.drop_now();
        feeder.join().unwrap();
        c.wait(&format!("drop {k}: resumed"), |c| {
            c.transport.restored.load(Ordering::Relaxed) > restored && c.connected()
        });
        for p in panes {
            assert_pane_equal(&td, &mut c, p, &format!("after drop {k}"));
        }
    }
    let after: Vec<_> = c.panes.keys().copied().collect();
    assert_eq!(before, after, "resumes keep the panes");
    assert!(
        !c.other.iter().any(|u| u.starts_with("gone")),
        "no pane went away: {:#?}",
        c.other
    );
    assert!(c.dialer.dials.load(Ordering::Relaxed) > DROPS);
}
