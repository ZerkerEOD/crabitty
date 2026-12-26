//! The real program in a pseudoterminal (a pseudoconsole on Windows), with
//! private folders and repositories made by hand: the first question, the
//! list, "here" and back at the same row, and the terminal as it was
//! afterwards.

mod screen_support;

use std::path::Path;

use screen_support::program::{Private, Program};

/// Three repositories in a group, the other plugins off.
fn filled(name: &str, more: &str) -> Private {
    let p = Private::new(name);
    let code = p.root.join("code");
    for r in ["alpha", "beta", "gamma"] {
        p.repository(&code.join("group").join(r), &format!("on-{r}"));
    }
    p.config(&[&code], more, false);
    p
}

fn observed(p: &Program, what: &str) {
    println!("OBSERVED: {what}:\n{}", p.rows().join("\n"));
}

/// Broken, this shows a program that does not start on this system, does
/// not ask where the repositories are, or does not write the answer down.
#[test]
fn the_first_question_is_asked_and_kept() {
    let private = Private::new("ask");
    private.repository(&private.root.join("work").join("one"), "trunk");
    std::fs::write(private.config_file(), "").expect("an empty config");
    let p = Program::start(&private, &[], 100, 30);
    p.shows("Where are your repositories?");
    observed(&p, "the first question");
    // The current folder, `work`.
    p.typed("2");
    p.shows("trunk");
    observed(&p, "after the answer");
    let config = std::fs::read_to_string(private.config_file()).expect("config");
    assert!(config.contains("folders"), "{config}");
    p.typed("q");
    ended(&p);
}

/// Broken, this shows the list, the detail side or a resize not working on
/// this system's terminal.
#[test]
fn the_list_moves_filters_and_follows_the_size() {
    let private = filled("list", "");
    let mut p = Program::start(&private, &[], 140, 40);
    p.shows("group");
    p.typed("j");
    p.selected("group");
    p.typed("l");
    for r in ["on-alpha", "on-beta", "on-gamma"] {
        p.shows(r);
    }
    observed(&p, "at 140x40");
    p.typed("/bet");
    p.hides("on-gamma");
    p.selected("beta");
    p.typed("\r");
    p.typed("\x1b");
    p.shows("on-gamma");
    p.resize(100, 30);
    p.shows("on-gamma");
    observed(&p, "at 100x30");
    p.resize(60, 16);
    p.shows("d details");
    p.resize(40, 10);
    p.shows("Repositories needs");
    observed(&p, "at 40x10");
    p.resize(100, 30);
    p.shows("on-gamma");
    p.typed("?");
    p.shows("Keys");
    p.typed("?");
    p.hides("one screen");
    p.typed("q");
    ended(&p);
}

/// Broken, this shows a program run "here" that does not get the terminal
/// (its text is not seen, its keys are taken), or a screen that does not
/// come back, or comes back at another row.
#[test]
fn here_runs_a_program_and_comes_back_to_the_row() {
    let private = filled("here", "");
    let speaker = private.speaker("speaker", "IT RAN HERE");
    let editor = serde_json::to_string(&speaker.to_string_lossy()).expect("a string");
    private.config(
        &[&private.root.join("code")],
        &format!("open_in = \"here\"\neditor = {editor}"),
        false,
    );
    let at = private.root.join("code").join("group").join("beta");
    let p = Program::start(&private, &["--at", &at.to_string_lossy()], 100, 30);
    p.selected("beta");
    p.typed("e");
    p.shows("IT RAN HERE");
    observed(&p, "while the program runs");
    p.shows("NAME");
    p.selected("beta");
    observed(&p, "back again");
    // Nothing is left of the request.
    let left = requests(&private.root.0);
    assert!(left.is_empty(), "{left:?}");
    // A second time: the guardian does it as often as it is asked.
    p.typed("e");
    p.shows("IT RAN HERE");
    p.shows("NAME");
    p.selected("beta");
    p.typed("q");
    ended(&p);
}

/// Broken, this shows a pane that stands still for good after a shell run
/// "here" was killed: it had taken the terminal for its own group of
/// processes, and the screen coming back was stopped for touching it.
#[cfg(unix)]
#[test]
fn a_shell_killed_here_does_not_stop_the_screen() {
    let private = filled("killed", "open_in = \"here\"");
    let at = private.root.join("code").join("group").join("beta");
    let p = Program::start(&private, &["--at", &at.to_string_lossy()], 100, 30);
    p.selected("beta");
    p.typed("\r");
    p.hides("NAME");
    // The shell answers, so it has the terminal.
    p.typed("echo AT-$((40+2))\r");
    p.shows("AT-42");
    p.typed("kill -9 $$\r");
    p.shows("NAME");
    p.selected("beta");
    // The screen reads keys again.
    p.typed("k");
    p.selected("alpha");
    p.typed("q");
    ended(&p);
}

/// Broken, a press on the branch in the tab bar opens the screen on the
/// wrong row: the terminal says the real path of the repository, and the
/// location in the settings is a link to its folder.
#[cfg(unix)]
#[test]
fn it_opens_on_the_repository_when_the_location_is_a_link() {
    let private = filled("link", "");
    let real = private.root.join("code");
    let link = private.root.join("short");
    std::os::unix::fs::symlink(&real, &link).expect("a link");
    private.config(&[&link], "", false);
    let at = real.join("group").join("beta");
    let p = Program::start(&private, &["--at", &at.to_string_lossy()], 100, 30);
    p.shows("NAME");
    p.selected("beta");
    p.typed("q");
    ended(&p);
}

