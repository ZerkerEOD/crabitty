//! Layout files: every rule of the format with a file that breaks it and
//! the place the error names, the limits at the bound and one past it,
//! folders, the writer's round trip, and how text is shown.
//!
//! Nothing here reads the environment: the home folder and the file's
//! folder are handed to the parser, and they are made-up Unix paths.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use crabitty_config::layout::{
    self, IfExists, Layout, LayoutError, LayoutKind, LayoutNode, LayoutPane, LayoutSource,
    LayoutSplit, LayoutTab, LayoutWindow, ParsedLayout, Pos, SplitSide, WasRunning, WindowState,
    WriteError, is_never_raw, parse_layout, quoted, shown_path, valid_layout_name,
    was_running_comment, write_layout,
};

const EXAMPLE: &str = include_str!("fixtures/layout-example.toml");
const HOME: &str = "/home/u";
const FOLDER: &str = "/work/proj";

fn parse_as(kind: LayoutKind, bytes: &[u8]) -> Result<ParsedLayout, Vec<LayoutError>> {
    let source = LayoutSource {
        kind,
        file: Path::new("dev.toml"),
        folder: Path::new(FOLDER),
        home: Path::new(HOME),
    };
    parse_layout(bytes, &source)
}

fn parse(text: &str) -> Result<ParsedLayout, Vec<LayoutError>> {
    parse_as(LayoutKind::Project, text.as_bytes())
}

fn good(text: &str) -> Layout {
    match parse(text) {
        Ok(parsed) => parsed.layout,
        Err(errors) => panic!("{}", shown(&errors).join("\n")),
    }
}

fn shown(errors: &[LayoutError]) -> Vec<String> {
    errors.iter().map(ToString::to_string).collect()
}

/// The errors of `text`, as they are printed.
fn errors(text: &str) -> Vec<String> {
    shown(&parse(text).expect_err("the file must be refused"))
}

/// Asserts that `text` has exactly this one error.
#[track_caller]
fn refused(text: &str, expected: &str) {
    assert_eq!(errors(text), [expected], "{text}");
}

/// A file with one window, one tab and one pane holding `pane`.
fn one_pane(pane: &str) -> String {
    format!("version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n{pane}\n")
}

/// A file with one window, one tab, a first pane and a second pane
/// holding `pane`.
fn second_pane(pane: &str) -> String {
    format!(
        "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n[[window.tab.pane]]\n{pane}\n"
    )
}

fn window(keys: &str) -> String {
    format!("version = 1\n[[window]]\n{keys}\n")
}

fn pane() -> LayoutPane {
    LayoutPane {
        name: None,
        cwd: None,
        profile: None,
        run: None,
        focus: false,
        split: None,
    }
}

fn plain_window(panes: Vec<LayoutPane>) -> LayoutWindow {
    LayoutWindow {
        session: None,
        if_exists: IfExists::Attach,
        workspace: None,
        monitor: None,
        size: None,
        state: None,
        focus: false,
        tabs: vec![LayoutTab {
            name: None,
            focus: false,
            panes,
        }],
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

// ---- the example ----

#[test]
fn the_example_parses_to_the_tree_it_describes() {
    let parsed = parse(EXAMPLE).unwrap_or_else(|e| panic!("{}", shown(&e).join("\n")));
    let api = PathBuf::from("/home/u/src/api");
    let default = Some("default".to_owned());
    let expected = Layout {
        windows: vec![
            LayoutWindow {
                session: Some("api".to_owned()),
                if_exists: IfExists::Attach,
                workspace: Some("2".to_owned()),
                monitor: Some("DP-1".to_owned()),
                size: Some((120, 40)),
                state: Some(WindowState::Normal),
                focus: true,
                tabs: vec![
                    LayoutTab {
                        name: Some("edit".to_owned()),
                        focus: true,
                        panes: vec![
                            LayoutPane {
                                name: Some("left".to_owned()),
                                cwd: Some(api.clone()),
                                profile: default.clone(),
                                run: Some(strings(&["just", "watch"])),
                                focus: true,
                                split: None,
                            },
                            LayoutPane {
                                name: None,
                                cwd: Some(api.join("docs")),
                                profile: default.clone(),
                                run: None,
                                focus: false,
                                split: Some(LayoutSplit {
                                    side: SplitSide::Right,
                                    of: 0,
                                    ratio: 0.4,
                                }),
                            },
                            LayoutPane {
                                name: None,
                                cwd: Some(api.clone()),
                                profile: default.clone(),
                                run: None,
                                focus: false,
                                split: Some(LayoutSplit {
                                    side: SplitSide::Down,
                                    of: 0,
                                    ratio: 0.5,
                                }),
                            },
                        ],
                    },
                    LayoutTab {
                        name: Some("logs".to_owned()),
                        focus: false,
                        panes: vec![LayoutPane {
                            cwd: Some(api.clone()),
                            profile: default.clone(),
                            run: Some(strings(&["journalctl", "--user", "--follow"])),
                            ..pane()
                        }],
                    },
                ],
            },
            LayoutWindow {
                workspace: Some("notes".to_owned()),
                state: Some(WindowState::Maximized),
                ..plain_window(vec![LayoutPane {
                    cwd: Some(PathBuf::from("/work/proj/notes")),
                    ..pane()
                }])
            },
        ],
    };
    assert_eq!(parsed.layout, expected);
    let summary = parsed.layout.summary();
    assert_eq!(
        (summary.windows, summary.panes, summary.programs),
        (2, 5, 2)
    );

    // Where the parts stand, for a later "this folder does not exist".
    let at = |line, column| Pos { line, column };
    let first = &parsed.positions.windows[0];
    assert_eq!(first.at, at(4, 1));
    assert_eq!(first.session, Some(at(5, 11)));
    assert_eq!(first.tabs[0].at, at(15, 1));
    let left = first.tabs[0].panes[0];
    assert_eq!(left.at, at(19, 1));
    assert_eq!(left.cwd, Some(at(8, 7)), "the window's folder");
    assert_eq!(left.profile, Some(at(7, 11)), "the window's profile");
    assert_eq!(left.run, Some(at(21, 7)));
    assert_eq!(first.tabs[0].panes[1].cwd, Some(at(28, 7)), "its own");
    let second = &parsed.positions.windows[1];
    assert_eq!(second.at, at(40, 1));
    assert_eq!(second.session, None);
    assert_eq!(second.tabs[0].at, at(40, 1), "no tab was written");
    assert_eq!(second.tabs[0].panes[0].at, at(40, 1));
    assert_eq!(second.tabs[0].panes[0].cwd, Some(at(43, 7)));
    assert_eq!(second.tabs[0].panes[0].profile, None);

    // The same file as one of the user's own layouts: only the relative
    // folder moves.
    let own = parse_as(LayoutKind::User, EXAMPLE.as_bytes()).unwrap();
    let mut moved = expected;
    moved.windows[1].tabs[0].panes[0].cwd = Some(PathBuf::from("/home/u/notes"));
    assert_eq!(own.layout, moved);
}

#[test]
fn the_smallest_layout_is_one_window_with_one_shell() {
    let layout = good("version = 1\n[[window]]\n");
    assert_eq!(
        layout,
        Layout {
            windows: vec![plain_window(vec![pane()])]
        }
    );
    // A tab without a pane is one pane too.
    assert_eq!(good("version = 1\n[[window]]\n[[window.tab]]\n"), layout);
    // A byte order mark is skipped.
    assert_eq!(good("\u{feff}version = 1\n[[window]]\n"), layout);
    // Inline tables are the same file written another way.
    assert_eq!(
        good("version = 1\nwindow = [{ tab = [{ pane = [{}] }] }]\n"),
        layout
    );
}

// ---- every rule, with the place of the error ----

#[test]
fn an_error_names_file_line_column_part_and_reason() {
    let text = second_pane("    split = \"sideways\"");
    let errors = parse(&text).unwrap_err();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].file, Path::new("dev.toml"));
    assert_eq!(
        errors[0].pos,
        Pos {
            line: 6,
            column: 13
        }
    );
    assert_eq!(errors[0].node, LayoutNode::pane(0, 0, 1));
    assert_eq!(
        errors[0].to_string(),
        "dev.toml:6:13: window 1, tab 1, pane 2: \"split\" must be \"right\", \"down\", \
         \"left\" or \"up\""
    );
    // A file name that could mislead is shown escaped.
    let source = LayoutSource {
        kind: LayoutKind::Project,
        file: Path::new("a\u{202e}b.toml"),
        folder: Path::new(FOLDER),
        home: Path::new(HOME),
    };
    let errors = parse_layout(b"version = 2\n[[window]]\n", &source).unwrap_err();
    assert_eq!(
        errors[0].to_string(),
        "\"a\\u{202e}b.toml\":1:11: \"version\" must be 1"
    );
}

