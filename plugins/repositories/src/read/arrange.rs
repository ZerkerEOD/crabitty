//! Laying out the rows: locations, groups, repositories and worktrees,
//! with the runs and commands that belong to each and the sums over
//! everything below. Pure: what is known goes in, rows come out.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::paths::Places;
use super::{Found, paths, repo};
use crate::model::{Node, NodeId, NodeKind, RepoFacts, RunFact, RunState, Totals, UsedFrom};

/// Most runs kept with one row.
const MAX_RUNS: usize = 50;

/// One agent run with what the row does not show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    /// Its id in the agents plugin's record.
    pub id: String,
    /// The run as the screen shows it.
    pub fact: RunFact,
    /// The last time anything of it changed, milliseconds since 1970.
    pub changed_ms: u64,
}

impl Run {
    /// The last time it was in use.
    #[must_use]
    pub fn used_ms(&self) -> u64 {
        self.fact
            .ended_ms
            .unwrap_or(self.changed_ms)
            .max(self.fact.started_ms)
    }
}

/// A repository or worktree with what is known of it.
#[derive(Clone, Copy, Debug)]
pub struct Row<'a> {
    /// Where it is.
    pub found: &'a Found,
    /// Its facts.
    pub facts: &'a RepoFacts,
    /// When its index was written.
    pub index_ms: Option<u64>,
}

/// What is known.
#[derive(Clone, Copy, Debug)]
pub struct Input<'a> {
    /// The locations, in the order of the setting.
    pub locations: &'a [PathBuf],
    /// What they really are, when the folders were read.
    pub places: &'a Places,
    /// The locations that are not there or cannot be read.
    pub missing: &'a [PathBuf],
    /// The home folder, shown as `~`.
    pub home: Option<&'a Path>,
    /// The repositories and worktrees.
    pub rows: &'a [Row<'a>],
    /// The agent runs.
    pub runs: &'a [Run],
    /// Folder and time of commands.
    pub commands: &'a [(PathBuf, u64)],
}

/// The rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Arranged {
    /// All rows, each at the index of its id.
    pub nodes: Vec<Node>,
    /// The locations.
    pub roots: Vec<NodeId>,
    /// Sums over everything.
    pub totals: Totals,
}

/// A row while the tree is being built.
struct Draft<'a> {
    kind: NodeKind,
    path: &'a Path,
    below: Vec<usize>,
    row: Option<Row<'a>>,
    worktree_of: Option<PathBuf>,
    runs: Vec<&'a Run>,
    last_command: Option<u64>,
    above: Option<usize>,
    /// A group shown only as the beginning of its one child's name.
    folded: bool,
}

impl<'a> Draft<'a> {
    fn new(kind: NodeKind, path: &'a Path, above: Option<usize>) -> Self {
        Self {
            kind,
            path,
            below: Vec::new(),
            row: None,
            worktree_of: None,
            runs: Vec::new(),
            last_command: None,
            above,
            folded: false,
        }
    }
}

/// Which row a folder belongs to: the row whose folder is the longest
/// beginning of it, by whole components. Rows and folders are compared as
/// [`Places::key`] has them, so it does not matter which of the two ways to
/// a location either is written.
#[derive(Clone, Debug, Default)]
pub struct Owners {
    at: HashMap<PathBuf, usize>,
    places: Places,
}

impl Owners {
    /// The owners of a finished tree, by row id.
    #[must_use]
    pub fn of(nodes: &[Node], places: &Places) -> Self {
        let mut o = Self::new(places);
        for n in nodes {
            // Of two rows of one folder: the repository and not the
            // location it is, and the first of two locations.
            if n.repo.is_some() {
                o.put(&n.path, n.id as usize);
            } else {
                o.put_new(&n.path, n.id as usize);
            }
        }
        o
    }

    fn new(places: &Places) -> Self {
        Self {
            at: HashMap::new(),
            places: places.clone(),
        }
    }

    fn put(&mut self, path: &Path, index: usize) {
        self.at.insert(self.places.key(path), index);
    }

    fn put_new(&mut self, path: &Path, index: usize) {
        self.at.entry(self.places.key(path)).or_insert(index);
    }

    /// The form folders are compared in.
    #[must_use]
    pub fn places(&self) -> &Places {
        &self.places
    }

