//! The screen's state drawn at every size, on every page and under every
//! list, with names that are long, wide and strange: no size may panic,
//! draw outside its place or use a colour the theme does not choose.

mod screen_support;

use std::sync::Arc;
use std::time::Instant;

use crabitty_core::shown_time::ShownZone;
use crabitty_plugin_repositories::model::*;
use crabitty_plugin_repositories::screen::app::{App, Page, Start};
use crabitty_plugin_repositories::screen::text::width;
use crabitty_plugin_repositories::screen::view_state::ViewState;
use crabitty_tui::canvas::Canvas;
use crabitty_tui::encode::OuterColor;
use crabitty_tui::{InputDecoder, OuterCaps};
use screen_support::*;

fn wild() -> Shared {
    let root = std::env::temp_dir().join("rs-no-such-folder").join("wild");
    let mut t = usual(&root);
    let top = t.0.roots[0];
    let mut under = top;
    for i in 0..12 {
        let p = t.node(under).path.join(format!("level-{i}"));
        under = t.add(Some(under), NodeKind::Group, &p);
    }
    for name in [
        "a-name-that-is-much-longer-than-any-column-can-ever-be-on-a-terminal-of-any-size",
        "\u{6f22}\u{5b57}\u{306e}\u{540d}\u{524d}\u{6f22}\u{5b57}\u{306e}\u{540d}\u{524d}",
        "e\u{301}e\u{301}\u{1f469}\u{200d}\u{1f4bb}",
        "",
    ] {
        let p = t.node(under).path.join(name);
        let id = t.add(Some(under), NodeKind::Repository, &p);
        t.node(id).name = name.into();
        let r = t.repo(id);
        r.changed = u32::MAX / 8;
        r.untracked = 12345;
        r.conflicts = 999;
        r.ahead_behind = Some((123_456, 654_321));
        r.head = HeadFact::Branch(name.repeat(2));
        r.midway.cherry_pick = true;
        r.github = Some("owner/name".into());
        r.last_commit = Some(CommitFact {
            short: "\u{e9}".into(),
            at_ms: u64::MAX,
            author: name.into(),
            subject: name.repeat(4),
        });
    }
    t.0.notes = vec!["A folder could not be read.".into()];
    t.done()
}

/// Broken, this shows a size at which the screen ends with an error, or a
/// page that draws over the last line.
#[test]
fn every_size_can_be_drawn() {
    let snap = wild();
    let folder = snap.nodes[0].path.clone();
    let mut s = settings(&[&folder]);
    s.open_with = vec![vec!["lazygit".into()]];
    let now = Instant::now();
    let mut frames = 0;
    for cols in (1..=60)
        .step_by(7)
        .chain([60, 61, 79, 80, 109, 110, 111, 140, 220])
    {
        for rows in [1, 2, 3, 5, 15, 16, 17, 24, 29, 30, 31, 50] {
            let mut app = App::new(
                s.clone(),
                openers().places(),
                snap.clone(),
                ViewState::default(),
                Start {
                    cwd: Some(folder.clone()),
                    at: Some(folder.clone()),
                    page: Page::Activity,
                    ..Start::default()
                },
                (cols, rows),
                ShownZone::unread(),
                NOW,
                now,
            );
            app.set_activity(Some(Arc::new(Activity {
                scope: Some(folder.clone()),
                commits_per_day: vec![1; 3],
                runs_per_week: vec![("\u{6f22}".repeat(20), vec![u32::MAX; 12])],
                most_used: vec![(folder.clone(), u32::MAX, 1, 1); 10],
                left_with_changes: vec![(folder.join("x"), 0); 50],
                ..Activity::default()
            })));
            let mut canvas = Canvas::new(cols, rows);
            let mut decoder = InputDecoder::default();
            // The activity page first, then the list, its sides and what
            // lies over it.
            let keys = [
                "j",
                "\x1b[F",
                "l",
                "1",
                "jlcc",
                "G",
                "\x1b[F",
                "v",
                "v",
                "d",
                "d",
                "?",
                "\x1b[6~",
                "?",
                "w",
                "q",
                "A",
                "\r",
                "q",
                "o",
                "q",
                "+",
                "3",
                "/a/very/long/path/that/goes/on/and/on/and/on/x",
                "\x15\r",
                "\x1b",
                "\x1b",
            ];
            for k in keys
                .iter()
                .chain(["/level", "\r", "\x1b", "2", "j", "\x1b[F", "1"].iter())
            {
                for e in decoder.feed(k.as_bytes(), now) {
                    app.input(e, now);
                }
                for e in decoder.timeout(now + std::time::Duration::from_secs(1)) {
                    app.input(e, now);
                }
                app.tick(NOW, now);
                let _ = app.take_effects();
                app.draw(&mut canvas);
                let mut out = Vec::new();
                canvas.flush(&OuterCaps::default(), &mut out);
                let f = canvas.shown().expect("a frame");
                assert_eq!(f.size(), (cols, rows));
                for y in 0..rows {
                    assert!(width(&f.row_text(y)) <= cols, "{cols}x{rows} row {y}");
                    for x in 0..cols {
                        let st = f.cell(x, y).expect("a cell").style;
                        assert!(
                            matches!(st.fg, OuterColor::Default | OuterColor::Index(1..=6))
                                && st.bg == OuterColor::Default,
                            "{cols}x{rows} ({x},{y}): {st:?}"
                        );
                    }
                }
                frames += 1;
            }
        }
    }
    assert!(frames > 1000);
}