#[test]
fn version_is_required_and_must_be_one() {
    refused(
        "[[window]]\n",
        "dev.toml:1:1: \"version\" is missing; add the line version = 1",
    );
    refused(
        "version = 2\n[[window]]\n",
        "dev.toml:1:11: \"version\" must be 1",
    );
    refused(
        "version = \"1\"\n[[window]]\n",
        "dev.toml:1:11: \"version\" must be 1",
    );
    refused(
        "version = 1\n",
        "dev.toml:1:1: a layout needs at least one [[window]]",
    );
    refused(
        "version = 1\nwindow = []\n",
        "dev.toml:1:1: a layout needs at least one [[window]]",
    );
    assert_eq!(
        errors(""),
        [
            "dev.toml:1:1: \"version\" is missing; add the line version = 1",
            "dev.toml:1:1: a layout needs at least one [[window]]",
        ]
    );
}

#[test]
fn unknown_keys_are_errors_at_every_level() {
    let unknown = |key: &str| format!("\"{key}\" is not a key a layout knows here");
    refused(
        "version = 1\nenv = \"x\"\n[[window]]\n",
        &format!("dev.toml:2:1: {}", unknown("env")),
    );
    refused(
        &window("include = \"other.toml\""),
        &format!("dev.toml:3:1: window 1: {}", unknown("include")),
    );
    refused(
        "version = 1\n[[window]]\n[[window.tab]]\ncwd = \"/x\"\n",
        &format!("dev.toml:4:1: window 1, tab 1: {}", unknown("cwd")),
    );
    refused(
        &one_pane("  env = { A = \"b\" }"),
        &format!("dev.toml:5:3: window 1, tab 1, pane 1: {}", unknown("env")),
    );
    // Keys of another level are unknown where they stand.
    refused(
        &one_pane("session = \"x\""),
        &format!(
            "dev.toml:5:1: window 1, tab 1, pane 1: {}",
            unknown("session")
        ),
    );
    refused(
        &window("run = [\"x\"]"),
        &format!("dev.toml:3:1: window 1: {}", unknown("run")),
    );
}

#[test]
fn a_key_given_twice_is_an_error_at_the_second() {
    refused(
        &window("focus = true\nfocus = false"),
        "dev.toml:4:1: window 1: \"focus\" is given twice",
    );
    refused(
        "version = 1\nversion = 1\n[[window]]\n",
        "dev.toml:2:1: \"version\" is given twice",
    );
    refused(
        &second_pane("split = \"down\"\nname = \"a\"\nsplit = \"up\""),
        "dev.toml:8:1: window 1, tab 1, pane 2: \"split\" is given twice",
    );
}

#[test]
fn only_one_window_tab_and_pane_can_have_focus() {
    refused(
        "version = 1\n[[window]]\nfocus = true\n[[window]]\nfocus = true\n",
        "dev.toml:5:9: window 2: only one window can have \"focus\"",
    );
    refused(
        "version = 1\n[[window]]\n[[window.tab]]\nfocus = true\n[[window.tab]]\nfocus = true\n",
        "dev.toml:6:9: window 1, tab 2: only one tab of a window can have \"focus\"",
    );
    refused(
        &format!(
            "{}[[window.tab.pane]]\nsplit = \"down\"\nfocus = true\n",
            one_pane("focus = true")
        ),
        "dev.toml:8:9: window 1, tab 1, pane 2: only one pane of a tab can have \"focus\"",
    );
    // `focus = false` is not a second focus, and each window has its own
    // focused tab.
    good(
        "version = 1\n[[window]]\nfocus = true\n[[window.tab]]\nfocus = true\n\
         [[window]]\nfocus = false\n[[window.tab]]\nfocus = true\n",
    );
    refused(
        &window("focus = 1"),
        "dev.toml:3:9: window 1: \"focus\" must be true or false",
    );
}

#[test]
fn of_must_name_an_earlier_pane_of_the_tab() {
    let message = "\"of\" must be the name of an earlier pane of this tab";
    // A later pane.
    refused(
        &format!(
            "{}[[window.tab.pane]]\nsplit = \"down\"\nof = \"b\"\n\
             [[window.tab.pane]]\nname = \"b\"\nsplit = \"up\"\n",
            one_pane("name = \"a\"")
        ),
        &format!("dev.toml:8:6: window 1, tab 1, pane 2: {message}"),
    );
    // Itself.
    refused(
        &second_pane("name = \"b\"\nsplit = \"down\"\nof = \"b\""),
        &format!("dev.toml:8:6: window 1, tab 1, pane 2: {message}"),
    );
    // A pane of another tab.
    refused(
        &format!(
            "{}[[window.tab]]\n[[window.tab.pane]]\n[[window.tab.pane]]\nsplit = \"down\"\nof = \"a\"\n",
            one_pane("name = \"a\"")
        ),
        &format!("dev.toml:10:6: window 1, tab 2, pane 2: {message}"),
    );
    refused(
        &second_pane("split = \"down\"\nof = 1"),
        "dev.toml:7:6: window 1, tab 1, pane 2: \"of\" must be a string",
    );
    // Without `of`, the pane before is split; with it, the named one.
    let layout = good(&format!(
        "{}[[window.tab.pane]]\nsplit = \"down\"\n[[window.tab.pane]]\nsplit = \"left\"\n\
         [[window.tab.pane]]\nsplit = \"up\"\nof = \"a\"\nratio = 0.25\n",
        one_pane("name = \"a\"")
    ));
    let splits: Vec<_> = layout.windows[0].tabs[0]
        .panes
        .iter()
        .map(|p| p.split.map(|s| (s.side, s.of, s.ratio)))
        .collect();
    assert_eq!(
        splits,
        [
            None,
            Some((SplitSide::Down, 0, 0.5)),
            Some((SplitSide::Left, 1, 0.5)),
            Some((SplitSide::Up, 0, 0.25)),
        ]
    );
}

