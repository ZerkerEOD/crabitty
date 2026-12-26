//! The store with its threads, over folders made by hand; git, the
//! product's command line and `gh` answer what the test put in. Nothing is
//! started, and nothing of this account is read.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_gitread::run::{Commit, RunError};
use crabitty_gitread::status::Status;
use crabitty_gitread::worktree::Listed;

use super::outside::{Outside, Parts};
use super::*;
use crate::model::{
    FetchState, GithubFacts, HeadFact, Node, NodeKind, ReadState, SourceState, UsedFrom,
};
use crate::scan::files::testing::Temp;
use crate::scan::git::testing::{ByHand, Scripted};
use crate::scan::proc::{Output, Stop};
use crate::scan::queue::Pace;
use crate::scan::testing::{repository, worktree};

/// The other programs: answers by the words of the question.
#[derive(Default)]
struct Answers {
    /// `list`, `runs`, `search` (without a folder), `folder`, `pr`, `run`.
    by: Mutex<HashMap<&'static str, String>>,
    asked: Mutex<Vec<Vec<String>>>,
    /// The product's program is not there.
    gone: AtomicBool,
}

impl Answers {
    fn set(&self, what: &'static str, answer: String) {
        self.by.lock().unwrap().insert(what, answer);
    }

    fn give(&self, what: &str, q: &[OsString]) -> Result<Output, Stop> {
        let q = q.iter().map(|w| w.to_string_lossy().into_owned());
        self.asked.lock().unwrap().push(q.collect());
        if self.gone.load(Ordering::SeqCst) {
            return Err(Stop::NotFound);
        }
        match self.by.lock().unwrap().get(what) {
            Some(a) => Ok(Output {
                code: Some(0),
                out: a.clone().into_bytes(),
                err: Vec::new(),
            }),
            None => Err(Stop::TimedOut),
        }
    }

    fn count(&self, word: &str) -> usize {
        let all = self.asked.lock().unwrap();
        all.iter().filter(|q| q.iter().any(|w| w == word)).count()
    }
}

impl Outside for Answers {
    fn look(&self) {}
    fn product(&self, q: &[OsString], _: Duration, _: &dyn Fn() -> bool) -> Result<Output, Stop> {
        let what = if q[1] == "agents" {
            if q[2] == "list" { "list" } else { "runs" }
        } else if q.iter().any(|w| w == "--since") {
            "search"
        } else {
            "folder"
        };
        self.give(what, q)
    }
    fn gh(&self, q: &[OsString], _: &dyn Fn() -> bool) -> Result<Output, Stop> {
        self.give(if q[0] == "pr" { "pr" } else { "run" }, q)
    }
}

struct World {
    t: Temp,
    git: Arc<ByHand>,
    answers: Arc<Answers>,
    pace: Pace,
    wakes: Arc<AtomicU64>,
}

const ON: &str = r#"{"v":1,"type":"status","state":"on"}"#;
const END: &str = r#"{"v":1,"type":"end","count":0}"#;

impl World {
    fn new(name: &str) -> Self {
        let answers = Arc::new(Answers::default());
        for what in ["list", "runs", "search", "folder"] {
            answers.set(what, format!("{ON}\n{END}"));
        }
        Self {
            t: Temp::new(name),
            git: Arc::default(),
            answers,
            pace: Pace {
                settle: 10,
                ..Pace::default()
            },
            wakes: Arc::default(),
        }
    }

    fn settings(&self) -> Settings {
        Settings {
            folders: vec![self.t.dir("code")],
            ..Settings::default()
        }
    }

    fn start(&self, settings: Settings) -> Store {
        // An earlier store of this test closed it.
        self.git.closed.store(false, Ordering::SeqCst);
        let wakes = self.wakes.clone();
        Store::start_with(
            settings,
            Box::new(move || {
                wakes.fetch_add(1, Ordering::Relaxed);
            }),
            Parts {
                git: self.git.clone(),
                outside: self.answers.clone(),
                state: Some(self.t.path().join("state")),
                home: Some(self.t.path().to_path_buf()),
                settings_folder: None,
                host: Some("here".to_owned()),
                workers: 2,
                pace: self.pace,
            },
        )
    }
}

fn status(branch: &str, changed: u32) -> Scripted {
    Scripted {
        status: Some(Status {
            oid: Some("a".repeat(40)),
            branch: Some(branch.to_owned()),
            changed,
            ..Status::default()
        }),
        commits: vec![Commit {
            oid: "b".repeat(40),
            time: 1_000,
            author: "Dana".to_owned(),
            subject: format!("on {branch}"),
        }],
        ..Scripted::default()
    }
}

