//! The activity page: commits per day, agent runs per week, what was used
//! most, and what was left with changes. The counting is pure; the store
//! reads the commit times (one `log` per work tree, a few at once) and
//! keeps them for ten minutes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::model::{Activity, NodeId, NodeKind, Snapshot, SourceState};
use crate::others::Command;
use crate::scan::arrange::{Owners, Run};
use crate::scan::paths::Places;
use crate::scan::{files, paths};

/// How long commit times are kept, in milliseconds.
pub const KEEP_MS: u64 = 10 * 60_000;
/// How many days of commits are asked for: one more than shown, because
/// git counts from this moment and the page from midnight.
pub const DAYS: u16 = 31;
/// Days on the page.
const SHOWN_DAYS: usize = 30;
/// Weeks on the page.
const SHOWN_WEEKS: usize = 12;
/// Most rows of "used most".
const MAX_USED: usize = 10;
/// Most rows of "left with changes".
const MAX_LEFT: usize = 50;
/// Most agents with a line of their own.
const MAX_AGENTS: usize = 16;
/// Days after which changes count as left.
const LEFT_DAYS: u64 = 14;
const DAY_MS: u64 = 86_400_000;

/// Commit times (seconds since 1970) of one work tree.
#[derive(Clone, Debug)]
pub struct Times {
    /// The shared git folder ([`crate::scan::Found::shared`]).
    pub shared: PathBuf,
    /// The times.
    pub times: Arc<Vec<i64>>,
}

/// What the page is counted from.
pub struct Input<'a> {
    /// The rows.
    pub snapshot: &'a Snapshot,
    /// Which row a folder belongs to.
    pub owners: &'a Owners,
    /// The row the page is for; `None` for everything.
    pub scope: Option<&'a Path>,
    /// Whether everybody's commits were asked for.
    pub everybody: bool,
    /// Commit times by the folder of the row, as far as they are read.
    pub times: &'a HashMap<PathBuf, Times>,
    /// All agent runs.
    pub runs: &'a [Run],
    /// All commands.
    pub commands: &'a [Command],
    /// Now, milliseconds since 1970.
    pub now_ms: u64,
    /// Seconds east of UTC at a time in seconds since 1970.
    pub offset: &'a dyn Fn(i64) -> i32,
}

/// The rows at and below `scope`, by id; all rows without one.
#[must_use]
pub fn below(s: &Snapshot, places: &Places, scope: Option<&Path>) -> HashSet<NodeId> {
    let Some(scope) = scope else {
        return s.nodes.iter().map(|n| n.id).collect();
    };
    let mut todo: Vec<NodeId> = s
        .nodes
        .iter()
        .find(|n| places.same(&n.path, scope))
        .map(|n| n.id)
        .into_iter()
        .collect();
    let mut out = HashSet::new();
    while let Some(id) = todo.pop() {
        if out.insert(id)
            && let Some(n) = s.nodes.get(id as usize)
        {
            todo.extend(&n.children);
        }
    }
    out
}

#[derive(Default)]
struct Used {
    path: PathBuf,
    is_main: bool,
    /// How often each time occurs: a commit is in the history of several
    /// work trees and still counts once.
    commits: HashMap<i64, u32>,
    runs: u32,
    commands: u32,
}