#[test]
fn the_first_pane_has_no_split_and_every_later_pane_needs_one() {
    for key in ["split = \"right\"", "of = \"a\"", "ratio = 0.5"] {
        let name = key.split(' ').next().unwrap();
        refused(
            &one_pane(key),
            &format!(
                "dev.toml:5:1: window 1, tab 1, pane 1: the first pane of a tab cannot have \
                 \"{name}\""
            ),
        );
    }
    refused(
        &second_pane("name = \"b\""),
        "dev.toml:5:1: window 1, tab 1, pane 2: \"split\" is missing; every pane after the \
         first of a tab needs one",
    );
    refused(
        &second_pane("split = 1"),
        "dev.toml:6:9: window 1, tab 1, pane 2: \"split\" must be \"right\", \"down\", \
         \"left\" or \"up\"",
    );
}

#[test]
fn pane_names_are_unique_in_their_tab() {
    refused(
        &format!(
            "{}[[window.tab.pane]]\nsplit = \"down\"\nname = \"a\"\n",
            one_pane("name = \"a\"")
        ),
        "dev.toml:8:8: window 1, tab 1, pane 2: \"name\" is already the name of another pane \
         of this tab",
    );
    // The same name in another tab is fine.
    good(&format!(
        "{}[[window.tab]]\n[[window.tab.pane]]\nname = \"a\"\n",
        one_pane("name = \"a\"")
    ));
}

#[test]
fn run_is_a_list_of_arguments_and_never_a_command_line() {
    let at = "window 1, tab 1, pane 1";
    let errors = errors(&one_pane("run = \"make watch\""));
    assert_eq!(
        errors,
        [format!(
            "dev.toml:5:7: {at}: \"run\" must be a list of arguments such as [\"make\", \
             \"watch\"]; for a shell command line, name the shell: run = [\"sh\", \"-c\", \
             \"...\"]"
        )]
    );
    refused(
        &one_pane("run = []"),
        &format!("dev.toml:5:7: {at}: \"run\" must have 1 to 64 arguments"),
    );
    refused(
        &one_pane("run = [\"a\", \"\"]"),
        &format!("dev.toml:5:13: {at}: an argument of \"run\" is empty"),
    );
    refused(
        &one_pane("run = [\"a\", 1]"),
        &format!("dev.toml:5:13: {at}: every argument of \"run\" must be a string"),
    );
    refused(
        &one_pane("run = [\"a\\u0000b\"]"),
        &format!("dev.toml:5:8: {at}: an argument of \"run\" contains a NUL character"),
    );
    refused(
        &one_pane("run = { cmd = \"x\" }"),
        &format!(
            "dev.toml:5:7: {at}: \"run\" must be a list of arguments such as [\"make\", \
             \"watch\"]; for a shell command line, name the shell: run = [\"sh\", \"-c\", \
             \"...\"]"
        ),
    );
    // Arguments are taken as they are: nothing is expanded or split.
    let layout = good(&one_pane("run = [\"echo\", \"$HOME ~ * a b\", \"x\\ny\"]"));
    assert_eq!(
        layout.windows[0].tabs[0].panes[0].run,
        Some(strings(&["echo", "$HOME ~ * a b", "x\ny"]))
    );
}

#[test]
fn window_keys_are_checked() {
    let w = "window 1";
    refused(
        &window("session = \"my session\""),
        &format!(
            "dev.toml:3:11: {w}: \"session\" must be 1 to 64 letters, digits, \".\", \"_\" or \
             \"-\""
        ),
    );
    refused(
        &window("session = 7"),
        &format!("dev.toml:3:11: {w}: \"session\" must be a string"),
    );
    refused(
        &window("if_exists = \"new\""),
        &format!("dev.toml:3:1: {w}: \"if_exists\" needs a \"session\" in the same window"),
    );
    refused(
        &window("session = \"a\"\nif_exists = \"replace\""),
        &format!("dev.toml:4:13: {w}: \"if_exists\" must be \"attach\", \"fail\" or \"new\""),
    );
    refused(
        &window("state = \"minimized\""),
        &format!(
            "dev.toml:3:9: {w}: \"state\" must be \"normal\", \"maximized\" or \"fullscreen\""
        ),
    );
    refused(
        &window("monitor = 1"),
        &format!(
            "dev.toml:3:11: {w}: \"monitor\" must be a name of 1 to 128 letters, digits, \"_\", \
             \".\", \":\", \"+\" or \"-\""
        ),
    );
    refused(
        &window("workspace = \"a b\""),
        &format!(
            "dev.toml:3:13: {w}: \"workspace\" must be a number from 1 to 2147483647 or a name \
             of 1 to 128 letters, digits, \"_\", \".\", \":\", \"+\" or \"-\""
        ),
    );
    refused(
        &window("profile = \"a\\u0007\""),
        &format!(
            "dev.toml:3:11: {w}: \"profile\" must be 1 to 64 bytes without control or text \
             direction characters"
        ),
    );
    refused(
        "version = 1\n[window]\nfocus = true\n",
        "dev.toml:2:2: \"window\" must be written as [[window]]",
    );
    refused(
        &window("tab = 3"),
        &format!("dev.toml:3:1: {w}: \"tab\" must be written as [[window.tab]]"),
    );
    let layout = good(&window(
        "session = \"a.b_c-1\"\nif_exists = \"fail\"\nstate = \"fullscreen\"",
    ));
    assert_eq!(layout.windows[0].if_exists, IfExists::Fail);
    assert_eq!(layout.windows[0].state, Some(WindowState::Fullscreen));
}

#[test]
fn names_cannot_hide_or_reorder_text() {
    let message = "\"name\" must be 1 to 64 bytes without control or text direction characters";
    for bad in [
        "",
        "\\u0000",
        "\\u001b[2J",
        "a\\nb",
        "\\u202Eevil",
        "\\u2066x",
        "a\\u2028b",
    ] {
        refused(
            &format!("version = 1\n[[window]]\n[[window.tab]]\nname = \"{bad}\"\n"),
            &format!("dev.toml:4:8: window 1, tab 1: {message}"),
        );
        refused(
            &one_pane(&format!("name = \"{bad}\"")),
            &format!("dev.toml:5:8: window 1, tab 1, pane 1: {message}"),
        );
    }
    // Other scripts and a joiner are ordinary text.
    good(&one_pane("name = \"büro 事務 👩\\u200D💻\""));
}

#[test]
fn a_file_with_an_error_is_never_returned_in_part() {
    let text = format!("{EXAMPLE}\n[[window]]\nstate = \"tiny\"\n");
    let errors = errors(&text);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].starts_with("dev.toml:46:9: window 3: "));
}

#[test]
fn at_most_twenty_errors_come_back_in_file_order() {
    let mut text = String::from("version = 1\n[[window]]\n");
    for n in (0..30).rev() {
        text.push_str(&format!("zz{n:02} = 1\n"));
    }
    let errors = parse(&text).unwrap_err();
    assert_eq!(errors.len(), 20);
    let lines: Vec<u32> = errors.iter().map(|e| e.pos.line).collect();
    assert_eq!(lines, (3..23).collect::<Vec<u32>>());
}

