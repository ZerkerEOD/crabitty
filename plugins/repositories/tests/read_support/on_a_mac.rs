//! What only a Mac's folders do to the list: locations written through the
//! system's links (`/var` for `/private/var`), names with accents (kept in
//! two spellings that are one folder) and names in other letter case.
//! Agents say the folder the system says they run in, so the runs here
//! have that one, asked of the system itself.

use crabitty_config::Sources;
use crabitty_plugin_repositories::settings;

use super::*;

const COMPOSED: &str = "Caf\u{e9}";
const DECOMPOSED: &str = "Cafe\u{301}";

/// The agents plugin with one working run in each of these folders.
struct Runs(Vec<PathBuf>);

impl Outside for Runs {
    fn look(&self) {}
    fn product(&self, q: &[OsString], _: Duration, _: &dyn Fn() -> bool) -> Result<Output, Stop> {
        let mut lines = vec![r#"{"v":1,"type":"status","state":"on","message":null}"#.to_owned()];
        if q.iter().any(|w| w == "runs") {
            for (i, cwd) in self.0.iter().enumerate() {
                lines.push(
                    serde_json::json!({
                        "v": 1, "type": "run", "id": format!("r{i}"), "agent": "claude",
                        "title": "Claude Code", "cwd": cwd.to_str().unwrap(),
                        "started_ms": 10 + i, "changed_ms": 20 + i, "state": "working",
                    })
                    .to_string(),
                );
            }
        }
        let count = lines.len() - 1;
        lines.push(serde_json::json!({"v": 1, "type": "end", "count": count}).to_string());
        Ok(Output {
            code: Some(0),
            out: lines.join("\n").into_bytes(),
            err: Vec::new(),
        })
    }
    fn gh(&self, _: &[OsString], _: &dyn Fn() -> bool) -> Result<Output, Stop> {
        Err(Stop::NotFound)
    }
}

/// A store with the agents plugin on, read, with all its runs in the rows.
fn read_with_runs(p: &Place, folders: Vec<PathBuf>, runs: Vec<PathBuf>) -> Arc<Snapshot> {
    let state = Some(p.at("state"));
    let home = Some(p.at("home"));
    let n = runs.len();
    let store = Store::start_with(
        Settings {
            folders,
            agents_on: true,
            history_on: false,
            github: false,
            ..Settings::default()
        },
        Box::new(|| {}),
        Parts {
            git: Arc::new(SystemGit::new(state.clone(), home.clone())),
            outside: Arc::new(Runs(runs)),
            state,
            home,
            settings_folder: None,
            host: None,
            workers: 2,
            pace: Pace::default(),
        },
    );
    read_until(&store, "the runs", |s| {
        s.nodes.iter().map(|n| n.runs.len()).sum::<usize>() >= n
    })
}

/// The folder as the system says it to a program that runs in it.
fn as_the_system_says(folder: &Path) -> PathBuf {
    let out = Command::new("/bin/pwd")
        .arg("-P")
        .env_remove("PWD")
        .current_dir(folder)
        .output()
        .unwrap();
    let said = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim_end());
    println!("OBSERVED: {folder:?} is {said:?} to a program in it");
    said
}

/// The way to `folder` through the system's own link, or `None` with a
/// printed sentence.
fn through_the_link(folder: &Path) -> Option<PathBuf> {
    let short = folder
        .to_str()
        .and_then(|f| f.strip_prefix("/private"))
        .map(PathBuf::from)
        .filter(|f| f.is_dir());
    if short.is_none() {
        println!(
            "SKIPPED: the temporary folder {} is not behind a link",
            folder.display()
        );
    }
    short
}

fn named(s: &Snapshot, name: &str) -> usize {
    s.nodes.iter().filter(|n| n.name.ends_with(name)).count()
}