/// A folder as a JSON text.
fn json(p: &Path) -> String {
    serde_json::to_string(&p.to_string_lossy()).unwrap()
}

/// Waits until `get` gives something.
fn wait<T>(what: &str, mut get: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(v) = get() {
            return v;
        }
        assert!(Instant::now() < until, "waited in vain: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn row(s: &Snapshot, name: &str) -> Option<Node> {
    s.nodes.iter().find(|n| n.name == name).cloned()
}

fn fresh(store: &Store, name: &str) -> Node {
    wait(name, || {
        row(&store.snapshot(), name).filter(|n| {
            n.repo
                .as_ref()
                .is_some_and(|r| matches!(r.read, ReadState::Fresh(_)))
        })
    })
}

// Broken, the first page would stay empty, a worktree elsewhere would be
// missing, or the screen would never be woken.
#[test]
fn rows_come_and_are_read() {
    let w = World::new("store1");
    repository(&w.t, "code/one", "main", "");
    repository(&w.t, "code/two", "dev", "");
    let far = worktree(&w.t, "code/one", "far/tree", "topic");
    w.git.set("one", {
        let mut s = status("main", 0);
        s.listed = vec![Listed {
            path: far.clone(),
            branch: None,
            oid: None,
            bare: false,
            locked: false,
            prunable: false,
        }];
        s
    });
    w.git.set("two", status("dev", 3));
    w.git.set("tree", status("topic", 1));
    let store = w.start(w.settings());
    assert_eq!(store.snapshot().roots.len(), 1, "the location at once");
    let two = fresh(&store, "two");
    assert_eq!(two.last_used_from, Some(UsedFrom::Commit));
    let tree = fresh(&store, "tree");
    assert_eq!((tree.kind, tree.path), (NodeKind::Worktree, far));
    let s = wait("the end of the read", || {
        Some(store.snapshot()).filter(|s| !s.reading && s.totals.with_changes == 2)
    });
    assert_eq!(s.totals.repositories, 2);
    assert!(s.read_at_ms.is_some() && s.git_found);
    assert!(w.wakes.load(Ordering::Relaxed) > 0);
    drop(store);

    // The next start has the rows before anything is read again.
    for name in ["one", "two", "tree"] {
        w.git.set(
            name,
            Scripted {
                slow: Duration::from_secs(3),
                ..status("late", 0)
            },
        );
    }
    let store = w.start(w.settings());
    let two = wait("a kept row", || row(&store.snapshot(), "two"));
    let r = two.repo.expect("a repository");
    assert!(matches!(r.read, ReadState::Kept(_)), "{:?}", r.read);
    assert_eq!(r.changed, 3);
    wait("the kept worktree", || row(&store.snapshot(), "tree"));
    // Closing ends the slow reads.
    let begun = Instant::now();
    drop(store);
    assert!(begun.elapsed() < Duration::from_secs(1));
}

// Broken, git would run in a repository whose own settings name programs
// without the person's word, or their word would be forgotten.
#[test]
fn settings_of_its_own_wait_for_the_person() {
    let w = World::new("store2");
    let odd = repository(&w.t, "code/odd", "main", "x");
    let scripted = Scripted {
        not_plain: vec!["filter.f.clean".to_owned()],
        ..status("main", 2)
    };
    w.git.set("odd", scripted);
    let store = w.start(w.settings());
    let not_plain = |store: &Store| {
        wait("the question", || {
            row(&store.snapshot(), "odd")
                .filter(|n| matches!(n.repo.as_ref().unwrap().read, ReadState::NotPlain(_)))
        })
    };
    let n = not_plain(&store);
    assert_eq!(n.repo.unwrap().head, HeadFact::Branch("main".into()));
    assert!(w.git.runs().is_empty(), "{:?}", w.git.runs());

    // Once: read, and its commits are there without another run.
    store.read_not_plain(&odd, false);
    let n = fresh(&store, "odd");
    assert_eq!(n.repo.as_ref().unwrap().changed, 2);
    let runs = w.git.runs().len();
    store.want_details(&n.path);
    let commits = wait("commits", || {
        store.details().and_then(|d| d.commits.clone())
    });
    assert_eq!(commits[0].subject, "on main");
    assert_eq!(w.git.runs().len(), runs);
    store.read_all_again();
    not_plain(&store);

    // Trusted: also in the next run, until the config changes.
    store.read_not_plain(&odd, true);
    fresh(&store, "odd");
    let list = w.t.path().join("state").join(keep::TRUSTED);
    wait("the trusted list", || list.exists().then_some(()));
    drop(store);
    let store = w.start(w.settings());
    fresh(&store, "odd");
    w.t.file("code/odd/.git/config", "another");
    store.read_all_again();
    not_plain(&store);
}

// Broken, agents or commands would be missing on their rows, be asked for
// although switched off, or a fault would look like "none".
#[test]
fn the_other_plugins() {
    let w = World::new("store3");
    let one = repository(&w.t, "code/one", "main", "");
    w.git.set("one", status("main", 0));
    w.answers.set(
        "list",
        format!(
            "{ON}\n{}\n{}",
            r#"{"v":1,"type":"agent","name":"claude","title":"Claude Code","start":["claude"]}"#,
            END.replace('0', "1")
        ),
    );
    let run = |state: &str| {
        format!(
            "{}\n{{\"v\":1,\"type\":\"run\",\"id\":\"a\",\"agent\":\"claude\",\"title\":\"C\",\"cwd\":{},\"started_ms\":5000000,\"state\":\"{state}\",\"changed_ms\":6000000}}\n{}",
            r#"{"v":1,"type":"status","state":"on","as_of_ms":777}"#,
            json(&one.join("src")),
            END.replace('0', "1")
        )
    };
    w.answers.set("runs", run("working"));
    let command = |cwd: &Path, at: u64| {
        format!(
            "{{\"v\":1,\"type\":\"row\",\"kind\":\"command\",\"at\":{at},\"command\":\"make {at}\",\"cwd\":{}}}",
            json(cwd)
        )
    };
    let search = format!(
        "{}\n{}\n{}",
        command(&one, 9_000_000),
        command(&w.t.path().join("code"), 9_500_000),
        r#"{"v":1,"type":"end","rows":2}"#
    );
    w.answers.set("search", search.clone());
    w.answers.set("folder", search);

    let mut pace = w.pace;
    pace.agents = 100;
    let w = World { pace, ..w };
    let store = w.start(w.settings());
    let n = wait("the run and the command", || {
        row(&store.snapshot(), "one")
            .filter(|n| n.runs.len() == 1 && n.last_command_ms == Some(9_000_000))
    });
    assert_eq!(n.last_used_from, Some(UsedFrom::Command));
    let s = store.snapshot();
    assert_eq!((s.agents.clone(), s.totals.working), (SourceState::On, 1));
    assert_eq!(s.agent_starts[0].argv, ["claude"]);

    // The clock asks only for what changed since the plugin's own time.
    w.answers.set("runs", run("ended"));
    wait("the end of the run", || {
        (store.snapshot().totals.working == 0).then_some(())
    });
    {
        let asked = w.answers.asked.lock().unwrap();
        let later = asked.iter().rfind(|q| q[2] == "runs").unwrap();
        assert!(
            later.windows(2).any(|p| p == ["--since-ms", "777"]),
            "{later:?}"
        );
        let list = asked.iter().filter(|q| q[2] == "list").count();
        assert_eq!(list, 1);
    }
    // Without the keyboard it does not ask at all, and history never.
    store.set_focused(false);
    std::thread::sleep(Duration::from_millis(300));
    let before = w.answers.count("agents");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(w.answers.count("agents"), before);
    assert_eq!(w.answers.count("search"), 1);

    // The details have the commands of this row, not of the one above.
    store.want_details(&n.path);
    let c = wait("commands", || {
        store.details().and_then(|d| d.commands.clone())
    });
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].command, "make 9000000");

    // Off: gone, and not asked. A fault: said.
    let mut off = w.settings();
    off.agents_on = false;
    store.set_settings(off.clone());
    let s = wait("off", || {
        Some(store.snapshot()).filter(|s| s.agents == SourceState::Off)
    });
    assert!(s.agent_starts.is_empty());
    assert!(s.nodes.iter().all(|n| n.runs.is_empty()));
    w.answers.by.lock().unwrap().remove("search");
    let agents = w.answers.count("agents");
    store.read_all_again();
    wait("not reachable", || {
        matches!(store.snapshot().history, SourceState::NotReachable(_)).then_some(())
    });
    assert_eq!(w.answers.count("agents"), agents);
}