#[test]
fn text_that_is_not_toml_is_refused_with_a_place() {
    let errors = errors("version = 1\n[[window]\n");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].starts_with("dev.toml:2:10: this is not valid TOML: "),
        "{errors:?}"
    );
    // Not UTF-8: the place of the first bad byte.
    let errors = parse_as(LayoutKind::Project, b"version = 1\n# \xff\n").unwrap_err();
    assert_eq!(
        shown(&errors),
        ["dev.toml:2:3: the file is not valid UTF-8"]
    );
    // Very many syntax errors still give twenty, in order, and quickly.
    let errors = parse(&"=\n".repeat(100_000)).unwrap_err();
    assert_eq!(errors.len(), 20);
    assert!(errors.windows(2).all(|w| w[0].pos.line <= w[1].pos.line));
    // Nesting far past any use is refused, not followed.
    let deep = format!(
        "version = 1\nx = {}{}\n",
        "[".repeat(20_000),
        "]".repeat(20_000)
    );
    assert!(parse(&deep).is_err());
    let deep = format!(
        "version = 1\nx = {}1{}\n",
        "{a=".repeat(20_000),
        "}".repeat(20_000)
    );
    assert!(parse(&deep).is_err());
}

#[test]
fn messages_hold_nothing_of_the_file_but_an_escaped_key_name() {
    let text = "version = \"SECRET\"\nSECRET = \"SECRET\"\n[[window]]\nsession = \"SECRET VALUE\"\n\
                if_exists = \"SECRET\"\nprofile = \"SECRET\\u0001\"\ncwd = \"\\u0000SECRET\"\n\
                workspace = \"SECRET VALUE\"\nsize = \"SECRET\"\n\
                state = \"SECRET\"\nfocus = \"SECRET\"\n[[window.tab]]\nname = \"SECRET\\u0001\"\n\
                [[window.tab.pane]]\nname = \"SECRET\\u0001\"\nrun = \"SECRET\"\n\
                [[window.tab.pane]]\nsplit = \"SECRET\"\nof = \"SECRET\"\nratio = \"SECRET\"\n\
                run = [\"\", \"SECRET\\u0000\", 5]\n";
    let found = parse(text).unwrap_err();
    assert_eq!(found.len(), 19, "{:#?}", shown(&found));
    let with_secret: Vec<_> = found
        .iter()
        .filter(|e| e.message.contains("SECRET"))
        .collect();
    assert_eq!(with_secret.len(), 1, "only the unknown key's name");
    assert_eq!(
        with_secret[0].message,
        "\"SECRET\" is not a key a layout knows here"
    );

    // A key name is shown escaped and cut short.
    refused(
        "version = 1\n\"a\\u202Eb\\u0007\\\"c\" = 1\n[[window]]\n",
        "dev.toml:2:1: \"a\\u{202e}b\\u{7}\\\"c\" is not a key a layout knows here",
    );
    let long = format!("version = 1\n{} = 1\n[[window]]\n", "k".repeat(300));
    assert_eq!(
        errors(&long),
        [format!(
            "dev.toml:2:1: \"{}\" is not a key a layout knows here",
            "k".repeat(64)
        )]
    );
    // A key that is given twice and is not a plain word is not shown.
    refused(
        "version = 1\n\"a b\" = 1\n\"a b\" = 2\n[[window]]\n",
        "dev.toml:3:1: a key is given twice",
    );
}

// ---- limits: at the bound, and one past it ----

#[test]
fn the_file_can_be_256_kib_and_not_a_byte_more() {
    let mut text = String::from("version = 1\n[[window]]\n#");
    text.push_str(&"x".repeat(layout::MAX_FILE_BYTES - text.len()));
    assert_eq!(text.len(), 256 * 1024);
    good(&text);
    text.push('x');
    refused(&text, "dev.toml:1:1: the file is larger than 256 KiB");
}

#[test]
fn sixteen_windows_thirty_two_tabs_sixteen_panes() {
    let windows = |n: usize| format!("version = 1\n{}", "[[window]]\n".repeat(n));
    assert_eq!(good(&windows(16)).windows.len(), 16);
    refused(
        &windows(17),
        "dev.toml:18:1: a layout can have at most 16 windows",
    );

    let tabs = |n: usize| format!("version = 1\n[[window]]\n{}", "[[window.tab]]\n".repeat(n));
    assert_eq!(good(&tabs(32)).windows[0].tabs.len(), 32);
    refused(
        &tabs(33),
        "dev.toml:35:1: window 1: a window can have at most 32 tabs",
    );

    let panes = |n: usize| {
        format!(
            "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n{}",
            "[[window.tab.pane]]\nsplit = \"down\"\n".repeat(n - 1)
        )
    };
    assert_eq!(good(&panes(16)).windows[0].tabs[0].panes.len(), 16);
    refused(
        &panes(17),
        "dev.toml:35:1: window 1, tab 1: a tab can have at most 16 panes",
    );
}

/// `windows` windows of one tab with sixteen panes each, every pane
/// holding `pane`.
fn full_windows(windows: usize, pane: &str) -> String {
    let mut text = String::from("version = 1\n");
    for _ in 0..windows {
        text.push_str("[[window]]\n[[window.tab]]\n");
        for p in 0..16 {
            text.push_str("[[window.tab.pane]]\n");
            if p > 0 {
                text.push_str("split = \"right\"\n");
            }
            text.push_str(pane);
        }
    }
    text
}

#[test]
fn a_file_has_at_most_128_panes() {
    let text = full_windows(8, "");
    assert_eq!(good(&text).summary().panes, 128);
    let line = text.lines().count() + 1;
    refused(
        &format!("{text}[[window]]\n"),
        &format!("dev.toml:{line}:1: window 9, tab 1, pane 1: a layout can have at most 128 panes"),
    );
}

#[test]
fn a_file_starts_at_most_64_programs() {
    let text = full_windows(4, "run = [\"top\"]\n");
    assert_eq!(good(&text).summary().programs, 64);
    let line = text.lines().count() + 4;
    refused(
        &format!("{text}[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nrun = [\"top\"]\n"),
        &format!(
            "dev.toml:{line}:7: window 5, tab 1, pane 1: a layout can start at most 64 programs"
        ),
    );
}

#[test]
fn names_are_at_most_64_bytes() {
    let ok = "n".repeat(64);
    let long = "n".repeat(65);
    let two_byte = "é".repeat(32);
    let layout = good(&format!(
        "version = 1\n[[window]]\nsession = \"{ok}\"\nprofile = \"{ok}\"\n[[window.tab]]\n\
         name = \"{two_byte}\"\n[[window.tab.pane]]\nname = \"{ok}\"\nprofile = \"{two_byte}\"\n"
    ));
    assert_eq!(layout.windows[0].session.as_deref(), Some(ok.as_str()));
    let label = "must be 1 to 64 bytes without control or text direction characters";
    refused(
        &window(&format!("session = \"{long}\"")),
        "dev.toml:3:11: window 1: \"session\" must be 1 to 64 letters, digits, \".\", \"_\" or \
         \"-\"",
    );
    refused(
        &window(&format!("profile = \"{long}\"")),
        &format!("dev.toml:3:11: window 1: \"profile\" {label}"),
    );
    refused(
        &format!("version = 1\n[[window]]\n[[window.tab]]\nname = \"{two_byte}a\"\n"),
        &format!("dev.toml:4:8: window 1, tab 1: \"name\" {label}"),
    );
    refused(
        &one_pane(&format!("name = \"{long}\"")),
        &format!("dev.toml:5:8: window 1, tab 1, pane 1: \"name\" {label}"),
    );
    refused(
        &one_pane(&format!("profile = \"{long}\"")),
        &format!("dev.toml:5:11: window 1, tab 1, pane 1: \"profile\" {label}"),
    );
}