// Broken, a repository or a worktree of a location below `/var` or `/tmp`
// would be there twice (once as the location is written, once as git says
// it), or agents that run in it would not be shown on it.
#[test]
fn a_location_written_through_the_systems_link() {
    let Some(p) = Place::new() else { return };
    let app = p.repository("code/shell/app");
    p.repository("code/shell/web");
    let inside = p.at("code/trees/inside");
    std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
    let to = inside.to_str().unwrap();
    p.git(&app, &["worktree", "add", "--quiet", "-b", "in", to]);
    let deep = p.folder("code/shell/app/src/deep");
    let Some(short) = through_the_link(&p.at("code")) else {
        return;
    };
    let s = read_with_runs(&p, vec![short], vec![as_the_system_says(&deep)]);
    assert_eq!(s.totals.repositories, 2, "{:#?}", s.nodes);
    for name in ["app", "web", "inside"] {
        assert_eq!(named(&s, name), 1, "{name}: {:#?}", s.nodes);
    }
    let main = row(&s, "app");
    assert_eq!(main.runs.len(), 1, "the run is on another row");
    let tree = row(&s, "inside");
    assert_eq!(
        (tree.kind, tree.parent),
        (NodeKind::Worktree, Some(main.id))
    );
}

// Broken, an agent started in a folder that only holds repositories would
// be counted for the whole location and not for that group.
#[test]
fn a_run_in_a_group_of_a_location_written_through_the_link() {
    let Some(p) = Place::new() else { return };
    p.repository("code/shell/app");
    p.repository("code/shell/web");
    p.repository("code/other");
    let Some(short) = through_the_link(&p.at("code")) else {
        return;
    };
    let at = as_the_system_says(&p.at("code/shell"));
    let s = read_with_runs(&p, vec![short], vec![at]);
    let on: Vec<&str> = s
        .nodes
        .iter()
        .filter(|n| !n.runs.is_empty())
        .map(|n| n.name.as_str())
        .collect();
    assert_eq!(on, ["shell"], "the rows that show the run");
}

// Broken, a folder with an accent in its name would be empty when the
// location is typed (one character) and the disk has the other spelling (a
// letter and an accent), its repositories would be there twice, or runs in
// them would be lost.
#[test]
fn a_location_with_an_accent_in_its_name() {
    let Some(p) = Place::new() else { return };
    let app = p.repository(&format!("code/{DECOMPOSED}/app"));
    let typed = p.at("code").join(COMPOSED);
    if !typed.is_dir() {
        println!("SKIPPED: this file system tells the two spellings apart");
        return;
    }
    let stored = p.at("code").join(DECOMPOSED);
    println!(
        "OBSERVED: {typed:?} is really {:?}",
        std::fs::canonicalize(&typed)
    );
    let cwd = as_the_system_says(&app);
    for folders in [vec![typed.clone()], vec![typed, stored]] {
        let s = read_with_runs(&p, folders, vec![cwd.clone()]);
        assert_eq!(s.totals.repositories, 1, "{:#?}", s.nodes);
        assert_eq!(named(&s, "app"), 1, "{:#?}", s.nodes);
        let app = row(&s, "app");
        assert_eq!((app.parent, app.runs.len()), (Some(s.roots[0]), 1));
        let r = app.repo.as_ref().unwrap();
        assert!(matches!(r.read, ReadState::Fresh(_)), "{:?}", r.read);
    }
}

// Broken, a location typed in other letter case would be added a second
// time and its repositories listed twice, or agents in them not shown.
#[test]
fn a_location_in_other_letter_case() {
    let Some(p) = Place::new() else { return };
    let app = p.repository("code/app");
    let (stored, typed) = (p.at("code"), p.at("CODE"));
    if !typed.is_dir() {
        println!("SKIPPED: this file system tells letter case apart");
        return;
    }
    println!(
        "OBSERVED: {typed:?} is really {:?}",
        std::fs::canonicalize(&typed)
    );
    let sources = Sources {
        user: Some(p.folder("config").join("config.toml")),
        ..Sources::default()
    };
    for folder in [&stored, &typed] {
        settings::add_folder_in(&sources, None, folder).unwrap();
    }
    let (set, notes) = Settings::load_from(&sources, None);
    assert_eq!((set.folders, notes), (vec![stored.clone()], Vec::new()));

    let cwd = as_the_system_says(&app);
    let s = read_with_runs(&p, vec![typed, stored], vec![cwd]);
    assert_eq!(s.totals.repositories, 1, "{:#?}", s.nodes);
    assert_eq!(named(&s, "app"), 1, "{:#?}", s.nodes);
    assert_eq!(row(&s, "app").runs.len(), 1);
}
