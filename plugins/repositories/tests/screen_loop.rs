//! The screen's loop, driven as a terminal drives it: bytes in, frames read
//! back by our own engine, the reading side and the outside replaced by
//! doubles that record what they are asked. Runs the same on every system.

mod screen_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crabitty_gitread::status::Change;
use crabitty_plugin_repositories::model::*;
use crabitty_plugin_repositories::screen::app::{Page, Start};
use crabitty_plugin_repositories::screen::request::Back;
use crabitty_plugin_repositories::screen::run::Outcome;
use crabitty_plugin_repositories::screen::view_state::{Sort, ViewState};
use crabitty_plugin_repositories::settings::{EditError, OpenIn};
use crabitty_tui::probe::ProbeContext;
use crabitty_vt_core::Screen as Buffer;
use screen_support::*;

const UP: &str = "\x1b[A";
const DOWN: &str = "\x1b[B";
const RIGHT: &str = "\x1b[C";
const LEFT: &str = "\x1b[D";
const END: &str = "\x1b[F";

/// Below an absolute folder that is not there: nothing in it is touched.
fn root() -> PathBuf {
    std::env::temp_dir().join("rs-no-such-folder").join("code")
}

fn usual_setup() -> Setup {
    let r = root();
    Setup::new(settings(&[&r]), usual(&r).done())
}

fn at(rows: &[String], text: &str) -> usize {
    rows.iter()
        .position(|r| r.contains(text))
        .unwrap_or_else(|| panic!("{text} is not on:\n{}", rows.join("\n")))
}