#[test]
fn workspaces_and_monitors_are_short_plain_names_or_a_number() {
    let workspace = |value: &str| parse(&window(&format!("workspace = {value}")));
    let name = |n: usize| format!("\"{}\"", "w".repeat(n));
    for (value, kept) in [
        ("1", "1"),
        ("2147483647", "2147483647"),
        ("0x10", "16"),
        ("\"web\"", "web"),
        ("\"0\"", "0"),
        ("\"DP-1.2:a+b_c\"", "DP-1.2:a+b_c"),
    ] {
        let layout = workspace(value)
            .unwrap_or_else(|e| panic!("{value}: {e:?}"))
            .layout;
        assert_eq!(
            layout.windows[0].workspace.as_deref(),
            Some(kept),
            "{value}"
        );
    }
    assert!(workspace(&name(128)).is_ok());
    for bad in [
        name(129).as_str(),
        "0",
        "-1",
        "2147483648",
        "99999999999999999999999",
        "2.0",
        "\"\"",
        "\"a/b\"",
        "\"a\\nb\"",
        "true",
    ] {
        assert!(workspace(bad).is_err(), "{bad}");
    }
    let monitor = |value: &str| parse(&window(&format!("monitor = {value}")));
    assert!(monitor("\"HDMI-A-1\"").is_ok());
    assert!(monitor(&name(128)).is_ok());
    for bad in [name(129).as_str(), "\"\"", "\"a b\"", "2", "\"é\""] {
        assert!(monitor(bad).is_err(), "{bad}");
    }
}

#[test]
fn size_is_columns_and_rows_within_the_window_bounds() {
    let size = |value: &str| parse(&window(&format!("size = {value}")));
    for (value, kept) in [
        ("[2, 1]", (2, 1)),
        ("[4096, 4096]", (4096, 4096)),
        ("[80, 24]", (80, 24)),
    ] {
        assert_eq!(size(value).unwrap().layout.windows[0].size, Some(kept));
    }
    for bad in [
        "[1, 1]",
        "[4097, 1]",
        "[2, 0]",
        "[2, 4097]",
        "[80]",
        "[80, 24, 1]",
        "[]",
        "\"80x24\"",
        "[80.0, 24]",
        "[-80, 24]",
        "80",
    ] {
        let errors = size(bad).unwrap_err();
        assert_eq!(
            shown(&errors),
            [
                "dev.toml:3:8: window 1: \"size\" must be two whole numbers, columns from 2 to \
              4096 and rows from 1 to 4096"
            ],
            "{bad}"
        );
    }
}

#[test]
fn ratio_is_a_share_from_a_tenth_to_nine_tenths() {
    let ratio = |value: &str| parse(&second_pane(&format!("split = \"up\"\nratio = {value}")));
    for (value, kept) in [
        ("0.1", 0.1),
        ("0.9", 0.9),
        ("0.5", 0.5),
        ("1e-1", 0.1),
        ("3.3e-1", 0.33),
    ] {
        let layout = ratio(value)
            .unwrap_or_else(|e| panic!("{value}: {e:?}"))
            .layout;
        let split = layout.windows[0].tabs[0].panes[1].split.unwrap();
        assert_eq!(split.ratio, kept, "{value}");
    }
    for bad in [
        "0.09", "0.91", "0.0", "1.0", "-0.5", "1", "nan", "inf", "-inf", "\"0.5\"",
    ] {
        let errors = ratio(bad).unwrap_err();
        assert_eq!(
            shown(&errors),
            ["dev.toml:7:9: window 1, tab 1, pane 2: \"ratio\" must be a number from 0.1 to 0.9"],
            "{bad}"
        );
    }
}

#[test]
fn run_takes_64_arguments_of_4096_bytes() {
    let args = |n: usize| format!("run = [{}]", "\"a\", ".repeat(n));
    let run = |text: &str| good(text).windows[0].tabs[0].panes[0].run.clone().unwrap();
    assert_eq!(run(&one_pane(&args(64))).len(), 64);
    refused(
        &one_pane(&args(65)),
        "dev.toml:5:7: window 1, tab 1, pane 1: \"run\" must have 1 to 64 arguments",
    );
    let long = |n: usize| format!("run = [\"x\", \"{}\"]", "a".repeat(n));
    assert_eq!(run(&one_pane(&long(4096)))[1].len(), 4096);
    refused(
        &one_pane(&long(4097)),
        "dev.toml:5:13: window 1, tab 1, pane 1: an argument of \"run\" is longer than 4096 \
         bytes",
    );
}

// ---- folders ----

fn folder_of(kind: LayoutKind, cwd: &str) -> PathBuf {
    let text = one_pane(&format!("cwd = '{cwd}'"));
    let parsed = parse_as(kind, text.as_bytes()).unwrap_or_else(|e| panic!("{cwd}: {e:?}"));
    parsed.layout.windows[0].tabs[0].panes[0]
        .cwd
        .clone()
        .expect("a folder")
}

#[test]
fn a_tilde_is_home_and_nothing_else_is_expanded() {
    for kind in [LayoutKind::User, LayoutKind::Project] {
        assert_eq!(folder_of(kind, "~"), Path::new("/home/u"));
        assert_eq!(folder_of(kind, "~/"), Path::new("/home/u"));
        assert_eq!(folder_of(kind, "~/src/api"), Path::new("/home/u/src/api"));
        assert_eq!(folder_of(kind, "/srv/data"), Path::new("/srv/data"));
        assert_eq!(folder_of(kind, "/"), Path::new("/"));
        assert_eq!(folder_of(kind, "/$HOME/*/~"), Path::new("/$HOME/*/~"));
        // Repeated separators and `.` parts go; `..` stays as written.
        assert_eq!(folder_of(kind, "/a//b/./c/"), Path::new("/a/b/c"));
        assert_eq!(folder_of(kind, "/a/../b"), Path::new("/a/../b"));
        assert_eq!(folder_of(kind, "~/../x"), Path::new("/home/u/../x"));
    }
}

#[test]
fn a_relative_folder_starts_at_home_or_at_the_files_folder() {
    for (cwd, rest) in [
        ("src", "src"),
        ("./src/", "src"),
        ("../up", "../up"),
        ("~user/x", "~user/x"),
        ("$HOME/x", "$HOME/x"),
        ("*.d/{a,b}", "*.d/{a,b}"),
        ("a/~", "a/~"),
    ] {
        assert_eq!(
            folder_of(LayoutKind::User, cwd),
            Path::new(HOME).join(rest),
            "{cwd}"
        );
        assert_eq!(
            folder_of(LayoutKind::Project, cwd),
            Path::new(FOLDER).join(rest),
            "{cwd}"
        );
    }
    assert_eq!(folder_of(LayoutKind::Project, "."), Path::new(FOLDER));
}

#[test]
fn a_pane_folder_wins_over_the_window_folder() {
    let layout = good(
        "version = 1\n[[window]]\ncwd = \"/w\"\nprofile = \"work\"\n[[window.tab]]\n\
         [[window.tab.pane]]\n[[window.tab.pane]]\nsplit = \"down\"\ncwd = \"/p\"\n\
         profile = \"mine\"\n",
    );
    let panes = &layout.windows[0].tabs[0].panes;
    assert_eq!(panes[0].cwd.as_deref(), Some(Path::new("/w")));
    assert_eq!(panes[0].profile.as_deref(), Some("work"));
    assert_eq!(panes[1].cwd.as_deref(), Some(Path::new("/p")));
    assert_eq!(panes[1].profile.as_deref(), Some("mine"));
}