// Broken, a missing program would wake the screen with every question, or
// the agents would stay away after it is back.
#[test]
fn a_missing_program_is_said_once() {
    let w = World::new("store12");
    repository(&w.t, "code/one", "main", "");
    w.git.set("one", status("main", 0));
    w.answers.gone.store(true, Ordering::SeqCst);
    let pace = Pace {
        agents: 50,
        ..w.pace
    };
    let w = World { pace, ..w };
    let store = w.start(w.settings());
    fresh(&store, "one");
    let s = wait("both sentences", || {
        Some(store.snapshot()).filter(|s| {
            !s.reading
                && matches!(s.agents, SourceState::NotReachable(_))
                && matches!(s.history, SourceState::NotReachable(_))
        })
    });
    let SourceState::NotReachable(why) = &s.agents else {
        panic!("{:?}", s.agents);
    };
    assert!(why.contains("was not found") && why.ends_with('.'), "{why}");
    std::thread::sleep(Duration::from_millis(200));
    let (rev, wakes) = (store.snapshot().rev, w.wakes.load(Ordering::Relaxed));
    let asked = w.answers.count("agents");
    wait("some more questions", || {
        (w.answers.count("agents") > asked + 3).then_some(())
    });
    assert_eq!(store.snapshot().rev, rev, "the same was said again");
    assert_eq!(w.wakes.load(Ordering::Relaxed), wakes);
    w.answers.gone.store(false, Ordering::SeqCst);
    wait("the agents are back", || {
        (store.snapshot().agents == SourceState::On).then_some(())
    });
}