/// Broken, this shows a first start that reads something nobody asked for,
/// or a question that leads nowhere: the folder chosen is not added, or the
/// list does not follow.
#[test]
fn the_first_run_asks_for_a_folder() {
    let scratch = Scratch::new("first");
    let work = scratch.join("work");
    std::fs::create_dir_all(work.join("deeper")).unwrap();
    let mut s = Setup::new(settings(&[]), Tree::new().done());
    s.start.cwd = Some(work.clone());
    let s = s.size(100, 30).start();
    s.shows("Where are your repositories?");
    s.shows("The folder above the current one");
    // A typed path that is not there comes back with the reason.
    s.typed("3");
    s.shows("Folder:");
    s.typed("nowhere\r");
    s.shows("There is no such folder.");
    s.typed("\x15deeper\r");
    s.until("the new location", |s| {
        let f = lock(&s.outside.settings).folders.clone();
        (f == [work.join("deeper")]).then_some(())
    });
    s.until("the reading side to hear of it", |s| {
        let a = lock(&s.asked);
        a.settings
            .as_ref()
            .is_some_and(|x| x.folders == [work.join("deeper")])
            .then_some(())
    });
    s.hides("Where are your repositories?");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a person who cannot leave the first question, or a
/// terminal left in the alternate screen.
#[test]
fn escape_leaves_the_first_question_and_the_terminal_is_restored() {
    let mut s = Setup::new(settings(&[]), Tree::new().done());
    s.start.cwd = Some(root());
    let s = s.size(80, 24).start();
    s.shows("Where are your repositories?");
    assert_eq!(lock(&s.engine).active_screen(), Buffer::Alternate);
    let engine = s.engine.clone();
    s.typed("\x1b");
    assert_eq!(s.end(), Outcome::Left);
    let t = lock(&engine);
    assert_eq!(t.active_screen(), Buffer::Primary);
    assert!(!t.input_modes().bracketed_paste);
}

/// Broken, this shows the tree not opening or closing, the cursor lost when
/// it does, or sums that are not those of the group.
#[test]
fn the_tree_opens_closes_and_moves() {
    let s = usual_setup().start();
    let rows = s.shows("tools");
    assert!(
        !rows.iter().any(|r| r.contains("phone")),
        "groups are closed"
    );
    let shell = &rows[at(&rows, "shell")];
    assert!(shell.contains("\u{25b8} shell"), "{shell}");
    assert!(shell.contains("2 of 2"), "{shell}");
    assert!(shell.contains("\u{25cf}1"), "an agent works there: {shell}");
    let notes = &rows[at(&rows, "notes")];
    assert!(notes.contains("!1") && notes.contains("main"), "{notes}");
    // Newest use first.
    assert!(at(&rows, "shell") < at(&rows, "tools"));
    assert!(at(&rows, "tools") < at(&rows, "notes"));
    s.typed(DOWN);
    s.selected("shell");
    s.typed(RIGHT);
    let rows = s.shows("phone");
    let term = &rows[at(&rows, " term ")];
    for part in ["~3", "+1", "\u{2191}2", "4m", "main"] {
        assert!(term.contains(part), "{part} in {term}");
    }
    // Behind, and how long ago that was asked.
    assert!(rows[at(&rows, "phone")].contains("\u{2193}3 2h"));
    s.typed("jl");
    let rows = s.shows("\u{21b3} lane");
    assert!(rows[at(&rows, "\u{21b3} lane")].contains("work/lane"));
    s.typed("j");
    s.selected("lane");
    // Left: to the repository, close it, to the group, close that.
    s.typed(LEFT);
    s.selected("term");
    s.typed("h");
    s.shows("\u{25b8} term");
    s.typed("hh");
    s.hides("phone");
    s.selected("shell");
    s.typed(END);
    s.selected("notes");
    s.typed(UP);
    s.selected("tools");
    only_theme_colours(&lock(&s.engine));
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a person who asked for a folder on some other row,
/// with no word about why.
#[test]
fn a_folder_in_no_location_is_said() {
    let mut setup = usual_setup();
    setup.start.at = Some(std::env::temp_dir().join("rs-elsewhere"));
    let s = setup.start();
    s.shows("is in none of your locations.");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
    // Below a repository: the repository.
    let mut setup = usual_setup();
    setup.start.at = Some(root().join("shell").join("phone").join("src"));
    let s = setup.start();
    s.selected("phone");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, a press on the branch in the tab bar opens the screen on the
/// wrong row with "in none of your locations": the terminal gives the real
/// path, and the location is written through a link.
#[cfg(unix)]
#[test]
fn a_folder_is_found_however_it_is_written() {
    let scratch = Scratch::new("spelled");
    let real = scratch.join("real");
    std::fs::create_dir_all(real.join("shell/phone/src")).unwrap();
    let link = scratch.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let opens = |location: &Path, more: Option<&Path>, at: PathBuf| {
        let mut t = usual(location);
        let mut folders = vec![location];
        if let Some(m) = more {
            t.add(None, NodeKind::Location, m);
            folders.push(m);
        }
        let mut setup = Setup::new(settings(&folders), t.done());
        setup.start.at = Some(at);
        let s = setup.start();
        s.selected("phone");
        let said = s.rows().iter().any(|r| r.contains("in none of your"));
        assert!(!said, "found and still said to be missing");
        s.typed("q");
        assert_eq!(s.end(), Outcome::Left);
    };
    // The location is a link, the folder is real, and below the repository.
    opens(&link, None, real.join("shell/phone/src"));
    opens(&link, None, real.join("shell/phone"));
    // The other way round.
    opens(&real, None, link.join("shell/phone"));
    // Two locations hold it, and it is listed under the first.
    let inner = scratch.join("inner");
    std::os::unix::fs::symlink(real.join("shell"), &inner).unwrap();
    opens(&real, Some(&inner), inner.join("phone"));
}

/// Broken, this shows find or a filter that leaves out what matches, keeps
/// what does not, or cannot be taken back.
#[test]
fn finding_and_filtering() {
    let s = usual_setup().start();
    s.shows("tools");
    s.typed("/PHO");
    let rows = s.wait("only phone", |r| {
        r.iter().any(|l| l.contains("phone")) && !r.iter().any(|l| l.contains("tools"))
    });
    assert!(rows[1].contains("Find: PHO"), "{}", rows[1]);
    s.selected("phone");
    s.typed("\r");
    s.shows("Escape clears");
    // One Escape clears, it does not leave.
    s.typed("\x1b");
    s.shows("tools");
    s.typed("c");
    let rows = s.hides("tools");
    assert!(rows[1].contains("Only: with changes"), "{}", rows[1]);
    assert!(rows.iter().any(|r| r.contains("\u{21b3} lane")), "opened");
    s.typed("u");
    let rows = s.hides("notes");
    assert!(rows[1].contains("with changes, not pushed"), "{}", rows[1]);
    at(&rows, " term ");
    s.typed("cu");
    s.shows("notes");
    s.typed("g");
    let rows = s.hides("notes");
    at(&rows, "tools");
    s.typed("g/zzz");
    s.shows("Nothing matches.");
    s.typed("\x1b");
    s.shows("notes");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a sort that does not sort, a flat list with groups in
/// it, or a pinned or hidden row that is not.
#[test]
fn sort_flat_pin_and_hide() {
    let s = usual_setup().start();
    s.shows("tools");
    s.typed("v");
    let rows = s.wait("the flat list", |r| {
        r.iter().any(|l| l.contains("term \u{21b3} lane"))
    });
    assert!(!rows.iter().any(|r| r.contains("\u{25b8}")));
    let order = |rows: &[String], names: &[&str]| {
        let at: Vec<usize> = names.iter().map(|n| at(rows, n)).collect();
        assert!(at.is_sorted(), "{names:?} on:\n{}", rows.join("\n"));
    };
    let sep = std::path::MAIN_SEPARATOR;
    let phone = format!("shell{sep}phone");
    order(&rows, &["\u{21b3} lane", "tools ", &phone, "notes "]);
    s.typed("s");
    s.shows("Sorted by changes.");
    order(&s.rows(), &["notes ", "tools "]);
    s.typed("s");
    s.shows("Sorted by name.");
    order(&s.rows(), &["notes ", &phone, "tools "]);
    // The last by name, to the top.
    s.typed(END);
    s.selected("tools");
    s.typed("p");
    let rows = s.shows("\u{2605} tools");
    order(&rows, &["\u{2605} tools", "notes "]);
    s.selected("tools");
    s.typed("x");
    s.shows("tools is hidden");
    s.hides("\u{2605} tools");
    s.typed("X");
    s.shows("\u{2605} tools hidden");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a detail side that is not there where there is room,
/// squeezes the list where there is none, or is about another row.
#[test]
fn the_detail_side_at_three_sizes() {
    let r = root();
    let mut t = usual(&r);
    let term = t.0.nodes.iter().position(|n| n.name == "term").unwrap() as NodeId;
    t.repo(term).paths = (0..14)
        .map(|i| PathFact {
            path: format!("src/file-{i}.rs"),
            change: Change::Changed,
        })
        .collect();
    let snap = t.done();
    let start = |cols, rows| {
        let mut s = Setup::new(settings(&[&r]), snap.clone());
        s.start.at = Some(r.join("shell").join("term"));
        s.size(cols, rows).start()
    };
    // Beside the list.
    let s = start(140, 40);
    s.selected("term");
    let rows = s.shows("Close the door behind");
    let bar = rows[4].chars().filter(|c| *c == '\u{2502}').count();
    assert_eq!(bar, 1, "one line between the two: {}", rows[4]);
    for part in [
        "follows origin/main",
        "\u{2191}2 commits not pushed",
        "Last used 4m ago, an agent",
        "src/file-11.rs",
        "and 2 more",
        "Worktrees",
    ] {
        at(&rows, part);
    }
    assert!(!rows.iter().any(|r| r.contains("src/file-12.rs")));
    let asked = lock(&s.asked).want_details.clone();
    assert!(asked.contains(&r.join("shell").join("term")), "{asked:?}");
    only_theme_colours(&lock(&s.engine));
    s.typed("d");
    s.hides("Close the door behind");
    s.typed("d");
    s.shows("Close the door behind");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
    // Below it.
    let s = start(100, 30);
    let rows = s.shows("follows origin/main");
    assert!(at(&rows, "follows origin/main") > at(&rows, "tools"));
    assert!(!rows[5].contains('\u{2502}'), "{}", rows[5]);
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
    // A page of its own.
    let s = start(60, 16);
    let rows = s.shows("d details");
    assert!(!rows.iter().any(|r| r.contains("follows")));
    s.typed("d");
    let rows = s.shows("follows origin/main");
    assert!(!rows.iter().any(|r| r.contains("tools")));
    // The page is longer than the screen: the moving keys move it.
    s.typed("\x1b[6~\x1b[6~\x1b[6~");
    s.shows("lane");
    s.typed("\x1b");
    s.shows("tools");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows garbage in a small pane in place of one plain
/// sentence, or a screen that does not come back when there is room again.
#[test]
fn too_small_says_so_and_a_larger_size_comes_back() {
    let s = usual_setup().size(80, 24).start();
    s.shows("tools");
    s.resize(59, 16);
    let rows = s.shows("Repositories needs 60 columns");
    assert!(!rows.iter().any(|r| r.contains("tools")));
    s.resize(60, 15);
    s.shows("by 15.");
    s.resize(10, 4);
    s.resize(1, 1);
    s.resize(60, 16);
    s.shows("tools");
    s.resize(30, 5);
    s.shows("Repositories needs");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a key that is not on the page of every key, or a page
/// that cannot be read to its end or closed.
#[test]
fn the_page_of_every_key() {
    let s = usual_setup().size(100, 70).start();
    s.shows("tools");
    s.typed("?");
    let rows = s.shows("trust it until its settings change");
    let all = rows.join("\n");
    for key in [
        "Enter", "e ", "a ", "r ", "o ", "/ ", "c ", "u ", "g ", "s ", "v ", "d ", "y ", "p ",
        "x ", "X ", "t ", "T ", "+ ", "- ", "R ", "Tab", "Space",
    ] {
        assert!(all.contains(&format!("\u{2502} {key}")), "{key} in\n{all}");
    }
    s.resize(60, 16);
    s.shows("Down shows more");
    for _ in 0..8 {
        s.typed("\x1b[6~");
    }
    s.shows("one step back");
    s.typed("\x1b");
    s.shows("tools");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows this plugin needing the agents plugin or the audit
/// log: a column for facts nobody gives, or a key that does nothing and
/// does not say why.
#[test]
fn without_the_agents_plugin_nothing_of_it_is_drawn() {
    let r = root();
    let mut t = usual(&r);
    t.0.agents = SourceState::Off;
    t.0.history = SourceState::NotReachable("It did not answer".into());
    t.0.agent_starts.clear();
    for n in &mut t.0.nodes {
        n.runs.clear();
    }
    let s = Setup::new(settings(&[&r]), t.done()).start();
    let rows = s.shows("tools");
    assert!(rows[1].contains("agents: off"), "{}", rows[1]);
    assert!(rows[1].contains("history: not reachable"), "{}", rows[1]);
    assert!(!rows.iter().any(|r| r.contains("AGENTS")));
    assert!(!rows.last().unwrap().contains("a agent"));
    for key in ["a", "r", "g"] {
        s.typed(key);
        s.shows("The agents plugin is switched off.");
        s.typed("s");
        s.shows("Sorted by");
    }
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
    let s = usual_setup().start();
    let rows = s.shows("tools");
    assert!(rows.iter().any(|r| r.contains("AGENTS")));
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a repository whose state is not known as one with
/// nothing to do, or asks about its settings without saying how to answer.
#[test]
fn what_is_not_known_is_said() {
    let r = root();
    let mut t = usual(&r);
    let id =
        |t: &Tree, name: &str| t.0.nodes.iter().position(|n| n.name == name).unwrap() as NodeId;
    let (tools, notes) = (id(&t, "tools"), id(&t, "notes"));
    t.repo(tools).read = ReadState::NotPlain(vec!["filter.f.clean".into()]);
    t.repo(notes).read = ReadState::Failed("It took too long".into());
    let top = t.0.roots[0];
    let kept = t.add(Some(top), NodeKind::Repository, &r.join("kept"));
    t.repo(kept).read = ReadState::Kept(NOW - DAY);
    t.repo(kept).changed = 8;
    let gitless = t.add(Some(top), NodeKind::Repository, &r.join("gitless"));
    t.repo(gitless).read = ReadState::NoGit;
    let mut setup = Setup::new(settings(&[&r]), t.done());
    setup.start.at = Some(r.join("tools"));
    let s = setup.start();
    let rows = s.shows("filter.f.clean");
    assert!(rows[at(&rows, " tools ")].contains("asks first"));
    assert!(rows[at(&rows, " notes ")].contains("! not read"));
    assert!(rows[at(&rows, " kept ")].contains("\u{25cb} ~8"));
    assert!(rows[at(&rows, " gitless ")].contains("no git"));
    s.selected("tools");
    s.typed("tT");
    s.until("both answers", |s| {
        let p = r.join("tools");
        (lock(&s.asked).not_plain == [(p.clone(), false), (p, true)]).then_some(())
    });
    s.typed("/notes\r");
    s.shows("It took too long.");
    s.typed("t");
    s.shows("This is for a repository that has settings of its own.");
    only_theme_colours(&lock(&s.engine));
    s.typed("q\x03");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a worktree nobody can place, a branch that is only
/// here as one that is pushed, or a fetch that waits for its turn as news.
#[test]
fn worktrees_branches_and_fetches_as_the_reading_side_gives_them() {
    let r = root();
    let far = std::env::temp_dir().join("rs-far");
    let mut t = usual(&r);
    let top = t.0.roots[0];
    let id =
        |t: &Tree, name: &str| t.0.nodes.iter().position(|n| n.name == name).unwrap() as NodeId;
    // Its repository is in no location.
    let lone = t.add(Some(top), NodeKind::Repository, &r.join("lone"));
    t.node(lone).worktree_of = Some(far.join("mother"));
    t.repo(lone).fetch = FetchState::NeedsPerson;
    // Its repository is listed and it lies elsewhere.
    let tools = id(&t, "tools");
    let away = t.add(Some(tools), NodeKind::Worktree, &far.join("away"));
    t.node(away).worktree_of = Some(r.join("tools"));
    t.repo(away).fetch = FetchState::Due;
    // A branch that follows nothing, with and without a remote.
    let fresh = t.add(Some(top), NodeKind::Repository, &r.join("fresh"));
    let only = t.add(Some(top), NodeKind::Repository, &r.join("only"));
    for (id, remote) in [(fresh, true), (only, false)] {
        let f = t.repo(id);
        f.follows = None;
        f.ahead_behind = None;
        f.has_remote = remote;
    }
    let mut setup = Setup::new(settings(&[&r]), t.done()).size(200, 45);
    setup.start.at = Some(far.join("away"));
    let s = setup.start();
    s.selected("away");
    let rows = s.shows("outside your locations");
    assert!(rows[at(&rows, "\u{21b3} away")].contains("rs-far"));
    assert!(rows[at(&rows, " lone ")].contains("worktree of mother"));
    assert!(rows[at(&rows, " fresh ")].contains("local"));
    assert!(!rows[at(&rows, " only ")].contains("local"));
    assert!(
        !rows.iter().any(|r| r.contains("etching")),
        "nothing to say"
    );
    s.typed("/lone\r");
    s.shows("Fetching needs your key");
    s.shows("that is not in your locations");
    s.typed("\x1b");
    s.shows("fresh");
    s.typed("/only\r");
    s.shows("It is only on this computer.");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows an empty heading for a source with nothing to say, or
/// a reason that is not shown.
#[test]
fn github_says_why_or_nothing() {
    let r = root();
    let mut t = usual(&r);
    let tools = t.0.nodes.iter().position(|n| n.name == "tools").unwrap() as NodeId;
    t.repo(tools).github = Some("owner/tools".into());
    let mut setup = Setup::new(settings(&[&r]), t.done());
    setup.start.at = Some(r.join("tools"));
    let s = setup.start();
    s.shows("Asking");
    let answer = |github| {
        Some(Arc::new(Details {
            path: r.join("tools"),
            github: Some(github),
            ..Details::default()
        }))
    };
    s.change(|a| a.details = answer(GithubFacts::Not("gh was not found".into())));
    s.shows("gh was not found");
    s.change(|a| a.details = answer(GithubFacts::Not(String::new())));
    let rows = s.hides("gh was not found");
    assert!(!rows.iter().any(|r| r.contains("GitHub")));
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a person without an address in git's settings a
/// month in which they did nothing, or that line where it is not true.
#[test]
fn no_address_is_not_no_work() {
    let r = root();
    let none = Arc::new(Activity {
        commits_per_day: vec![0; 30],
        complete: true,
        ..Activity::default()
    });
    for known in [false, true] {
        let mut setup = usual_setup().size(80, 24);
        // A repository: the page is about everything.
        setup.start.at = Some(r.join("tools"));
        setup.start.page = Page::Activity;
        let s = setup.start();
        *lock(&s.outside.address) = known;
        s.shows("Reading the last 30 days.");
        s.change(|a| a.activity = Some(none.clone()));
        if known {
            s.shows("0 commits today");
            assert!(!s.rows().iter().any(|r| r.contains("user.email")));
        } else {
            let rows = s.shows("user.email");
            assert!(!rows.iter().any(|r| r.contains("commits today")));
        }
        s.typed("q");
        assert_eq!(s.end(), Outcome::Left);
    }
}

/// Broken, this shows an editor in a folder with a space in its name that
/// cannot be started, or its arguments lost.
#[test]
fn an_editor_variable_is_split_as_the_setting_is() {
    let own = own_program();
    let mut setup = usual_setup();
    setup.settings.editor.clear();
    setup.openers.vars.editor = Some(format!("\"{own}\" --wait"));
    let s = setup.start();
    s.shows("tools");
    s.typed("e");
    let args = s.command(1).args;
    assert_eq!(args[args.len() - 2..], [own.as_str(), "--wait"]);
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows the same empty line for three different things: a
/// folder without repositories, one that does not exist, one being read.
#[test]
fn an_empty_location_says_why() {
    let scratch = Scratch::new("empty");
    let gone = scratch.join("gone");
    let tree = |reading| {
        let mut t = Tree::new();
        t.0.reading = reading;
        t.add(None, NodeKind::Location, &scratch.0);
        // The reading side says that a location's folder is missing; the
        // screen does not look at the disk itself.
        let id = t.add(None, NodeKind::Location, &gone);
        t.node(id).missing = true;
        t.done()
    };
    let s = Setup::new(settings(&[&scratch.0, &gone]), tree(true)).start();
    let rows = s.shows("Reading this folder.");
    assert!(rows.iter().any(|r| r.contains("does not exist")));
    s.change(|a| a.snapshot = Some(tree(false)));
    s.shows("No repository in 4 folder levels below it.");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows something opened in the wrong folder or place, with
/// another program than the one meant, or a failure nobody is told of.
#[test]
fn opening_in_tabs_splits_and_windows() {
    let r = root();
    let mut setup = usual_setup();
    setup.start.at = Some(r.join("tools"));
    setup.settings.open_with = vec![vec![own_program(), "--log".into()]];
    let s = setup.start();
    s.selected("tools");
    let dir = r.join("tools").to_string_lossy().into_owned();
    let words = |n: usize| -> Vec<String> {
        s.command(n)
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    };
    let own = own_program();
    s.typed("\r");
    assert_eq!(words(1), ["ctl", "new-tab", "-c", &dir, "--json"]);
    assert_eq!(s.command(1).program, Path::new("/product/session"));
    s.shows("Opened a shell in tools.");
    s.typed("e");
    assert_eq!(
        words(2),
        ["ctl", "new-tab", "-c", &dir, "--json", "--", &own, "--edit"]
    );
    // The last run of the row, with the plugin's own command line.
    s.typed("r");
    assert_eq!(words(3)[5..], ["--", &own, "resume", "--last"]);
    // Ask where: below, then a window.
    s.typed("w");
    s.shows("In a split below this pane");
    s.typed("3");
    assert_eq!(
        words(4),
        ["ctl", "split", "-t", "%7", "-v", "-c", &dir, "--json"]
    );
    s.typed("O");
    s.shows("Open with which program?");
    s.typed("\r");
    s.shows("In a new window");
    s.typed("4");
    assert_eq!(
        words(5),
        ["new", "--window", "-c", &dir, "--", &own, "--log"]
    );
    assert_eq!(s.command(5).program, Path::new("/product/launcher"));
    // Two agents: a list; the second is not installed.
    s.typed("a");
    s.shows("Start which agent?");
    s.typed("2");
    s.shows("no-such-agent-here was not found.");
    *lock(&s.outside.answer) = Err("The tab did not open. It is full.".into());
    s.typed("\r");
    s.shows("! The tab did not open. It is full.");
    assert_eq!(lock(&s.outside.commands).len(), 6);
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, a screen left open across an update opens no tab, split or window
/// any more, or says nothing a person can act on.
#[test]
fn after_an_update_the_programs_are_looked_for_again() {
    use std::sync::atomic::Ordering;
    let s = usual_setup().start();
    s.shows("tools");
    let looked = |s: &Screen| s.outside.looked.load(Ordering::Relaxed);
    *lock(&s.outside.gone) = vec!["/product/session".into(), "/product/launcher".into()];
    // Nothing is found.
    s.typed("\r");
    s.shows("Close this screen and open it again.");
    assert_eq!(looked(&s), 1);
    // A new build of both.
    lock(&s.outside.product).session = Some("/new/session".into());
    lock(&s.outside.product).launcher = Some("/new/launcher".into());
    s.typed("\r");
    let first = s.command(1);
    assert_eq!(first.program, Path::new("/new/session"));
    assert_eq!(first.args[..2], ["ctl", "new-tab"]);
    s.shows("Opened a shell in");
    assert_eq!(looked(&s), 2);
    // It is kept: no second look.
    s.typed("e");
    assert_eq!(s.command(2).program, Path::new("/new/session"));
    s.shows("Opened your editor in");
    assert_eq!(looked(&s), 2);
    // Only the launcher is found from here: it passes the command on.
    lock(&s.outside.gone).push("/new/session".into());
    lock(&s.outside.product).session = None;
    s.typed("\r");
    let last = s.command(3);
    assert_eq!(last.program, Path::new("/new/launcher"));
    assert_eq!(last.args[..2], ["new-tab", "-c"]);
    assert_eq!(looked(&s), 3);
    s.shows("Opened a shell in");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a tab opened in some other window when the screen
/// runs in a terminal without a session, or a refusal without a reason.
#[test]
fn outside_a_session_only_windows_and_here() {
    let mut setup = usual_setup();
    setup.openers.session = None;
    let s = setup.start();
    s.shows("tools");
    s.typed(DOWN);
    s.selected("shell");
    s.typed("\r");
    s.shows("Open a shell where?");
    let rows = s.shows("not in a session");
    at(&rows, "In a new tab");
    s.typed("1");
    s.typed("2");
    s.shows("This pane is not in a session");
    assert!(lock(&s.outside.commands).is_empty());
    // The cursor stands on the first place that works.
    s.typed("\r");
    assert_eq!(s.command(1).args[0], "new");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, End and Home would do nothing in a list of choices although
/// they move in every other list of the screen: End then Enter would open a
/// tab where the person meant "here", the last entry.
#[test]
fn home_and_end_move_in_a_list_of_choices() {
    let s = usual_setup().start();
    s.shows("tools");
    s.typed("c/term\r");
    s.selected("term");
    // The editor, asking where; End is the last entry, "here".
    s.typed("E");
    s.shows("Here, and come back afterwards");
    s.typed("\x1b[F\x1b[H\x1b[F\r");
    assert!(matches!(s.end(), Outcome::Here(_)), "the last entry");
}

/// Broken, this shows "here" running in the wrong folder, or a screen that
/// comes back at another row or without the filter that was on.
#[test]
fn here_ends_with_a_request_and_comes_back_to_the_row() {
    let r = root();
    let mut setup = usual_setup();
    setup.settings.open_in = OpenIn::Here;
    let s = setup.start();
    s.shows("tools");
    s.typed("c/term\r");
    s.selected("term");
    let engine = s.engine.clone();
    s.typed("e");
    let Outcome::Here(request) = s.end() else {
        panic!("a request");
    };
    assert_eq!(lock(&engine).active_screen(), Buffer::Primary);
    assert_eq!(request.program, own_program().as_str());
    assert_eq!(request.args, ["--edit"]);
    assert_eq!(PathBuf::from(&request.dir), r.join("shell").join("term"));
    assert!(!request.shell);
    // Through the file the guardian reads, once.
    let scratch = Scratch::new("request");
    let file = scratch.join("here.json");
    request.write(&file).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert!(request.write(&file).is_err(), "never over another file");
    let taken = crabitty_plugin_repositories::screen::request::Request::take(&file).unwrap();
    assert_eq!(taken, request);
    assert!(!file.exists());
    let mut setup = usual_setup();
    setup.start.back = Some(Back {
        note: Some("vim ended with exit code 1.".into()),
        ..taken.back
    });
    let s = setup.start();
    let rows = s.shows("! vim ended with exit code 1.");
    assert!(rows[1].contains("Find: term"), "{}", rows[1]);
    assert!(rows[1].contains("with changes"), "{}", rows[1]);
    s.selected("term");
    s.typed("\x1b");
    s.shows("notes");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, what a person types right behind the key that opens something
/// here, or that leaves, goes to nobody: the screen had read it already, and
/// the shell or the editor starts without it.
#[test]
fn what_is_typed_behind_the_last_key_is_left_in_the_terminal() {
    use std::sync::atomic::Ordering;
    for (last, leaves) in [
        ("\r", false),
        ("e", false),
        ("q", true),
        ("\x1b[13;1u", false),
    ] {
        let mut setup = usual_setup();
        setup.settings.open_in = OpenIn::Here;
        let s = setup.start();
        s.shows("tools");
        // The screen waits for the next key: all before it was read.
        let before = s.until("the last read", |s| {
            let n = s.taken.load(Ordering::Relaxed);
            (n > 0).then_some(n)
        });
        s.typed(&format!("{last}ls -l\r"));
        let taken = s.taken.clone();
        let end = s.end();
        assert_eq!(matches!(end, Outcome::Left), leaves, "{last:?}: {end:?}");
        assert_eq!(
            taken.load(Ordering::Relaxed) - before,
            last.len() as u64,
            "bytes read for {last:?}"
        );
    }
}

/// Broken, this shows a press that chooses another row than the one under
/// the pointer, or headings and signs that do not answer.
#[test]
fn the_pointer() {
    let s = usual_setup().start();
    let rows = s.shows("tools");
    let col = |rows: &[String], text: &str| -> (u16, u16) {
        let y = at(rows, text);
        let x = rows[y].find(text).unwrap();
        (rows[y][..x].chars().count() as u16, y as u16)
    };
    let (x, y) = col(&rows, "notes");
    s.press(x, y);
    s.selected("notes");
    assert!(lock(&s.outside.commands).is_empty());
    s.press(x, y);
    assert!(s.command(1).args.contains(&root().join("notes").into()));
    let (x, y) = col(&s.rows(), "\u{25b8} shell");
    s.press(x, y);
    let rows = s.shows("phone");
    let (x, y) = col(&rows, "NAME");
    s.press(x, y);
    s.shows("Sorted by name.");
    // The wheel moves the list, not the cursor.
    s.resize(80, 16);
    s.typed("\x1b[H");
    s.selected("code");
    let (x, y) = col(&s.shows("Activity"), "Activity");
    s.press(x, y);
    s.shows("Reading the last 30 days.");
    s.press(1, 0);
    s.shows("NAME");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows pins, order or open groups forgotten at the next
/// start, or a damaged file that keeps the screen from starting.
#[test]
fn the_view_is_remembered() {
    let scratch = Scratch::new("view");
    let file = scratch.join("deep").join("state-1.json");
    let begin = || {
        let mut s = usual_setup();
        s.state_file = Some(file.clone());
        s.start()
    };
    let s = begin();
    s.shows("tools");
    s.typed(DOWN);
    s.typed(RIGHT);
    s.shows("phone");
    s.typed("ss/phone\rp\x1b");
    s.shows("\u{2605} phone");
    s.shows("tools");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
    let kept = ViewState::load(&file);
    assert_eq!(kept.sort, Sort::Name);
    assert_eq!(kept.pins, [root().join("shell").join("phone")]);
    assert_eq!(kept.open.get(&root().join("shell")), Some(&true));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let s = begin();
    s.shows("\u{2605} phone");
    s.selected("phone");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
    for bad in ["", "{", "{\"v\":2}", "[]", "{\"v\":1,\"sort\":\"loud\"}"] {
        std::fs::write(&file, bad).unwrap();
        assert_eq!(ViewState::load(&file), ViewState::default(), "{bad}");
    }
    let s = begin();
    s.shows("tools");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows an activity page about something else than the group
/// under the cursor, counts of the wrong day, or a row it cannot go to.
#[test]
fn the_activity_page() {
    let r = root();
    let mut setup = usual_setup();
    setup.start = Start {
        at: Some(r.join("shell")),
        page: Page::Activity,
        ..Start::default()
    };
    let s = setup.start();
    s.shows("Reading the last 30 days.");
    let activity = |everybody| {
        let mut days = vec![0; 30];
        days[29] = 4;
        days[27] = 9;
        Arc::new(Activity {
            scope: Some(r.join("shell")),
            everybody,
            commits_per_day: days,
            runs_per_week: vec![(
                "Claude Code".into(),
                vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 5, 2],
            )],
            most_used: vec![(r.join("shell").join("term"), 13, 8, 40)],
            left_with_changes: vec![(r.join("notes"), NOW - 40 * DAY)],
            complete: true,
        })
    };
    s.change(|a| a.activity = Some(activity(false)));
    let rows = s.shows("4 commits today");
    at(&rows, "yours: 13 commits");
    at(&rows, "8 runs");
    at(&rows, "~ 5w");
    assert_eq!(
        lock(&s.asked).want_activity[0],
        (Some(r.join("shell")), false)
    );
    only_theme_colours(&lock(&s.engine));
    s.typed("hh");
    s.shows("9 commits on 2026-12-24");
    s.typed("A");
    s.until("everybody asked for", |s| {
        lock(&s.asked)
            .want_activity
            .last()
            .filter(|w| w.1)
            .map(|_| ())
    });
    s.change(|a| a.activity = Some(activity(true)));
    s.shows("everybody's: 13 commits");
    s.typed("j\r");
    s.shows("NAME");
    s.selected("notes");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a location removed without asking, or an edit that
/// failed in silence, without the line to write by hand.
#[test]
fn removing_a_location_and_an_edit_that_is_refused() {
    let r = root();
    let s = usual_setup().start();
    s.shows("tools");
    s.typed(DOWN);
    s.selected("shell");
    s.typed("-");
    s.shows("Only a location can be removed");
    s.typed(UP);
    s.selected("code");
    *lock(&s.outside.edit) = Err(EditError::NotRegularFile("/x/config.toml".into()));
    s.typed("-");
    s.shows("Remove a location");
    s.typed("n");
    s.hides("Remove a location");
    s.typed("-y");
    s.shows("folders = []");
    s.typed("\r");
    s.hides("folders = []");
    assert_eq!(lock(&s.outside.settings).folders, [r]);
    *lock(&s.outside.edit) = Ok(());
    s.typed("-y");
    s.shows("Where are your repositories?");
    assert!(lock(&s.outside.settings).folders.is_empty());
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows the clipboard getting another text than the path, or
/// a read of everything that is not asked for.
#[test]
fn copy_the_path_read_again_and_the_focus() {
    let mut setup = usual_setup();
    setup.start.at = Some(root().join("tools"));
    let s = setup.start();
    s.selected("tools");
    s.typed("y");
    s.shows("Copied the path.");
    let raw = String::from_utf8_lossy(&lock(&s.raw)).into_owned();
    assert!(raw.contains("\x1b]52;c;"));
    s.typed("R");
    s.until("read again", |s| {
        (lock(&s.asked).read_again == 1).then_some(())
    });
    assert_eq!(lock(&s.asked).focused, Some(true));
    s.send(b"\x1b[O");
    s.until("focus lost", |s| {
        (lock(&s.asked).focused == Some(false)).then_some(())
    });
    let seen = lock(&s.asked).visible.clone();
    assert!(seen.contains(&root().join("tools")), "{seen:?}");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows the cursor jumping to another row when a new snapshot
/// brings rows above it, or a row that vanished taking the screen along.
#[test]
fn a_new_snapshot_keeps_the_row() {
    let r = root();
    let s = usual_setup().start();
    s.shows("tools");
    s.typed(END);
    s.selected("notes");
    let mut t = usual(&r);
    let top = t.0.roots[0];
    for i in 0..60 {
        let id = t.add(Some(top), NodeKind::Repository, &r.join(format!("new-{i}")));
        t.node(id).last_used_ms = Some(NOW);
    }
    let more = t.done();
    s.change(|a| a.snapshot = Some(more));
    s.shows("of 64");
    s.selected("notes");
    // Now without that row, and then without any.
    let mut t = Tree::new();
    let top = t.add(None, NodeKind::Location, &r);
    t.add(Some(top), NodeKind::Repository, &r.join("other"));
    let fewer = t.done();
    s.change(|a| a.snapshot = Some(fewer));
    s.shows("other");
    s.selected("code");
    s.change(|a| a.snapshot = Some(Tree::new().done()));
    s.shows("There is nothing in your locations yet.");
    s.typed("\r");
    s.shows("There is no row to open.");
    s.typed("q");
    assert_eq!(s.end(), Outcome::Left);
}

/// Broken, this shows a screen that looks different where the terminal has
/// more colours, or needs them.
#[test]
fn sixteen_colours_look_like_all() {
    let shown = |terminal: ProbeContext| {
        let mut setup = usual_setup();
        setup.terminal = terminal;
        setup.start.at = Some(root().join("shell").join("term"));
        let s = setup.start();
        s.shows("follows origin/main");
        s.shows("tools");
        only_theme_colours(&lock(&s.engine));
        let rows = s.rows();
        s.typed("q");
        assert_eq!(s.end(), Outcome::Left);
        rows
    };
    let many = ProbeContext {
        colorterm: Some("truecolor".into()),
        ..ProbeContext::default()
    };
    assert_eq!(shown(ProbeContext::default()), shown(many));
}