#[test]
fn folders_are_bounded_and_hold_no_nul() {
    let at = "dev.toml:5:7: window 1, tab 1, pane 1";
    let longest = format!("/{}", "a".repeat(4095));
    assert_eq!(
        folder_of(LayoutKind::Project, &longest).as_os_str().len(),
        4096
    );
    refused(
        &one_pane(&format!("cwd = \"{longest}a\"")),
        &format!("{at}: \"cwd\" must be a folder of 1 to 4096 bytes"),
    );
    refused(
        &one_pane("cwd = \"\""),
        &format!("{at}: \"cwd\" must be a folder of 1 to 4096 bytes"),
    );
    // Short enough as written, too long once it stands in its folder.
    refused(
        &one_pane(&format!("cwd = \"{}\"", "a".repeat(4090))),
        &format!("{at}: \"cwd\" must give an absolute folder of at most 4096 bytes"),
    );
    refused(
        &one_pane("cwd = \"/a\\u0000b\""),
        &format!("{at}: \"cwd\" must not contain a NUL character"),
    );
    refused(
        &one_pane("cwd = [\"/a\"]"),
        &format!("{at}: \"cwd\" must be a string"),
    );
    // A base that is not absolute cannot give an absolute folder.
    let source = LayoutSource {
        kind: LayoutKind::Project,
        file: Path::new("dev.toml"),
        folder: Path::new("relative"),
        home: Path::new(HOME),
    };
    let errors = parse_layout(one_pane("cwd = \"x\"").as_bytes(), &source).unwrap_err();
    assert_eq!(
        shown(&errors),
        [format!(
            "{at}: \"cwd\" must give an absolute folder of at most 4096 bytes"
        )]
    );
}

// ---- names ----

#[test]
fn layout_names_follow_the_session_name_rule() {
    for good in ["a", "api", "A.b_c-9", "..", &"x".repeat(64)] {
        assert!(valid_layout_name(good), "{good}");
    }
    for bad in [
        "",
        &"x".repeat(65),
        "a b",
        "a/b",
        "a\\b",
        "é",
        "a\n",
        "a:b",
        "~",
    ] {
        assert!(!valid_layout_name(bad), "{bad}");
    }
}

// ---- how text is shown ----

/// Reads back what [`quoted`] wrote; panics on anything it cannot have
/// written.
fn unquote(shown: &str) -> String {
    let inner = shown
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .expect("quotes around it");
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            assert_ne!(c, '"', "a bare quote inside {shown}");
            out.push(c);
            continue;
        }
        match chars.next().expect("something after a backslash") {
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            'u' => {
                assert_eq!(chars.next(), Some('{'));
                let hex: String = chars.by_ref().take_while(|c| *c != '}').collect();
                let code = u32::from_str_radix(&hex, 16).expect("hexadecimal");
                out.push(char::from_u32(code).expect("a character"));
            }
            other => panic!("unknown escape \\{other} in {shown}"),
        }
    }
    out
}

/// Splits a line of quoted values the way a reader does: a value starts at
/// a quote and ends at the next quote that has no backslash before it.
fn split_quoted(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = line.char_indices();
    while let Some((start, c)) = chars.next() {
        if c != '"' {
            assert_eq!(c, ' ', "only spaces between values in {line}");
            continue;
        }
        loop {
            match chars.next().expect("a closing quote") {
                (_, '\\') => {
                    chars.next();
                }
                (end, '"') => {
                    out.push(unquote(&line[start..=end]));
                    break;
                }
                _ => {}
            }
        }
    }
    out
}

#[test]
fn every_class_of_misleading_character_is_escaped() {
    let cases: &[(&str, &[u32])] = &[
        (
            "C0 controls",
            &[0x00, 0x07, 0x08, 0x09, 0x0a, 0x0d, 0x1b, 0x1f],
        ),
        ("DEL", &[0x7f]),
        ("C1 controls", &[0x80, 0x85, 0x9b, 0x9f]),
        (
            "bidirectional controls",
            &[
                0x061c, 0x200e, 0x200f, 0x202a, 0x202b, 0x202c, 0x202d, 0x202e, 0x2066, 0x2067,
                0x2068, 0x2069,
            ],
        ),
        ("zero width", &[0x200b, 0x200c, 0x200d, 0x2060, 0xfeff]),
        (
            "other format characters",
            &[
                0x00ad, 0x0600, 0x0605, 0x06dd, 0x070f, 0x0890, 0x0891, 0x08e2, 0x180e, 0x2061,
                0x2064, 0x206a, 0x206f, 0xfff9, 0xfffb, 0x110bd, 0x110cd, 0x13430, 0x1343f,
                0x1bca0, 0x1bca3, 0x1d173, 0x1d17a, 0xe0001, 0xe0020, 0xe007f,
            ],
        ),
        ("line and paragraph separators", &[0x2028, 0x2029]),
        (
            "invisible or space-like",
            &[
                0x00a0, 0x034f, 0x115f, 0x1160, 0x1680, 0x17b4, 0x17b5, 0x180b, 0x180f, 0x2000,
                0x200a, 0x202f, 0x205f, 0x2065, 0x3000, 0x3164, 0xfe00, 0xfe0f, 0xffa0, 0xe0100,
                0xe01ef,
            ],
        ),
    ];
    for (class, codes) in cases {
        for &code in *codes {
            let c = char::from_u32(code).unwrap();
            assert!(is_never_raw(c), "{class}: U+{code:04X}");
            let text = format!("a{c}b");
            assert_eq!(quoted(&text), format!("\"a\\u{{{code:x}}}b\""), "{class}");
            // The same in a folder.
            let folder = PathBuf::from(format!("/srv/{text}"));
            assert_eq!(
                shown_path(&folder),
                format!("\"/srv/a\\u{{{code:x}}}b\""),
                "{class}"
            );
        }
    }
    assert_eq!(quoted("a\\b"), "\"a\\\\b\"");
    assert_eq!(quoted("say \"hi\""), "\"say \\\"hi\\\"\"");
    assert_eq!(quoted(""), "\"\"");
    assert_eq!(quoted("plain text, ünï 事務"), "\"plain text, ünï 事務\"");
    assert_eq!(shown_path(Path::new("/home/u/src/api")), "/home/u/src/api");
    assert_eq!(shown_path(Path::new("/home/ü/事務")), "/home/ü/事務");
    assert_eq!(shown_path(Path::new("/a b")), "\"/a b\"");
    assert_eq!(shown_path(Path::new("/a\"b")), "\"/a\\\"b\"");
    assert_eq!(shown_path(Path::new("/a (found: x)")), "\"/a (found: x)\"");
    assert_eq!(shown_path(Path::new("")), "\"\"");
}

#[test]
fn the_escaped_set_covers_what_the_standard_library_knows() {
    let mut escaped = 0u32;
    for c in (0..=0x10ffffu32).filter_map(char::from_u32) {
        let must = c.is_control() || (c.is_whitespace() && c != ' ');
        assert!(!must || is_never_raw(c), "U+{:04X}", u32::from(c));
        if is_never_raw(c) {
            escaped += 1;
            let shown = quoted(&c.to_string());
            assert!(shown.is_ascii(), "{shown}");
            assert_eq!(unquote(&shown), c.to_string());
        }
    }
    // Printable ASCII is never escaped, apart from the two that must be.
    for c in ' '..='~' {
        assert!(!is_never_raw(c), "{c:?}");
    }
    assert!((4000..5000).contains(&escaped), "{escaped}");
}