// Broken, new locations would need a new start, or rows of a removed one
// would stay.
#[test]
fn new_settings_are_followed() {
    let w = World::new("store4");
    repository(&w.t, "code/one", "main", "");
    repository(&w.t, "more/two", "main", "");
    for n in ["one", "two"] {
        w.git.set(n, status("main", 0));
    }
    let store = w.start(Settings::default());
    wait("nothing to read", || {
        (!store.snapshot().reading).then_some(())
    });
    assert!(store.snapshot().nodes.is_empty());
    let mut s = w.settings();
    store.set_settings(s.clone());
    fresh(&store, "one");
    s.folders = vec![w.t.dir("more"), w.t.path().join("gone")];
    store.set_settings(s);
    fresh(&store, "two");
    let last = wait("the end of the read", || {
        Some(store.snapshot()).filter(|s| !s.reading && !s.notes.is_empty())
    });
    assert_eq!(row(&last, "one"), None);
    assert_eq!(last.roots.len(), 2);
    let missing: Vec<bool> = last.nodes.iter().map(|n| n.missing).collect();
    assert_eq!(missing, [false, false, true]);
    assert!(last.nodes[2].children.is_empty());
}

// Broken, a commit made in another pane would show only a minute later.
#[test]
fn a_change_on_the_screen_is_seen_at_once() {
    let w = World::new("store5");
    let one = repository(&w.t, "code/one", "main", "");
    w.git.set("one", status("main", 1));
    let pace = Pace {
        stamps: 50,
        ..w.pace
    };
    let w = World { pace, ..w };
    let store = w.start(w.settings());
    fresh(&store, "one");
    store.set_visible(std::slice::from_ref(&one));
    w.git.set("one", status("main", 7));
    w.t.file("code/one/.git/index", "written");
    let n = wait("the new number", || {
        row(&store.snapshot(), "one").filter(|n| n.repo.as_ref().unwrap().changed == 7)
    });
    assert_eq!(n.last_used_from, Some(UsedFrom::Index));
}

// Broken, a fetch would run without the setting, in a repository the
// person did not allow, or never.
#[test]
fn fetch_only_with_the_setting() {
    let w = World::new("store6");
    repository(&w.t, "code/one", "main", "follows=origin");
    repository(&w.t, "code/alone", "main", "");
    repository(&w.t, "code/odd", "main", "follows=origin");
    repository(&w.t, "code/shy", "main", "follows=origin");
    w.git.set("one", status("main", 0));
    w.git.set("alone", status("main", 0));
    w.git.set(
        "odd",
        Scripted {
            not_plain: vec!["filter.x.clean".to_owned()],
            ..status("main", 0)
        },
    );
    w.git.set(
        "shy",
        Scripted {
            fetch: Some(RunError::NeedsPerson),
            ..status("main", 0)
        },
    );
    let store = w.start(w.settings());
    for n in ["one", "alone", "shy"] {
        assert_eq!(fresh(&store, n).repo.unwrap().fetch, FetchState::Off);
    }
    let fetched = || -> Vec<String> {
        let mut f: Vec<String> = w
            .git
            .runs()
            .into_iter()
            .filter(|r| r.starts_with("fetch"))
            .collect();
        f.sort();
        f
    };
    assert!(fetched().is_empty());
    store.set_settings(Settings {
        fetch: true,
        ..w.settings()
    });
    wait("the row that needs the person", || {
        row(&store.snapshot(), "shy")
            .filter(|n| n.repo.as_ref().unwrap().fetch == FetchState::NeedsPerson)
    });
    wait("both fetches", || (fetched().len() == 2).then_some(()));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(fetched(), ["fetch one", "fetch shy"]);
}

