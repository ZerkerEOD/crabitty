//! The body of the `layout_file` fuzz target, shared by the cargo-fuzz
//! project (`fuzz/fuzz_targets/layout_file.rs` includes this file) and the
//! stable replay (`tests/layout_fuzz_replay.rs`).

use std::path::{Path, PathBuf};

use crabitty_config::layout::{
    self, Layout, LayoutKind, LayoutSource, WasRunning, is_never_raw, parse_layout, trust_prompt,
    was_running_comment, write_layout,
};

/// Whether text can be shown as it is: no control, format or separator
/// character other than the line ends the builder itself wrote.
fn plain(text: &str) -> bool {
    text.chars().all(|c| c == '\n' || !is_never_raw(c))
}

/// A made-up `PATH`: every other name is found, at a path made of the
/// name itself, so a hostile name comes back inside the answer.
fn find(name: &str) -> Option<PathBuf> {
    name.len()
        .is_multiple_of(2)
        .then(|| PathBuf::from(format!("/usr/bin/{name}")))
}

/// Every limit of the file format, on an accepted layout.
fn within_limits(layout: &Layout) {
    assert!((1..=layout::MAX_WINDOWS).contains(&layout.windows.len()));
    assert!(layout.windows.iter().filter(|w| w.focus).count() <= 1);
    let (mut panes, mut programs) = (0, 0);
    for window in &layout.windows {
        if let Some(session) = &window.session {
            assert!(layout::valid_layout_name(session));
        }
        for place in [&window.workspace, &window.monitor].into_iter().flatten() {
            assert!(layout::valid_place_name(place));
        }
        if let Some((columns, rows)) = window.size {
            assert!((2..=4096).contains(&columns) && (1..=4096).contains(&rows));
        }
        assert!((1..=layout::MAX_TABS).contains(&window.tabs.len()));
        assert!(window.tabs.iter().filter(|t| t.focus).count() <= 1);
        for tab in &window.tabs {
            assert!(tab.name.as_ref().is_none_or(|n| label(n)));
            assert!((1..=layout::MAX_PANES_PER_TAB).contains(&tab.panes.len()));
            assert!(tab.panes.iter().filter(|p| p.focus).count() <= 1);
            for (index, pane) in tab.panes.iter().enumerate() {
                panes += 1;
                assert!(pane.name.as_ref().is_none_or(|n| label(n)));
                assert!(pane.profile.as_ref().is_none_or(|n| label(n)));
                if let Some(cwd) = &pane.cwd {
                    let text = cwd.to_str().expect("a folder is text");
                    assert!(cwd.is_absolute());
                    assert!(text.len() <= layout::MAX_FOLDER_BYTES && !text.contains('\0'));
                }
                if let Some(run) = &pane.run {
                    programs += 1;
                    assert!((1..=layout::MAX_ARGS).contains(&run.len()));
                    for arg in run {
                        assert!((1..=layout::MAX_ARG_BYTES).contains(&arg.len()));
                        assert!(!arg.contains('\0'));
                    }
                }
                match &pane.split {
                    None => assert_eq!(index, 0, "only the first pane is not a split"),
                    Some(split) => {
                        assert!(index > 0 && split.of < index);
                        assert!((layout::MIN_RATIO..=layout::MAX_RATIO).contains(&split.ratio));
                    }
                }
            }
        }
    }
    assert!(panes <= layout::MAX_PANES);
    assert!(programs <= layout::MAX_PROGRAMS);
    let summary = layout.summary();
    assert_eq!(
        (summary.windows, summary.panes, summary.programs),
        (layout.windows.len(), panes, programs)
    );
}

/// A tab, pane or profile name within its length and without a control.
fn label(name: &str) -> bool {
    (1..=layout::MAX_NAME_BYTES).contains(&name.len()) && !name.chars().any(char::is_control)
}

/// Arbitrary bytes as a layout file, as a user layout and as a project
/// file: nothing panics; a refusal is one to twenty errors with a place
/// and a sentence that holds no raw control or format character; an
/// accepted layout is within every limit, its trust text holds no raw
/// control or format character and has exactly the lines the layout's
/// shape gives, and the writer's text reads back as the same layout, with
/// and without comments made of the layout's own arguments.
pub fn check(bytes: &[u8]) {
    let file = Path::new("/work/proj/dev layout.toml");
    for kind in [LayoutKind::User, LayoutKind::Project] {
        let source = LayoutSource {
            kind,
            file,
            folder: Path::new("/work/proj"),
            home: Path::new("/home/u"),
        };
        let parsed = match parse_layout(bytes, &source) {
            Ok(parsed) => parsed,
            Err(errors) => {
                assert!((1..=layout::MAX_ERRORS).contains(&errors.len()));
                for error in &errors {
                    assert!(error.pos.line >= 1 && error.pos.column >= 1);
                    assert!(!error.message.is_empty() && error.message.len() <= 400);
                    assert!(plain(&error.message) && !error.message.contains('\n'));
                    let shown = error.to_string();
                    assert!(plain(&shown) && !shown.contains('\n'));
                }
                continue;
            }
        };
        let layout = &parsed.layout;
        within_limits(layout);
        assert_eq!(parsed.positions.windows.len(), layout.windows.len());
        for (window, at) in layout.windows.iter().zip(&parsed.positions.windows) {
            assert_eq!(window.tabs.len(), at.tabs.len());
            for (tab, at) in window.tabs.iter().zip(&at.tabs) {
                assert_eq!(tab.panes.len(), at.panes.len());
            }
        }

        // The trust text: the prompt is the check text and the question.
        let prompt = trust_prompt(file, &[0xab; 32], layout, &find);
        assert!(plain(&prompt), "a raw character in the trust text");
        let summary = layout.summary();
        let lines = prompt.lines().count();
        // Header, counts, the two closing lines and the question; at
        // most one line per session, two per program plus a heading, one
        // per pane plus a heading for the shells, and four lists.
        assert!(lines >= 8);
        assert!(lines <= 8 + summary.windows + 2 * summary.programs + summary.panes + 6);

        // The writer, without and with comments.
        let text = write_layout(layout, &[]).expect("a parsed layout can be written");
        let again = parse_layout(text.as_bytes(), &source).expect("the written text is a layout");
        assert_eq!(&again.layout, layout, "the writer changed the layout");
        let mut running = Vec::new();
        for (w, window) in layout.windows.iter().enumerate() {
            for (t, tab) in window.tabs.iter().enumerate() {
                for (p, pane) in tab.panes.iter().enumerate() {
                    if let Some(run) = &pane.run {
                        let comment = was_running_comment(run);
                        assert!(plain(&comment) && !comment.contains('\n'));
                        running.push(WasRunning {
                            window: w,
                            tab: t,
                            pane: p,
                            command: run.clone(),
                        });
                    }
                }
            }
        }
        let text = write_layout(layout, &running).expect("comments change nothing");
        let again = parse_layout(text.as_bytes(), &source).expect("the commented text is a layout");
        assert_eq!(&again.layout, layout, "a comment changed the layout");
    }
}