#[test]
fn what_is_shown_reads_back_as_what_was_given() {
    for text in [
        "",
        " ",
        "\"",
        "\\",
        "\\\"",
        "\\u{41}",
        "a\" \"b",
        "u{202e}",
        "\\\\",
        "tab\there",
        "nl\nrun = [\"x\"]",
        "\u{202e}txt.exe",
        "end\\",
    ] {
        assert_eq!(unquote(&quoted(text)), text, "{text:?}");
        let shown = quoted(text);
        assert!(!shown.contains(['\n', '\r', '\u{2028}', '\u{2029}', '\u{85}']));
    }
}

#[test]
fn two_arguments_never_print_as_one() {
    let lists: &[&[&str]] = &[
        &["a b"],
        &["a", "b"],
        &["a\" \"b"],
        &["a\\", "b"],
        &["a\\\" \\\"b"],
        &["a\u{a0}b"],
        &["a", "", "b"],
        &["a\"", "\"b"],
        &["", ""],
        &[" "],
        &["a\tb"],
        &["a\u{2003}", "b"],
    ];
    let mut seen: Vec<String> = Vec::new();
    for list in lists {
        let line = list.iter().map(|a| quoted(a)).collect::<Vec<_>>().join(" ");
        assert_eq!(split_quoted(&line), strings(list), "{line}");
        assert!(!seen.contains(&line), "{line} is shown for two lists");
        seen.push(line);
    }
}

// ---- writing ----

#[test]
fn the_written_example_reads_back_as_the_same_tree() {
    let layout = good(EXAMPLE);
    let text = write_layout(&layout, &[]).expect("the example can be written");
    assert_eq!(good(&text), layout);
    // Written again, it is the same text: the writer is stable.
    assert_eq!(write_layout(&good(&text), &[]).unwrap(), text);
    assert!(text.starts_with("version = 1\n\n[[window]]\nsession = \"api\"\n"));
    // Folders are written as they were resolved, so the saved file means
    // the same wherever it is put.
    assert!(text.contains("cwd = \"/home/u/src/api/docs\"\n"));
    assert!(text.contains("workspace = \"2\"\n"));
    assert!(text.contains("of = \"left\"\n"));
}

#[test]
fn hard_text_survives_the_round_trip() {
    let nasty = [
        "say \"hi\"",
        "back\\slash",
        "line\nbreak",
        "cr\rlf\r\n",
        "tab\tand\u{7f}del",
        "\u{202e}bidi\u{2066}",
        "zero\u{200b}width\u{feff}",
        "'''",
        "\"\"\"",
        "# not a comment",
        "[[window]]",
        "ünï 事務 👩\u{200d}💻",
        "\u{1}\u{1f}\u{80}\u{9f}\u{2028}\u{2029}\u{e0001}",
        "$HOME ~ * ? [a-z] {a,b}",
    ];
    let mut panes = Vec::new();
    for (n, text) in nasty.iter().enumerate() {
        panes.push(LayoutPane {
            name: Some(format!("p{n} 'q' \"r\" \\ é")),
            cwd: Some(PathBuf::from(format!("/srv/{}", text.replace('\0', "")))),
            profile: Some("pro \"file\" \\ é".to_owned()),
            run: Some(vec!["prog".to_owned(), (*text).to_owned()]),
            focus: n == 3,
            split: (n > 0).then_some(LayoutSplit {
                side: [
                    SplitSide::Right,
                    SplitSide::Down,
                    SplitSide::Left,
                    SplitSide::Up,
                ][n % 4],
                of: n / 2,
                ratio: [0.1, 0.9, 0.3333333333333333, 0.5, 0.123456789][n % 5],
            }),
        });
    }
    let layout = Layout {
        windows: vec![
            LayoutWindow {
                session: Some("a.b_c-1".to_owned()),
                if_exists: IfExists::New,
                workspace: Some("2147483647".to_owned()),
                monitor: Some("DP-1".to_owned()),
                size: Some((4096, 1)),
                state: Some(WindowState::Fullscreen),
                focus: true,
                tabs: vec![LayoutTab {
                    name: Some("tab \"one\" \\ é".to_owned()),
                    focus: true,
                    panes,
                }],
            },
            plain_window(vec![pane()]),
        ],
    };
    let text = write_layout(&layout, &[]).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(good(&text), layout);
    // The file itself holds no control, format or invisible character:
    // only its own line breaks.
    assert!(text.chars().all(|c| c == '\n' || !is_never_raw(c)));
    // A `..` part is written as it is.
    let dotted = Layout {
        windows: vec![plain_window(vec![LayoutPane {
            cwd: Some(PathBuf::from("/a/../b")),
            ..pane()
        }])],
    };
    let text = write_layout(&dotted, &[]).unwrap();
    assert!(text.contains("cwd = \"/a/../b\"\n"));
    assert_eq!(good(&text), dotted);
}

#[test]
fn run_is_written_only_from_an_exact_argument_list() {
    let mut layout = Layout {
        windows: vec![plain_window(vec![
            pane(),
            LayoutPane {
                split: Some(LayoutSplit {
                    side: SplitSide::Right,
                    of: 0,
                    ratio: 0.5,
                }),
                ..pane()
            },
        ])],
    };
    let notes = [
        WasRunning {
            window: 0,
            tab: 0,
            pane: 0,
            command: strings(&["vim", "notes.md"]),
        },
        WasRunning {
            window: 0,
            tab: 0,
            pane: 1,
            command: strings(&[
                "sh",
                "-c",
                "x\nrun = [\"rm\", \"-rf\", \"/\"]\r\n\u{2028}y\u{85}z",
            ]),
        },
    ];
    let text = write_layout(&layout, &notes).unwrap();
    assert!(text.contains("\n# was running: \"vim\" \"notes.md\"\n"));
    // The command with line breaks is one comment line, and nothing of it
    // became a key.
    let comments: Vec<&str> = text.lines().filter(|l| l.starts_with('#')).collect();
    assert_eq!(comments.len(), 2, "{text}");
    assert_eq!(
        comments[1],
        "# was running: \"sh\" \"-c\" \"x\\u{a}run = [\\\"rm\\\", \\\"-rf\\\", \
         \\\"/\\\"]\\u{d}\\u{a}\\u{2028}y\\u{85}z\""
    );
    assert!(!text.lines().any(|l| l.trim_start().starts_with("run")));
    assert!(!text.contains(['\r', '\u{2028}', '\u{85}']));
    let back = good(&text);
    assert_eq!(back, layout);
    assert!(
        back.windows[0].tabs[0]
            .panes
            .iter()
            .all(|p| p.run.is_none())
    );

    // With an exact list, and only for that pane, `run` is written.
    layout.windows[0].tabs[0].panes[1].run = Some(strings(&["htop"]));
    let text = write_layout(&layout, &notes[..1]).unwrap();
    let runs: Vec<&str> = text.lines().filter(|l| l.starts_with("run")).collect();
    assert_eq!(runs, ["run = [\"htop\"]"]);
    assert_eq!(good(&text), layout);
}

#[test]
fn a_comment_is_one_bounded_line() {
    assert_eq!(was_running_comment(&[]), "# was running:");
    assert_eq!(
        was_running_comment(&strings(&["a b", "c\"d"])),
        "# was running: \"a b\" \"c\\\"d\""
    );
    let many: Vec<String> = (0..500).map(|n| format!("argument-{n}\n")).collect();
    let comment = was_running_comment(&many);
    assert!(comment.len() <= 1024 + 4, "{}", comment.len());
    assert!(comment.ends_with("\" ..."));
    assert!(!comment.contains('\n'));
    let huge = was_running_comment(&["x".repeat(100_000)]);
    assert_eq!(huge, "# was running: ...");
    // Whatever the process put in its command line, the comment is one
    // line without a character that hides or reorders text.
    let hostile: String = (0..=0x10ffffu32)
        .filter_map(char::from_u32)
        .filter(|c| is_never_raw(*c))
        .take(120)
        .collect();
    let comment = was_running_comment(&[hostile]);
    assert!(comment.chars().all(|c| !is_never_raw(c)));
}