    /// The row `folder` belongs to.
    #[must_use]
    pub fn find(&self, folder: &Path) -> Option<usize> {
        self.places
            .key(folder)
            .ancestors()
            .find_map(|a| self.at.get(a).copied())
    }
}

/// Builds the rows.
#[must_use]
pub fn arrange(input: &Input<'_>) -> Arranged {
    let mut drafts: Vec<Draft<'_>> = Vec::new();
    let mut owners = Owners::new(input.places);
    for (i, l) in input.locations.iter().enumerate() {
        drafts.push(Draft::new(NodeKind::Location, l, None));
        // Of two locations that are one folder, the first counts.
        owners.put_new(l, i);
    }

    // Repositories, and worktrees whose repository is not in the list.
    let mut mains: HashMap<&Path, usize> = HashMap::new();
    let listed: std::collections::HashSet<&Path> = input
        .rows
        .iter()
        .filter(|r| !r.found.repo.linked)
        .map(|r| r.found.id.as_path())
        .collect();
    let mut groups: HashMap<(usize, &Path), usize> = HashMap::new();
    for r in input.rows {
        let f = r.found;
        let attached = f
            .main_id
            .as_deref()
            .is_some_and(|m| f.repo.linked && listed.contains(m));
        let Some(location) = f
            .location
            .filter(|l| !attached && *l < input.locations.len())
        else {
            continue;
        };
        let above = group(
            &mut drafts,
            &mut groups,
            &mut owners,
            location,
            &input.locations[location],
            &f.repo.root,
        );
        let index = drafts.len();
        let mut d = Draft::new(NodeKind::Repository, &f.repo.root, Some(above));
        d.row = Some(*r);
        d.worktree_of.clone_from(&f.main);
        drafts.push(d);
        drafts[above].below.push(index);
        owners.put(&f.repo.root, index);
        if !f.repo.linked {
            mains.insert(&f.id, index);
        }
    }
    // Worktrees under their repository, wherever they lie.
    for r in input.rows {
        let f = r.found;
        let Some(&above) = f
            .main_id
            .as_deref()
            .filter(|_| f.repo.linked)
            .and_then(|m| mains.get(m))
        else {
            continue;
        };
        let index = drafts.len();
        let mut d = Draft::new(NodeKind::Worktree, &f.repo.root, Some(above));
        d.row = Some(*r);
        let inside = input
            .locations
            .iter()
            .any(|l| input.places.is_under(&f.repo.root, l));
        if !inside && f.location.is_none() {
            d.worktree_of.clone_from(&f.main);
        }
        drafts.push(d);
        drafts[above].below.push(index);
        owners.put(&f.repo.root, index);
    }

    // Runs, then the groups that are only a step on the way, then
    // commands (one in a folded group counts for the row above it).
    let mut known: HashMap<&Path, Option<usize>> = HashMap::new();
    for r in input.runs {
        let owner = *known
            .entry(&r.fact.cwd)
            .or_insert_with(|| owners.find(&r.fact.cwd));
        if let Some(i) = owner {
            drafts[i].runs.push(r);
        }
    }
    for d in &mut drafts {
        d.folded = d.kind == NodeKind::Group && d.below.len() == 1 && d.runs.is_empty();
    }
    for (cwd, at) in input.commands {
        let mut owner = *known.entry(cwd).or_insert_with(|| owners.find(cwd));
        while let Some(i) = owner {
            if drafts[i].folded {
                owner = drafts[i].above;
                continue;
            }
            drafts[i].last_command = drafts[i].last_command.max(Some(*at));
            break;
        }
    }

    let mut out = Arranged::default();
    for i in 0..input.locations.len() {
        let id = emit(&drafts, i, None, String::new(), input, &mut out.nodes);
        out.roots.push(id);
        add(&mut out.totals, &out.nodes[id as usize].totals);
    }
    out
}

/// The group (or the location itself) that holds the folder `root`, made
/// with the groups above it when it is new.
fn group<'a>(
    drafts: &mut Vec<Draft<'a>>,
    groups: &mut HashMap<(usize, &'a Path), usize>,
    owners: &mut Owners,
    location: usize,
    top: &'a Path,
    root: &'a Path,
) -> usize {
    let steps: Vec<&Path> = root
        .ancestors()
        .skip(1)
        .take_while(|a| a.starts_with(top) && *a != top)
        .collect();
    let mut above = location;
    for step in steps.into_iter().rev() {
        above = *groups.entry((location, step)).or_insert_with(|| {
            let index = drafts.len();
            drafts.push(Draft::new(NodeKind::Group, step, Some(above)));
            drafts[above].below.push(index);
            owners.put_new(step, index);
            index
        });
    }
    above
}