/// Counts the page. `complete` is the caller's to set.
#[must_use]
pub fn count(i: &Input<'_>) -> Activity {
    let rows = below(i.snapshot, i.owners.places(), i.scope);
    let day_of = |ms: u64| -> i64 {
        let s = i64::try_from(ms / 1000).unwrap_or(i64::MAX / 2);
        (s + i64::from((i.offset)(s))).div_euclid(86_400)
    };
    let today = day_of(i.now_ms);
    // Days ago; `None` for the future.
    let ago = |ms: u64| usize::try_from(today - day_of(ms)).ok();
    let recent = |ms: u64| ago(ms).is_some_and(|a| a < SHOWN_DAYS);

    // Work trees of one repository are counted together.
    let mut used: BTreeMap<PathBuf, Used> = BTreeMap::new();
    let mut of_row: HashMap<NodeId, PathBuf> = HashMap::new();
    for n in i.snapshot.nodes.iter().filter(|n| rows.contains(&n.id)) {
        if n.repo.is_none() {
            continue;
        }
        let times = i.times.get(&n.path);
        // Before its commits are read a worktree is known by the row
        // above it.
        let shared = match (times, n.kind, n.parent) {
            (Some(t), _, _) => t.shared.clone(),
            (None, NodeKind::Worktree, Some(p)) => of_row
                .get(&p)
                .cloned()
                .unwrap_or_else(|| paths::key(&n.path)),
            (None, _, _) => paths::key(&n.path.join(".git")),
        };
        let u = used.entry(shared.clone()).or_default();
        let is_main = n.kind == NodeKind::Repository;
        if u.path.as_os_str().is_empty() || (is_main && !u.is_main) {
            u.path.clone_from(&n.path);
            u.is_main = is_main;
        }
        let mut own: HashMap<i64, u32> = HashMap::new();
        for t in times.iter().flat_map(|t| t.times.iter()) {
            *own.entry(*t).or_default() += 1;
        }
        for (t, c) in own {
            let most = u.commits.entry(t).or_default();
            *most = c.max(*most);
        }
        of_row.insert(n.id, shared);
    }

    let mut out = Activity {
        scope: i.scope.map(Path::to_path_buf),
        everybody: i.everybody,
        commits_per_day: vec![0; SHOWN_DAYS],
        ..Activity::default()
    };
    let seconds = |t: i64| u64::try_from(t).ok().map(|t| t.saturating_mul(1000));
    let mut commits: HashMap<PathBuf, u32> = HashMap::new();
    for (shared, u) in &used {
        for (t, c) in &u.commits {
            if let Some(a) = seconds(*t).and_then(ago).filter(|a| *a < SHOWN_DAYS) {
                out.commits_per_day[SHOWN_DAYS - 1 - a] += c;
                *commits.entry(shared.clone()).or_default() += c;
            }
        }
    }

    let owner = |folder: &Path| -> Option<NodeId> {
        let id = NodeId::try_from(i.owners.find(folder)?).ok()?;
        rows.contains(&id).then_some(id)
    };
    if i.snapshot.agents == SourceState::On {
        let mut weeks: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
        for r in i.runs {
            let Some(id) = owner(&r.fact.cwd) else {
                continue;
            };
            if let Some(w) = ago(r.fact.started_ms).map(|a| a / 7)
                && w < SHOWN_WEEKS
            {
                weeks
                    .entry(&r.fact.title)
                    .or_insert_with(|| vec![0; SHOWN_WEEKS])[SHOWN_WEEKS - 1 - w] += 1;
            }
            if recent(r.fact.started_ms)
                && let Some(u) = of_row.get(&id).and_then(|s| used.get_mut(s))
            {
                u.runs += 1;
            }
        }
        let mut weeks: Vec<(String, Vec<u32>)> =
            weeks.into_iter().map(|(t, w)| (t.to_owned(), w)).collect();
        weeks.sort_by_key(|(_, w)| std::cmp::Reverse(w.iter().sum::<u32>()));
        weeks.truncate(MAX_AGENTS);
        out.runs_per_week = weeks;
    }
    if i.snapshot.history == SourceState::On {
        for c in i.commands {
            if recent(c.fact.at_ms)
                && let Some(id) = owner(&c.cwd)
                && let Some(u) = of_row.get(&id).and_then(|s| used.get_mut(s))
            {
                u.commands += 1;
            }
        }
    }
    let mut most: Vec<(PathBuf, u32, u32, u32)> = used
        .iter()
        .map(|(shared, u)| {
            let c = commits.get(shared).copied().unwrap_or(0);
            (u.path.clone(), c, u.runs, u.commands)
        })
        .filter(|(_, c, r, k)| c + r + k > 0)
        .collect();
    most.sort_by(|a, b| {
        let sum = |x: &(PathBuf, u32, u32, u32)| x.1 + x.2 + x.3;
        sum(b).cmp(&sum(a)).then_with(|| a.0.cmp(&b.0))
    });
    most.truncate(MAX_USED);
    out.most_used = most;

    let mut left: Vec<(PathBuf, u64)> = i
        .snapshot
        .nodes
        .iter()
        .filter(|n| rows.contains(&n.id))
        .filter(|n| n.repo.as_ref().is_some_and(|r| r.has_changes()))
        .filter_map(|n| Some((n.path.clone(), n.last_used_ms?)))
        .filter(|(_, at)| i.now_ms.saturating_sub(*at) > LEFT_DAYS * DAY_MS)
        .collect();
    left.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    left.truncate(MAX_LEFT);
    out.left_with_changes = left;
    out
}

/// The address the person commits with, from their own git settings
/// (`~/.gitconfig`, else `git/config` in the settings folder). Files these
/// include are not read.
#[must_use]
pub fn own_email(home: Option<&Path>, config: Option<&Path>) -> Option<String> {
    let home = home?;
    let folder = config
        .filter(|c| c.is_absolute())
        .map_or_else(|| home.join(".config"), Path::to_path_buf);
    [home.join(".gitconfig"), folder.join("git").join("config")]
        .iter()
        // A link is common here (settings kept in a repository of their
        // own), so it is followed.
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .filter_map(|p| files::read(&p, 256 << 10))
        .find_map(|b| email_in(&String::from_utf8_lossy(&b)))
}