// Broken, the details would be those of another row, or GitHub would be
// asked about a repository that is not there.
#[test]
fn details_and_github() {
    let w = World::new("store7");
    let address = "origin=https://github.com/o/n.git\nfollows=origin";
    repository(&w.t, "code/one", "main", address);
    repository(&w.t, "code/two", "main", "");
    w.git.set("one", status("main", 0));
    w.git.set("two", status("main", 0));
    w.answers.set(
        "pr",
        r#"[{"number":5,"title":"T","headRefName":"b","isDraft":false}]"#.to_owned(),
    );
    w.answers.set("run", "[]".to_owned());
    let store = w.start(w.settings());
    assert!(store.details().is_none());
    let (one, two) = (fresh(&store, "one"), fresh(&store, "two"));
    store.want_details(&one.path);
    let d = wait("GitHub", || {
        store
            .details()
            .filter(|d| d.github.is_some() && d.commits.is_some())
    });
    assert_eq!(d.path, one.path);
    match &d.github {
        Some(GithubFacts::Read { pulls, run }) => {
            assert_eq!((pulls[0].number, run.is_none()), (5, true));
        }
        g => panic!("{g:?}"),
    }
    // Asking again within the time kept starts nothing.
    let asked = w.answers.count("--repo");
    for _ in 0..20 {
        store.want_details(&one.path);
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(w.answers.count("--repo"), asked);
    store.want_details(&two.path);
    assert_eq!(store.details().unwrap().path, two.path);
    let d = wait("why not", || store.details().filter(|d| d.github.is_some()));
    assert!(matches!(&d.github, Some(GithubFacts::Not(s)) if s.contains("github.com")));
    assert_eq!(w.answers.count("--repo"), asked);
    // A location has neither commits nor GitHub.
    store.want_details(&w.t.dir("code"));
    let d = wait("a location", || {
        store
            .details()
            .filter(|d| d.github.is_some() && d.commits.is_some())
    });
    assert_eq!(d.commits.as_deref(), Some(&[][..]));
    assert_eq!(d.github, Some(GithubFacts::Not(String::new())));
}

// Broken, the activity page would stay incomplete, count everybody as the
// person, or read a repository the person did not allow.
#[test]
fn the_activity_page() {
    let w = World::new("store8");
    repository(&w.t, "code/one", "main", "email=d@example.org");
    repository(&w.t, "code/odd", "main", "");
    let now = i64::try_from(crate::scan::repo::wall_ms() / 1000).unwrap();
    let mut one = status("main", 0);
    one.times = HashMap::from([
        ("d@example.org".to_owned(), vec![now]),
        (String::new(), vec![now, now - 1, now - 2]),
    ]);
    w.git.set("one", one);
    w.git.set(
        "odd",
        Scripted {
            not_plain: vec!["hook.x".to_owned()],
            ..status("main", 0)
        },
    );
    let store = w.start(w.settings());
    assert!(store.activity().is_none());
    store.want_activity(None, false);
    let page = |store: &Store| wait("the page", || store.activity().filter(|a| a.complete));
    let a = page(&store);
    assert_eq!(
        (a.commits_per_day.iter().sum::<u32>(), a.everybody),
        (1, false)
    );
    store.want_activity(Some(&w.t.dir("code/one")), true);
    let a = page(&store);
    assert_eq!(
        (a.commits_per_day.iter().sum::<u32>(), a.everybody),
        (3, true)
    );
    assert!(w.git.runs().iter().all(|r| r != "times odd"));
    let runs = w.git.runs().len();
    store.want_activity(Some(&w.t.dir("code/one")), true);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(w.git.runs().len(), runs, "kept for ten minutes");
}

// Broken, the commits of others would be shown as the person's when their
// address is not known, or the answer would not match the question.
#[test]
fn without_an_address_nothing_is_shown_as_the_persons() {
    let w = World::new("store10");
    let one = repository(&w.t, "code/one", "main", "");
    let now = i64::try_from(crate::scan::repo::wall_ms() / 1000).unwrap();
    let mut s = status("main", 0);
    s.times = HashMap::from([(String::new(), vec![now])]);
    w.git.set("one", s);
    let store = w.start(w.settings());
    // Written another way than the row's own folder; it comes back as it
    // was asked, or the screen would not know its answer.
    let asked = PathBuf::from(format!("{}/", one.display()));
    store.want_activity(Some(&asked), false);
    let a = wait("the page", || store.activity().filter(|a| a.complete));
    assert_eq!(
        a.scope.as_ref().map(|s| s.as_os_str()),
        Some(asked.as_os_str())
    );
    assert_eq!(
        (a.scope.as_deref(), a.everybody),
        (Some(one.as_path()), false)
    );
    assert_eq!(a.commits_per_day.iter().sum::<u32>(), 0);
    assert!(w.git.runs().iter().all(|r| !r.starts_with("times")));
}

// Broken, leaving the screen or reading again would wait for a slow git,
// or a row whose read was ended would never be read.
#[test]
fn a_running_git_is_ended() {
    let w = World::new("store11");
    repository(&w.t, "code/one", "main", "follows=origin");
    let slow = Scripted {
        slow: Duration::from_secs(60),
        ..status("main", 1)
    };
    let runs = |verb: &str| w.git.runs().iter().filter(|r| r.starts_with(verb)).count();
    let soon = Duration::from_secs(10);
    w.git.set("one", slow.clone());
    let store = w.start(w.settings());
    wait("the first status", || (runs("status") == 1).then_some(()));

    // Reading everything again.
    let begun = Instant::now();
    store.read_all_again();
    wait("the second status", || (runs("status") >= 2).then_some(()));
    assert!(begun.elapsed() < soon);

    // New settings that read other folders; the row stays and is read.
    w.git.set("one", status("main", 7));
    let mut s = w.settings();
    s.depth = 2;
    let begun = Instant::now();
    store.set_settings(s.clone());
    let n = fresh(&store, "one");
    assert_eq!(n.repo.unwrap().changed, 7);
    assert!(begun.elapsed() < soon);

    // A fetch ends when the setting goes off.
    w.git.set("one", slow.clone());
    s.fetch = true;
    store.set_settings(s.clone());
    wait("the fetch", || (runs("fetch") == 1).then_some(()));
    wait("the fetch on its row", || {
        row(&store.snapshot(), "one")
            .filter(|n| n.repo.as_ref().unwrap().fetch == FetchState::Running)
    });
    s.fetch = false;
    let statuses = runs("status");
    let before = w.git.ended.load(Ordering::SeqCst);
    store.set_settings(s);
    assert_eq!(w.git.ended.load(Ordering::SeqCst), before + 1);
    wait("no fetch on its row", || {
        row(&store.snapshot(), "one").filter(|n| n.repo.as_ref().unwrap().fetch == FetchState::Off)
    });

    // Leaving, with a status running that would take a minute.
    // (The row is read again after every fetch, also one that was ended.)
    wait("one more status", || {
        (runs("status") > statuses).then_some(())
    });
    let begun = Instant::now();
    drop(store);
    assert!(
        begun.elapsed() < Duration::from_secs(2),
        "{:?}",
        begun.elapsed()
    );
    println!("OBSERVED: the store closed after {:?}", begun.elapsed());
    let after = w.git.runs().len();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(w.git.runs().len(), after, "git was started after the end");
}

// Broken, a computer without git would show an empty screen.
#[test]
fn without_git_the_branches_are_there() {
    let w = World::new("store9");
    repository(&w.t, "code/one", "main", "");
    w.git.missing.store(true, Ordering::Relaxed);
    let store = w.start(w.settings());
    let n = wait("the row", || {
        row(&store.snapshot(), "one").filter(|n| n.repo.as_ref().unwrap().read == ReadState::NoGit)
    });
    assert_eq!(n.repo.unwrap().head, HeadFact::Branch("main".into()));
    let s = store.snapshot();
    assert!(!s.git_found && s.notes.iter().any(|n| n.starts_with("git was not found")));
    let _: PathBuf = n.path;
}