/// Adds the row `i` and everything below it; its id.
fn emit(
    drafts: &[Draft<'_>],
    i: usize,
    parent: Option<NodeId>,
    before: String,
    input: &Input<'_>,
    nodes: &mut Vec<Node>,
) -> NodeId {
    let d = &drafts[i];
    let own = if d.kind == NodeKind::Location {
        paths::shown(d.path, input.home)
    } else {
        paths::name(d.path)
    };
    let name = before + &own;
    if d.folded {
        // Joined as the system writes a path: a person on Windows reads
        // `a\b` here as everywhere else on the screen.
        let joined = format!("{name}{}", std::path::MAIN_SEPARATOR);
        return emit(drafts, d.below[0], parent, joined, input, nodes);
    }
    let id = NodeId::try_from(nodes.len()).unwrap_or(NodeId::MAX);
    let mut runs: Vec<&Run> = d.runs.clone();
    runs.sort_by(|a, b| (b.fact.started_ms, &b.id).cmp(&(a.fact.started_ms, &a.id)));
    let mut totals = Totals::default();
    for r in &runs {
        match r.fact.state {
            RunState::Working => totals.working += 1,
            RunState::Waiting => totals.waiting += 1,
            RunState::Ended => {}
        }
    }
    let mut used: Option<(u64, UsedFrom)> = None;
    let mut newer = |at: Option<u64>, from: UsedFrom| {
        if let Some(at) = at.filter(|a| *a > 0)
            && used.is_none_or(|(u, _)| at > u)
        {
            used = Some((at, from));
        }
    };
    if let Some(r) = &d.row {
        let f = r.facts;
        totals.repositories = u32::from(d.kind == NodeKind::Repository);
        totals.with_changes = u32::from(f.has_changes());
        totals.not_pushed = u32::from(f.not_pushed());
        totals.behind = u32::from(f.ahead_behind.is_some_and(|(_, b)| b > 0));
        newer(f.last_commit.as_ref().map(|c| c.at_ms), UsedFrom::Commit);
    }
    newer(runs.iter().map(|r| r.used_ms()).max(), UsedFrom::Agent);
    newer(d.last_command, UsedFrom::Command);
    newer(d.row.and_then(|r| r.index_ms), UsedFrom::Index);
    nodes.push(Node {
        id,
        parent,
        kind: d.kind,
        name,
        path: d.path.to_path_buf(),
        missing: d.kind == NodeKind::Location && input.missing.iter().any(|m| m == d.path),
        children: Vec::new(),
        repo: d.row.map(|r| r.facts.clone()),
        worktree_of: d.worktree_of.clone(),
        runs: runs.iter().take(MAX_RUNS).map(|r| r.fact.clone()).collect(),
        last_command_ms: d.last_command,
        last_used_ms: None,
        last_used_from: None,
        totals: Totals::default(),
    });

    let mut below: Vec<(String, usize)> = d
        .below
        .iter()
        .map(|&c| (order_name(drafts, c), c))
        .collect();
    below.sort_by(|a, b| (&a.0, drafts[a.1].path).cmp(&(&b.0, drafts[b.1].path)));
    let mut children = Vec::with_capacity(below.len());
    for (_, c) in below {
        let child = emit(drafts, c, Some(id), String::new(), input, nodes);
        let n = &nodes[child as usize];
        add(&mut totals, &n.totals);
        if let (Some(at), Some(from)) = (n.last_used_ms, n.last_used_from)
            && used.is_none_or(|(u, _)| at > u)
        {
            used = Some((at, from));
        }
        children.push(child);
    }
    let n = &mut nodes[id as usize];
    n.children = children;
    n.totals = totals;
    n.last_used_ms = used.map(|u| u.0);
    n.last_used_from = used.map(|u| u.1);
    id
}

/// The name a row sorts by: what it is shown as, without regard to case.
fn order_name(drafts: &[Draft<'_>], mut i: usize) -> String {
    let mut name = String::new();
    loop {
        name.push_str(&paths::name(drafts[i].path).to_lowercase());
        if !drafts[i].folded {
            return name;
        }
        name.push(std::path::MAIN_SEPARATOR);
        i = drafts[i].below[0];
    }
}

fn add(to: &mut Totals, t: &Totals) {
    to.repositories += t.repositories;
    to.with_changes += t.with_changes;
    to.not_pushed += t.not_pushed;
    to.behind += t.behind;
    to.working += t.working;
    to.waiting += t.waiting;
}

/// The time stamp of the index, for [`Row::index_ms`].
#[must_use]
pub fn index_ms(s: &crabitty_gitread::find::Stamps) -> Option<u64> {
    s.index.map(repo::time_ms)
}

#[cfg(test)]
mod tests {
    use crabitty_gitread::find::Repo;

    use super::*;
    use crate::model::{CommitFact, HeadFact, ReadState};

    fn abs(p: &str) -> PathBuf {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        p.split('/')
            .filter(|c| !c.is_empty())
            .fold(PathBuf::from(root), |acc, c| acc.join(c))
    }

    fn found(p: &str, location: Option<usize>, main: Option<&str>) -> Found {
        let root = abs(p);
        let common = abs(main.unwrap_or(p)).join(".git");
        Found {
            id: paths::key(&root),
            shared: paths::key(&common),
            location,
            main: main.map(abs),
            main_id: main.map(|m| paths::key(&abs(m))),
            repo: Repo {
                git_dir: common.clone(),
                common_dir: common,
                linked: main.is_some(),
                root,
            },
        }
    }

    fn facts(changed: u32, ahead: u32, behind: u32, commit: u64) -> RepoFacts {
        RepoFacts {
            head: HeadFact::Branch("main".into()),
            changed,
            ahead_behind: Some((ahead, behind)),
            last_commit: (commit > 0).then(|| CommitFact {
                short: "abc".into(),
                at_ms: commit,
                author: String::new(),
                subject: String::new(),
            }),
            ..repo::unread(ReadState::Fresh(1))
        }
    }

    fn run(id: &str, cwd: &str, state: RunState, started: u64) -> Run {
        Run {
            id: id.into(),
            fact: RunFact {
                agent: "claude".into(),
                title: "Claude Code".into(),
                cwd: abs(cwd),
                started_ms: started,
                ended_ms: (state == RunState::Ended).then_some(started + 5),
                end_known: true,
                state,
                resume: None,
            },
            changed_ms: started + 7,
        }
    }

    struct Known {
        places: Places,
        locations: Vec<PathBuf>,
        rows: Vec<(Found, RepoFacts, Option<u64>)>,
        runs: Vec<Run>,
        commands: Vec<(PathBuf, u64)>,
    }

    impl Known {
        fn arrange(&self) -> Arranged {
            let rows: Vec<Row<'_>> = self
                .rows
                .iter()
                .map(|(found, facts, index_ms)| Row {
                    found,
                    facts,
                    index_ms: *index_ms,
                })
                .collect();
            arrange(&Input {
                locations: &self.locations,
                places: &self.places,
                missing: &[abs("srv")],
                home: Some(&abs("home/dana")),
                rows: &rows,
                runs: &self.runs,
                commands: &self.commands,
            })
        }
    }

    /// `depth name` of every row, in the order of the screen.
    fn drawn(a: &Arranged) -> Vec<String> {
        fn go(a: &Arranged, id: NodeId, depth: usize, out: &mut Vec<String>) {
            let n = &a.nodes[id as usize];
            assert_eq!(n.id, id);
            out.push(format!("{}{:?} {}", "  ".repeat(depth), n.kind, n.name));
            for &c in &n.children {
                assert_eq!(a.nodes[c as usize].parent, Some(id));
                go(a, c, depth + 1, out);
            }
        }
        let mut out = Vec::new();
        for &r in &a.roots {
            go(a, r, 0, &mut out);
        }
        out
    }

    fn known() -> Known {
        Known {
            places: Places::default(),
            locations: vec![abs("home/dana/code"), abs("srv")],
            rows: vec![
                (
                    found("home/dana/code/shell/app", Some(0), None),
                    facts(2, 1, 0, 100),
                    None,
                ),
                (
                    found("home/dana/code/shell/Web", Some(0), None),
                    facts(0, 0, 3, 200),
                    None,
                ),
                (
                    found("home/dana/code/fin/bank", Some(0), None),
                    facts(0, 0, 0, 300),
                    Some(900),
                ),
                (
                    found(
                        "home/dana/code/shell/trees/x",
                        Some(0),
                        Some("home/dana/code/shell/app"),
                    ),
                    facts(1, 0, 0, 0),
                    None,
                ),
                (
                    found("far/w", None, Some("home/dana/code/shell/app")),
                    facts(0, 0, 0, 0),
                    None,
                ),
                (
                    found("srv/lone", Some(1), Some("elsewhere/main")),
                    facts(0, 0, 0, 50),
                    None,
                ),
            ],
            runs: vec![],
            commands: vec![],
        }
    }

    // Broken, the tree would be a staircase, worktrees would stand apart
    // from their repository, or rows would be missing.
    #[test]
    fn the_tree_has_groups_and_worktrees_where_they_belong() {
        let a = known().arrange();
        let home = format!("Location ~{}code", std::path::MAIN_SEPARATOR);
        let srv = format!("Location {}", abs("srv").display());
        let bank = format!("  Repository fin{}bank", std::path::MAIN_SEPARATOR);
        assert_eq!(
            drawn(&a),
            [
                home.as_str(),
                bank.as_str(),
                "  Group shell",
                "    Repository app",
                "      Worktree w",
                "      Worktree x",
                "    Repository Web",
                srv.as_str(),
                "  Repository lone",
            ]
        );
        let by = |n: &str| a.nodes.iter().find(|x| x.name == n).expect("a row");
        // Only a location is marked as not there.
        let gone: Vec<&Path> = a
            .nodes
            .iter()
            .filter(|n| n.missing)
            .map(|n| n.path.as_path())
            .collect();
        assert_eq!(gone, [abs("srv")]);
        // Marked with its repository only where that cannot be seen.
        assert_eq!(by("w").worktree_of, Some(abs("home/dana/code/shell/app")));
        assert_eq!(by("x").worktree_of, None);
        assert_eq!(by("lone").worktree_of, Some(abs("elsewhere/main")));
    }

    // Broken, "12 of 161 with changes" would count worktrees as
    // repositories, or a group would not show what is below it.
    #[test]
    fn sums_and_last_use_go_up() {
        let a = known().arrange();
        assert_eq!(
            a.totals,
            Totals {
                repositories: 4,
                with_changes: 2,
                not_pushed: 1,
                behind: 1,
                working: 0,
                waiting: 0
            }
        );
        let shell = a.nodes.iter().find(|n| n.name == "shell").expect("a row");
        assert_eq!(
            (shell.totals.repositories, shell.totals.with_changes),
            (2, 2)
        );
        assert_eq!(
            (shell.last_used_ms, shell.last_used_from),
            (Some(200), Some(UsedFrom::Commit))
        );
        let top = &a.nodes[a.roots[0] as usize];
        assert_eq!(
            (top.last_used_ms, top.last_used_from),
            (Some(900), Some(UsedFrom::Index))
        );
    }

    // Broken, a run started in the folder above three repositories would
    // be lost or shown on one of them.
    #[test]
    fn runs_and_commands_go_to_the_longest_folder() {
        let mut k = known();
        k.runs = vec![
            run("1", "home/dana/code/shell", RunState::Working, 1_000),
            run(
                "2",
                "home/dana/code/shell/app/src/deep",
                RunState::Waiting,
                2_000,
            ),
            run("3", "home/dana/code/shell/trees/x", RunState::Ended, 3_000),
            run(
                "4",
                "home/dana/code/shell/application",
                RunState::Ended,
                500,
            ),
            run("5", "nowhere", RunState::Working, 9_000),
        ];
        k.commands = vec![
            (abs("home/dana/code/fin/bank/src"), 5_000),
            (abs("home/dana/code/fin"), 7_000),
        ];
        let a = k.arrange();
        let by = |n: &str| a.nodes.iter().find(|x| x.name == n).expect("a row");
        let started = |n: &str| -> Vec<u64> { by(n).runs.iter().map(|r| r.started_ms).collect() };
        assert_eq!(started("shell"), [1_000, 500]);
        assert_eq!(started("app"), [2_000]);
        assert_eq!(started("x"), [3_000]);
        assert_eq!((a.totals.working, a.totals.waiting), (1, 1));
        assert_eq!(by("app").last_used_from, Some(UsedFrom::Agent));
        assert_eq!(by("x").last_used_ms, Some(3_005));
        // `fin` is only a step on the way: its command counts above it.
        let folded = format!("fin{}bank", std::path::MAIN_SEPARATOR);
        assert_eq!(by(&folded).last_command_ms, Some(5_000));
        assert_eq!(a.nodes[a.roots[0] as usize].last_command_ms, Some(7_000));

        // A run of its own makes the step a group again.
        k.runs
            .push(run("6", "home/dana/code/fin", RunState::Working, 1));
        let a = k.arrange();
        let shown = drawn(&a);
        assert!(shown.contains(&"  Group fin".to_owned()), "{shown:?}");
        assert!(
            shown.contains(&"    Repository bank".to_owned()),
            "{shown:?}"
        );
    }

    // Broken, an agent started in the folder that holds several
    // repositories would count for the whole location whenever the location
    // is written through a link: agents say the folder it really is.
    #[test]
    fn both_ways_to_a_location_lead_to_its_rows() {
        let mut k = known();
        let (written, disk) = (abs("home/dana/code"), abs("data/src"));
        k.places = Places::of([(paths::key(&written), paths::key(&disk))].into_iter());
        k.runs = vec![
            run("1", "data/src/shell", RunState::Working, 1),
            run("2", "home/dana/code/shell", RunState::Working, 2),
            run("3", "data/src/shell/app/src", RunState::Working, 3),
            run("4", "data/src/shell/trees/x", RunState::Working, 4),
            run("5", "data/src", RunState::Working, 5),
        ];
        k.commands = vec![(abs("data/src/shell"), 70)];
        let a = k.arrange();
        let runs = |n: &str| {
            let n = a.nodes.iter().find(|x| x.name == n).expect("a row");
            n.runs.iter().map(|r| r.started_ms).collect::<Vec<_>>()
        };
        assert_eq!(runs("shell"), [2, 1]);
        assert_eq!((runs("app"), runs("x")), (vec![3], vec![4]));
        assert_eq!(a.nodes[a.roots[0] as usize].runs.len(), 1);
        let shell = a.nodes.iter().find(|x| x.name == "shell").expect("a row");
        assert_eq!(shell.last_command_ms, Some(70));
        let o = Owners::of(&a.nodes, &k.places);
        assert_eq!(o.find(&abs("data/src/shell/x")), Some(shell.id as usize));
        assert_eq!(o.find(&shell.path), Some(shell.id as usize));
    }

    // Broken, a location that is a repository itself would be empty, and
    // the folder of a run would belong to the location only.
    #[test]
    fn a_location_that_is_a_repository() {
        let mut k = known();
        k.locations = vec![abs("solo")];
        k.rows = vec![(found("solo", Some(0), None), facts(0, 0, 0, 1), None)];
        k.runs = vec![run("1", "solo/src", RunState::Working, 5)];
        let a = k.arrange();
        assert_eq!(a.nodes.len(), 2);
        assert_eq!(
            (a.nodes[1].name.as_str(), a.nodes[1].runs.len()),
            ("solo", 1)
        );
        assert!(a.nodes[0].runs.is_empty());
        assert_eq!(a.nodes[0].totals.working, 1);
        let o = Owners::of(&a.nodes, &Places::default());
        assert_eq!(o.find(&abs("solo/x")), Some(1));
        assert_eq!(o.find(&abs("sol")), None);
    }

    // Broken, one row could carry thousands of runs to the screen.
    #[test]
    fn runs_of_a_row_are_limited_but_all_counted() {
        let mut k = known();
        k.runs = (0..80)
            .map(|i| run(&i.to_string(), "srv/lone", RunState::Working, i + 1))
            .collect();
        let a = k.arrange();
        let lone = a.nodes.iter().find(|n| n.name == "lone").expect("a row");
        assert_eq!((lone.runs.len(), lone.totals.working), (50, 80));
        assert_eq!(lone.runs[0].started_ms, 80);
    }
}