/// `user.email` in the text of a git settings file.
fn email_in(text: &str) -> Option<String> {
    let mut in_user = false;
    let mut found = None;
    for line in text.lines() {
        let mut line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            let Some((section, after)) = rest.split_once(']') else {
                in_user = false;
                continue;
            };
            in_user = section.trim().eq_ignore_ascii_case("user");
            line = after.trim();
        }
        if !in_user {
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("email")
        {
            let v = v.split(['#', ';']).next().unwrap_or("");
            let v = v.trim().trim_matches('"').trim();
            // The last one counts, as in git.
            found = (!v.is_empty() && v.len() <= 254 && !v.chars().any(char::is_control))
                .then(|| v.to_owned());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        CommandFact, HeadFact, Node, ReadState, RepoFacts, RunFact, RunState, Totals,
    };
    use crate::scan::repo;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(if cfg!(windows) {
            format!("C:\\{}", s.replace('/', "\\"))
        } else {
            format!("/{s}")
        })
    }

    fn node(id: NodeId, parent: Option<NodeId>, kind: NodeKind, path: &str) -> Node {
        let is_repo = matches!(kind, NodeKind::Repository | NodeKind::Worktree);
        Node {
            id,
            parent,
            kind,
            name: path.into(),
            path: p(path),
            missing: false,
            children: vec![],
            repo: is_repo.then(|| RepoFacts {
                head: HeadFact::Unknown,
                ..repo::unread(ReadState::Fresh(1))
            }),
            worktree_of: None,
            runs: vec![],
            last_command_ms: None,
            last_used_ms: None,
            last_used_from: None,
            totals: Totals::default(),
        }
    }

    /// `/c` with the repositories `a` (and its worktree `/w`) and `b`.
    fn snapshot() -> Snapshot {
        let mut nodes = vec![
            node(0, None, NodeKind::Location, "c"),
            node(1, Some(0), NodeKind::Repository, "c/a"),
            node(2, Some(1), NodeKind::Worktree, "w"),
            node(3, Some(0), NodeKind::Repository, "c/b"),
        ];
        nodes[0].children = vec![1, 3];
        nodes[1].children = vec![2];
        Snapshot {
            rev: 1,
            nodes,
            roots: vec![0],
            totals: Totals::default(),
            agents: SourceState::On,
            agent_starts: vec![],
            history: SourceState::On,
            read_at_ms: None,
            reading: false,
            notes: vec![],
            git_found: true,
        }
    }

    const DAY: i64 = 86_400;
    /// 23:30 UTC on some day.
    const NOW: i64 = 20_000 * DAY + 84_600;

    fn times(shared: &str, t: &[i64]) -> Times {
        Times {
            shared: p(shared),
            times: Arc::new(t.to_vec()),
        }
    }

    fn run(title: &str, cwd: &str, at: i64) -> Run {
        let ms = at as u64 * 1000;
        Run {
            id: format!("{title}{at}"),
            fact: RunFact {
                agent: "x".into(),
                title: title.into(),
                cwd: p(cwd),
                started_ms: ms,
                ended_ms: None,
                end_known: true,
                state: RunState::Working,
                resume: None,
            },
            changed_ms: ms,
        }
    }

    fn page(
        s: &Snapshot,
        scope: Option<&Path>,
        times: &HashMap<PathBuf, Times>,
        runs: &[Run],
        commands: &[Command],
        offset: i32,
    ) -> Activity {
        count(&Input {
            snapshot: s,
            owners: &Owners::of(&s.nodes, &Places::default()),
            scope,
            everybody: false,
            times,
            runs,
            commands,
            now_ms: NOW as u64 * 1000,
            offset: &|_| offset,
        })
    }

    // Broken, one commit would count once for every worktree that has it,
    // or fall on the wrong day of the person's calendar.
    #[test]
    fn commits_fall_on_their_day_once() {
        let s = snapshot();
        let t = HashMap::from([
            (
                p("c/a"),
                times("c/a/.git", &[NOW - 60, NOW - DAY, NOW - DAY]),
            ),
            (p("w"), times("c/a/.git", &[NOW - 30, NOW - 60, NOW - DAY])),
            (
                p("c/b"),
                times("c/b/.git", &[NOW - 29 * DAY, NOW - 30 * DAY, NOW + DAY]),
            ),
        ]);
        let a = page(&s, None, &t, &[], &[], 0);
        assert_eq!(a.commits_per_day.len(), 30);
        assert_eq!(a.commits_per_day[29], 2, "today");
        assert_eq!(a.commits_per_day[28], 2, "yesterday");
        assert_eq!(a.commits_per_day[0], 1);
        assert_eq!(a.commits_per_day.iter().sum::<u32>(), 5);
        assert_eq!(a.most_used, [(p("c/a"), 4, 0, 0), (p("c/b"), 1, 0, 0)]);
        // One hour east it is already tomorrow: `now` is 00:30.
        let t = HashMap::from([(p("c/b"), times("x", &[NOW - 3_600, NOW]))]);
        let a = page(&s, None, &t, &[], &[], 3_600);
        assert_eq!((a.commits_per_day[28], a.commits_per_day[29]), (1, 1));
        // Only the row asked for and what is below it.
        let b = p("c/b");
        let a = page(&s, Some(&b), &t, &[], &[], 0);
        assert_eq!((a.scope, a.commits_per_day[29]), (Some(b), 2));
        let none = p("nowhere");
        assert!(page(&s, Some(&none), &t, &[], &[], 0).most_used.is_empty());
    }

    // Broken, runs would be counted in the wrong week, or shown although
    // the agents plugin is off.
    #[test]
    fn runs_by_week_and_what_was_used_most() {
        let mut s = snapshot();
        let runs = [
            run("One", "c/b/src", NOW),
            run("One", "w", NOW - 7 * DAY),
            run("Two", "c", NOW - 83 * DAY),
            run("Two", "c/a", NOW - 84 * DAY),
            run("Two", "elsewhere", NOW),
        ];
        let command = |cwd: &str, at: i64| Command {
            cwd: p(cwd),
            fact: CommandFact {
                command: "x".into(),
                at_ms: at as u64 * 1000,
                exit: None,
            },
        };
        let commands = [
            command("c/b", NOW),
            command("c/b", NOW - 5),
            command("c/b", NOW - 40 * DAY),
        ];
        let a = page(&s, None, &HashMap::new(), &runs, &commands, 0);
        assert_eq!(a.runs_per_week.len(), 2);
        let one = &a.runs_per_week[0];
        assert_eq!((one.0.as_str(), one.1[10], one.1[11]), ("One", 1, 1));
        assert_eq!(
            (a.runs_per_week[1].1[0], a.runs_per_week[1].1.len()),
            (1, 12)
        );
        // The run in the worktree counts for its repository.
        assert_eq!(a.most_used, [(p("c/b"), 0, 1, 2), (p("c/a"), 0, 1, 0)]);
        s.agents = SourceState::Off;
        s.history = SourceState::Off;
        let a = page(&s, None, &HashMap::new(), &runs, &commands, 0);
        assert!(a.runs_per_week.is_empty() && a.most_used.is_empty());
    }

    // Broken, forgotten work would not be found again.
    #[test]
    fn changes_left_for_two_weeks() {
        let mut s = snapshot();
        let ago = |d: i64| Some((NOW - d * DAY) as u64 * 1000);
        for (i, days) in [(1usize, 20), (2, 13), (3, 30)] {
            s.nodes[i].last_used_ms = ago(days);
            s.nodes[i].repo.as_mut().expect("a repository").untracked = 1;
        }
        let a = page(&s, None, &HashMap::new(), &[], &[], 0);
        let left: Vec<PathBuf> = a.left_with_changes.into_iter().map(|l| l.0).collect();
        assert_eq!(left, [p("c/b"), p("c/a")]);
    }

    // Broken, the page would count nobody's commits as the person's.
    #[test]
    fn the_persons_address() {
        let text = "[core]\n\temail = no\n[User]\n name = D\n\tEmail = \"d@example.org\" ; x\n[user \"x\"]\nemail = y";
        assert_eq!(email_in(text).as_deref(), Some("d@example.org"));
        assert_eq!(email_in("[user] email = a@b\n").as_deref(), Some("a@b"));
        for none in [
            "",
            "[user]\nname = x",
            "[user",
            "email = a@b",
            "[user]\nemail =",
        ] {
            assert_eq!(email_in(none), None, "{none}");
        }
        let t = crate::scan::files::testing::Temp::new("email");
        t.file("h/.config/git/config", "[user]\nemail = two@example.org");
        let home = t.dir("h");
        let get = || own_email(Some(&home), None);
        assert_eq!(get().as_deref(), Some("two@example.org"));
        t.file("h/.gitconfig", "[user]\nemail = one@example.org");
        assert_eq!(get().as_deref(), Some("one@example.org"));
        assert_eq!(own_email(None, None), None);
    }
}