/// Broken, a program run "here" (a shell, an editor, an agent) misses the
/// first keys typed for it: the screen that made room for it was still
/// reading the terminal.
#[test]
fn a_program_here_gets_every_key_typed_for_it() {
    let private = filled("listen", "");
    let editor =
        serde_json::to_string(&private.listener("listener").to_string_lossy()).expect("a string");
    private.config(
        &[&private.root.join("code")],
        &format!("open_in = \"here\"\neditor = {editor}"),
        false,
    );
    let at = private.root.join("code").join("group").join("beta");
    let p = Program::start(&private, &["--at", &at.to_string_lossy()], 100, 30);
    for _ in 0..3 {
        p.selected("beta");
        // One piece with the key that opens it, one as soon as the screen
        // is gone, and one once the program asks.
        p.typed("eone ");
        p.hides("NAME");
        p.typed("two ");
        p.shows("READY");
        p.typed("three\r");
        p.shows("GOT [one two three]");
        observed(&p, "the line, said back");
        p.shows("NAME");
    }
    p.selected("beta");
    p.typed("q");
    ended(&p);
}

/// The request files anywhere below `dir`.
fn requests(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            found.extend(requests(&e.path()));
        } else if name.starts_with("here-") {
            found.push(name);
        }
    }
    found
}

#[cfg(unix)]
fn ended(p: &Program) {
    assert_eq!(p.restored(), 0);
}

/// A pseudoconsole has no shell around the program to ask afterwards: the
/// screen's last frame goes away with the alternate screen.
#[cfg(not(unix))]
fn ended(p: &Program) {
    p.hides("q quit");
    observed(p, "after leaving");
}

/// Broken, this shows the detail side missing on this system's terminal, in
/// the wrong place for the terminal's size, or not closing again.
#[test]
fn the_detail_side_at_three_sizes() {
    let private = filled("detail", "");
    let at = private.root.join("code").join("group").join("beta");
    let mut p = Program::start(&private, &["--at", &at.to_string_lossy()], 140, 40);
    p.selected("beta");
    // The branch of the row, and once more in its details.
    let twice = |t: &crabitty_vt_core::Terminal| {
        let all = screen_support::rows(t).join("\n");
        all.matches("on-beta").count() >= 2
    };
    p.wait("the details beside the list", |t| {
        twice(t)
            && screen_support::rows(t)
                .iter()
                .any(|r| r.contains("NAME") && r.contains("beta"))
    });
    observed(&p, "details beside the list, 140x40");
    p.resize(100, 34);
    p.wait("the details below the list", |t| {
        twice(t)
            && !screen_support::rows(t)
                .iter()
                .any(|r| r.contains("NAME") && r.contains("beta"))
    });
    observed(&p, "details below the list, 100x34");
    p.resize(80, 20);
    p.wait("no details", |t| !twice(t));
    p.shows("d details");
    p.typed("d");
    p.hides("NAME");
    p.shows("on-beta");
    observed(&p, "details as a page, 80x20");
    p.typed("d");
    p.shows("NAME");
    p.selected("beta");
    p.typed("q");
    ended(&p);
}

/// Broken, this shows the shell of "here" on Windows not started, started
/// in another folder, without the keys the person types, or the screen not
/// coming back when it ends.
#[cfg(windows)]
#[test]
fn here_is_the_command_interpreter_of_windows() {
    let private = filled("comspec", "open_in = \"here\"");
    let at = private.root.join("code").join("group").join("beta");
    println!("OBSERVED: COMSPEC {:?}", std::env::var_os("COMSPEC"));
    let p = Program::start(&private, &["--at", &at.to_string_lossy()], 100, 30);
    p.selected("beta");
    p.typed("\r");
    p.hides("NAME");
    // Says the folder's last name; the typed line itself does not hold it.
    p.typed("for %I in (.) do @echo AT-%~nxI\r");
    p.shows("AT-beta");
    observed(&p, "the shell, here");
    p.typed("exit\r");
    p.shows("NAME");
    p.selected("beta");
    // The screen reads keys again.
    p.typed("k");
    p.selected("alpha");
    p.typed("q");
    ended(&p);
}

/// Broken, this shows an editor that npm, scoop or the like installed as a
/// `.cmd` file said to be missing: the setting names it without the ending.
#[cfg(windows)]
#[test]
fn an_editor_is_found_without_its_ending() {
    let mut private = filled("ending", "");
    private.speaker("speaker", "FOUND BY ITS NAME");
    private.config(
        &[&private.root.join("code")],
        "open_in = \"here\"\neditor = \"speaker\"",
        false,
    );
    let folders = std::iter::once(private.root.join("bin")).chain(
        std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .collect::<Vec<_>>(),
    );
    let path = std::env::join_paths(folders).expect("a PATH");
    private.set("PATH", path);
    // Which types of file run is not the environment's to say.
    private.set("PATHEXT", ".EXE");
    let at = private.root.join("code").join("group").join("beta");
    let p = Program::start(&private, &["--at", &at.to_string_lossy()], 100, 30);
    p.selected("beta");
    p.typed("e");
    p.shows("FOUND BY ITS NAME");
    observed(&p, "the editor");
    p.shows("NAME");
    p.selected("beta");
    p.typed("q");
    ended(&p);
}