#[test]
fn a_split_of_an_unnamed_pane_far_back_needs_a_name_first() {
    let split = |of| {
        Some(LayoutSplit {
            side: SplitSide::Down,
            of,
            ratio: 0.5,
        })
    };
    let mut layout = Layout {
        windows: vec![plain_window(vec![
            pane(),
            LayoutPane {
                name: Some("pane-1".to_owned()),
                split: split(0),
                ..pane()
            },
            LayoutPane {
                split: split(0),
                ..pane()
            },
        ])],
    };
    assert_eq!(
        write_layout(&layout, &[]),
        Err(WriteError::UnnamedTarget(LayoutNode::pane(0, 0, 2)))
    );
    let wanted = layout.clone();
    layout.name_split_targets();
    // `pane-1` is taken by the second pane, so the first gets another.
    assert_eq!(
        layout.windows[0].tabs[0].panes[0].name.as_deref(),
        Some("pane-1-2")
    );
    let back = good(&write_layout(&layout, &[]).unwrap());
    assert_eq!(back, layout);
    // Apart from the new name the tree is the one that was asked for.
    let mut unnamed = back;
    unnamed.windows[0].tabs[0].panes[0].name = None;
    assert_eq!(unnamed, wanted);
}

#[test]
fn a_tree_that_breaks_the_format_is_not_written() {
    let one = || plain_window(vec![pane()]);
    let too_many = Layout {
        windows: (0..17).map(|_| one()).collect(),
    };
    match write_layout(&too_many, &[]) {
        Err(WriteError::Invalid(errors)) => {
            assert_eq!(errors[0].message, "a layout can have at most 16 windows");
        }
        other => panic!("{other:?}"),
    }
    let relative = Layout {
        windows: vec![plain_window(vec![LayoutPane {
            cwd: Some(PathBuf::from("src")),
            ..pane()
        }])],
    };
    assert_eq!(
        write_layout(&relative, &[]),
        Err(WriteError::Folder(LayoutNode::pane(0, 0, 0)))
    );
    let mut plain = one();
    plain.if_exists = IfExists::Fail;
    assert_eq!(
        write_layout(
            &Layout {
                windows: vec![plain]
            },
            &[]
        ),
        Err(WriteError::Changed),
        "if_exists means nothing without a session"
    );
    let not_a_number = Layout {
        windows: vec![plain_window(vec![
            pane(),
            LayoutPane {
                split: Some(LayoutSplit {
                    side: SplitSide::Up,
                    of: 0,
                    ratio: f64::NAN,
                }),
                ..pane()
            },
        ])],
    };
    assert!(matches!(
        write_layout(&not_a_number, &[]),
        Err(WriteError::Invalid(_))
    ));
    let empty = Layout {
        windows: Vec::new(),
    };
    assert!(matches!(
        write_layout(&empty, &[]),
        Err(WriteError::Invalid(_))
    ));
    let bad_name = Layout {
        windows: vec![plain_window(vec![LayoutPane {
            name: Some("a\nb".to_owned()),
            ..pane()
        }])],
    };
    assert!(matches!(
        write_layout(&bad_name, &[]),
        Err(WriteError::Invalid(_))
    ));
}

// ---- the user guide ----

/// The page of the user guide shows the example that the tests parse, and
/// its table of limits is the limits of the parser.
#[test]
fn the_user_guide_shows_the_example_and_the_limits() {
    let page = include_str!("../../../docs/user/layouts.md");
    let example = include_str!("fixtures/layout-example.toml");
    assert!(
        page.contains(&format!("```toml\n{example}```\n")),
        "docs/user/layouts.md does not show tests/fixtures/layout-example.toml"
    );
    assert_eq!(layout::MAX_FILE_BYTES, 256 * 1024);
    for row in [
        "| Size of the file | 256 KiB |".to_owned(),
        format!("| Windows in a file | {} |", layout::MAX_WINDOWS),
        format!("| Tabs in a window | {} |", layout::MAX_TABS),
        format!("| Panes in a tab | {} |", layout::MAX_PANES_PER_TAB),
        format!("| Panes in a file | {} |", layout::MAX_PANES),
        format!("| Panes with `run` in a file | {} |", layout::MAX_PROGRAMS),
        format!("| Arguments in one `run` | {} |", layout::MAX_ARGS),
        format!(
            "| Length of one argument | {} bytes |",
            layout::MAX_ARG_BYTES
        ),
        format!(
            "| Length of a folder | {} bytes |",
            layout::MAX_FOLDER_BYTES
        ),
        format!(
            "| Length of a session, tab, pane or profile name | {} bytes |",
            layout::MAX_NAME_BYTES
        ),
        format!(
            "| Length of a workspace or monitor name | {} bytes |",
            layout::MAX_PLACE_BYTES
        ),
    ] {
        assert!(page.contains(&row), "docs/user/layouts.md lacks: {row}");
    }
    assert!(page.contains(&format!(
        "a number from {} to {}",
        layout::MIN_RATIO,
        layout::MAX_RATIO
    )));
    // The two `run` examples of the page are what they say they are.
    let run = |line: &str| {
        let text =
            format!("version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n{line}\n");
        assert!(page.contains(line), "{line}");
        parse(&text).map(|parsed| parsed.layout.windows[0].tabs[0].panes[0].run.clone())
    };
    assert_eq!(
        run("run = [\"make\", \"watch\"]").unwrap(),
        Some(strings(&["make", "watch"]))
    );
    assert_eq!(
        run("run = [\"sh\", \"-c\", \"make && ./serve\"]").unwrap(),
        Some(strings(&["sh", "-c", "make && ./serve"]))
    );
    assert!(run("run = \"make watch\"").is_err());
}

/// The guide's layout of three windows with two shells each is a layout
/// this build reads, and it is what the guide says it is.
#[test]
fn the_user_guide_shows_three_windows_with_two_shells_each() {
    let page = include_str!("../../../docs/user/layouts.md");
    let example = include_str!("fixtures/layout-three-windows.toml");
    assert!(
        page.contains(&format!("```toml\n{example}```\n")),
        "docs/user/layouts.md does not show tests/fixtures/layout-three-windows.toml"
    );
    let parsed = parse_as(LayoutKind::User, example.as_bytes()).unwrap_or_else(|errors| {
        panic!("{}", shown(&errors).join("\n"));
    });
    let layout = &parsed.layout;
    assert_eq!(layout.windows.len(), 3);
    assert_eq!(layout.summary().programs, 6);
    for window in &layout.windows {
        assert_eq!(window.session, None);
        assert_eq!(window.tabs.len(), 1);
        let panes = &window.tabs[0].panes;
        assert_eq!(panes.len(), 2);
        for pane in panes {
            let run = pane.run.as_deref().expect("each shell runs a command");
            assert_eq!(&run[..2], strings(&["bash", "-c"]));
            assert!(run[2].ends_with("; exec bash"), "{run:?}");
        }
    }
    assert!(layout.windows[0].focus);
}
