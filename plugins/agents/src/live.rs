//! Which agents run, where, and which transcript is whose.
//!
//! A program runs an agent when the host's process list names it
//! (`processes.list:claude,codex`). Where it runs: the pane whose program
//! is the agent itself or one of its parents (`ancestors`), else outside
//! the daemon's panes. Whose transcript: the one whose recorded folder
//! (`cwd`) is the program's working folder and whose last write came after
//! the program started. When two programs could own the same transcript,
//! nothing is guessed: the program shows "transcript not known".
//!
//! Start times come in the system's own unit (Linux clock ticks since
//! boot, macOS microseconds since 1970, Windows 100 ns since 1601). Only
//! macOS's and Windows's can be turned into a wall-clock time; on Linux
//! the time the plugin first saw the program stands in for it (always
//! later than the real start, so it never lets an older transcript in).
//!
//! Everything here is plain data: the service feeds it what the host
//! answered.

use std::collections::{BTreeMap, BTreeSet};

use crate::host::ProcessInfo;
use crate::schema::Agent;

/// The unit of a process's start time on this system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartUnit {
    /// Clock ticks since boot (no wall-clock time can be made of it).
    LinuxTicks,
    /// Microseconds since 1970.
    MacMicros,
    /// 100 ns since 1601.
    WindowsFiletime,
}

impl StartUnit {
    /// This build's system.
    pub const HERE: Self = if cfg!(windows) {
        Self::WindowsFiletime
    } else if cfg!(target_os = "macos") {
        Self::MacMicros
    } else {
        Self::LinuxTicks
    };

    /// The start time in ms since the Unix epoch, where the unit allows
    /// it (`started` 0 is unknown).
    pub fn epoch_ms(self, started: u64) -> Option<u64> {
        if started == 0 {
            return None;
        }
        match self {
            Self::LinuxTicks => None,
            Self::MacMicros => Some(started / 1000),
            Self::WindowsFiletime => (started / 10_000).checked_sub(11_644_473_600_000),
        }
    }
}

/// Slack allowed between a program's start and its transcript's time
/// (the two clocks round differently).
pub const START_SLACK_MS: u64 = 1000;

/// One running agent program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Running {
    /// Which agent.
    pub agent: Agent,
    /// Its process id.
    pub pid: u32,
    /// Its start time in the system's unit (0: unknown).
    pub started: u64,
    /// Its working folder, when the host could read it.
    pub cwd: Option<String>,
    /// Its parents, nearest first.
    pub ancestors: Vec<u32>,
    /// The daemon pane it runs in.
    pub pane: Option<u64>,
}

/// The agent programs in a process list, one per agent: a program whose
/// parent chain holds another program of the same agent is that agent's
/// helper (an npm-installed Codex runs `node codex.js` with a native
/// `codex` below it; Windows runs `cmd /c claude.cmd` with `node` below)
/// and is left out, so the outermost stands for the agent.
pub fn agents_of(list: &[ProcessInfo]) -> Vec<Running> {
    let mut out = Vec::new();
    for p in list {
        let Some(agent) = Agent::from_name(&p.name) else {
            continue;
        };
        let inner = list.iter().any(|q| {
            q.pid != p.pid
                && Agent::from_name(&q.name) == Some(agent)
                && p.ancestors.contains(&q.pid)
        });
        if inner {
            continue;
        }
        out.push(Running {
            agent,
            pid: p.pid,
            started: p.started,
            cwd: p
                .cwd
                .clone()
                .filter(|c| crate::sanitize::valid_agent_path(&clean_folder(c))),
            ancestors: p.ancestors.clone(),
            pane: None,
        });
    }
    out.sort_by_key(|r| (r.started, r.pid));
    out
}

/// Places each program in the pane whose program is it or its nearest
/// parent (`panes`: pane id and the pid of its program).
pub fn place(running: &mut [Running], panes: &[(u64, u32)]) {
    for r in running.iter_mut() {
        r.pane = std::iter::once(r.pid)
            .chain(r.ancestors.iter().copied())
            .find_map(|pid| panes.iter().find(|(_, p)| *p == pid).map(|(id, _)| *id));
    }
}

/// A folder as compared: Windows's `\\?\` prefix dropped, trailing
/// separators dropped (not of a root).
pub fn clean_folder(p: &str) -> String {
    let p = p.strip_prefix(r"\\?\").unwrap_or(p);
    let mut s = p.to_owned();
    while s.len() > 1
        && (s.ends_with('/') || s.ends_with('\\'))
        && !s.ends_with(":\\")
        && !s.ends_with(":/")
    {
        s.pop();
    }
    s
}

/// A folder as a key: [`clean_folder`], and a drive path (Windows) in
/// lower case with `\` for `/`.
pub fn folder_key(p: &str) -> String {
    let c = clean_folder(p);
    if c.as_bytes().get(1) == Some(&b':') {
        c.replace('/', "\\").to_lowercase()
    } else {
        c
    }
}

/// Whether two folders are the same: exactly on Linux and macOS; on a
/// drive path (Windows) without regard to case or to `/` against `\`.
pub fn same_folder(a: &str, b: &str) -> bool {
    folder_key(a) == folder_key(b)
}

/// A program waiting for its transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    /// The program's identity in this scan (its process id; a pane's id
    /// when the host gives no process list).
    pub id: u64,
    /// A transcript must have been written at or after this (ms).
    pub bound_ms: u64,
    /// The transcript it had at the last scan, if any (kept while it
    /// is still a candidate: two agents never swap).
    pub sticky: Option<String>,
}

/// A transcript that may belong to a program of the group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Its registry key.
    pub key: String,
    /// Its last write (ms).
    pub mtime: u64,
}

/// Pairs the programs of one agent in one folder with the transcripts
/// recorded in that folder. The answer maps each pid to its transcript's
/// key; a program that is not in it has no known transcript.
///
/// - One program: the newest transcript written after it started.
/// - Several: each keeps the transcript it had; a free transcript goes to
///   the one program it can belong to, and only when it is the newest
///   that program could have. Anything else stays unknown.
pub fn pair(claims: &[Claim], cands: &[Candidate]) -> BTreeMap<u64, String> {
    let mut out = BTreeMap::new();
    let eligible = |c: &Candidate, cl: &Claim| c.mtime >= cl.bound_ms;
    if let [one] = claims {
        if let Some(c) = cands
            .iter()
            .filter(|c| eligible(c, one))
            .max_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| b.key.cmp(&a.key)))
        {
            out.insert(one.id, c.key.clone());
        }
        return out;
    }
    let mut taken: BTreeSet<String> = BTreeSet::new();
    for cl in claims {
        if let Some(s) = &cl.sticky
            && !taken.contains(s)
            && cands.iter().any(|c| &c.key == s)
        {
            taken.insert(s.clone());
            out.insert(cl.id, s.clone());
        }
    }
    loop {
        let mut progress = false;
        for cl in claims {
            if out.contains_key(&cl.id) {
                continue;
            }
            let mine: Vec<&Candidate> = cands
                .iter()
                .filter(|c| !taken.contains(&c.key) && eligible(c, cl))
                .collect();
            let Some(newest) = mine.iter().max_by_key(|c| c.mtime) else {
                continue;
            };
            let others = claims
                .iter()
                .any(|o| o.id != cl.id && !out.contains_key(&o.id) && eligible(newest, o));
            let tie = mine
                .iter()
                .any(|c| c.mtime == newest.mtime && c.key != newest.key);
            if !others && !tie {
                taken.insert(newest.key.clone());
                out.insert(cl.id, newest.key.clone());
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, name: &str, ancestors: &[u32], cwd: &str) -> ProcessInfo {
        ProcessInfo {
            pid,
            parent: ancestors.first().copied().unwrap_or(0),
            started: u64::from(pid),
            cwd: Some(cwd.into()),
            name: name.into(),
            ancestors: ancestors.to_vec(),
        }
    }

    /// Broken, an npm Codex would show as two agents (its `node` program
    /// and the native one below it), or a Claude Code below an unrelated
    /// program would be dropped.
    #[test]
    fn a_helper_below_its_agent_is_one_agent() {
        let list = [
            proc(10, "codex", &[5, 1], "/w"),
            proc(11, "codex", &[10, 5, 1], "/w"),
            proc(20, "claude", &[10, 5, 1], "/w"),
        ];
        let a = agents_of(&list);
        assert_eq!(a.iter().map(|r| r.pid).collect::<Vec<_>>(), vec![10, 20]);
    }

    /// Broken, an agent started straight as a pane's program, or below the
    /// pane's shell, would be taken for one outside the panes; or one
    /// outside would be put in a pane.
    #[test]
    fn panes_are_found_by_the_parent_chain() {
        let mut a = agents_of(&[
            proc(30, "claude", &[29, 1], "/a"),
            proc(40, "codex", &[1], "/b"),
            proc(50, "claude", &[49, 48, 1], "/c"),
        ]);
        place(&mut a, &[(7, 29), (8, 40), (9, 77)]);
        let by: BTreeMap<u32, Option<u64>> = a.iter().map(|r| (r.pid, r.pane)).collect();
        assert_eq!(by[&30], Some(7));
        assert_eq!(by[&40], Some(8));
        assert_eq!(by[&50], None);
    }

    /// Broken, a Windows program's start time would not become the wall
    /// clock (or Linux ticks would be read as one).
    #[test]
    fn start_units() {
        assert_eq!(StartUnit::LinuxTicks.epoch_ms(123_456), None);
        assert_eq!(
            StartUnit::MacMicros.epoch_ms(1_800_000_000_000_000),
            Some(1_800_000_000_000)
        );
        let ft = (1_800_000_000_000 + 11_644_473_600_000) * 10_000;
        assert_eq!(
            StartUnit::WindowsFiletime.epoch_ms(ft),
            Some(1_800_000_000_000)
        );
        assert_eq!(StartUnit::MacMicros.epoch_ms(0), None);
    }

    /// Broken, a Windows folder reported with a trailing `\`, another case
    /// or `/` would not match the transcript's; a Unix folder would match
    /// one that differs in case.
    #[test]
    fn folders_compare() {
        assert!(same_folder(r"C:\Users\u\proj\", "c:/users/u/proj"));
        assert!(same_folder(r"\\?\C:\w", r"C:\w"));
        assert!(same_folder("/home/u/p/", "/home/u/p"));
        assert!(!same_folder("/home/u/P", "/home/u/p"));
        assert!(!same_folder("/home/u/p", "/home/u/pq"));
        assert_eq!(clean_folder(r"C:\"), r"C:\");
    }

    fn cand(key: &str, mtime: u64) -> Candidate {
        Candidate {
            key: key.into(),
            mtime,
        }
    }

    fn claim(id: u64, bound_ms: u64, sticky: Option<&str>) -> Claim {
        Claim {
            id,
            bound_ms,
            sticky: sticky.map(Into::into),
        }
    }

    /// Broken, a lone agent would be given yesterday's transcript of its
    /// folder before it wrote its own, or not the newest of its own.
    #[test]
    fn one_agent_gets_the_newest_written_since_it_started() {
        let c = [cand("old", 100), cand("mine", 900), cand("older", 50)];
        assert_eq!(
            pair(&[claim(1, 500, None)], &c).get(&1).map(String::as_str),
            Some("mine")
        );
        assert!(pair(&[claim(1, 1000, None)], &c).is_empty());
    }

    /// Broken, two agents in one folder would trade transcripts from one
    /// scan to the next, or one would be given the other's.
    #[test]
    fn two_agents_in_one_folder_never_swap_and_never_guess() {
        // A started at 100 (alone, took tA); B started at 500.
        let c = [cand("tA", 950), cand("tB", 990)];
        let p = pair(&[claim(1, 100, Some("tA")), claim(2, 500, None)], &c);
        assert_eq!(p.get(&1).map(String::as_str), Some("tA"));
        assert_eq!(p.get(&2).map(String::as_str), Some("tB"));
        // Both new to the plugin, both transcripts written after both
        // started: nothing is guessed.
        let p = pair(&[claim(1, 100, None), claim(2, 500, None)], &c);
        assert!(p.is_empty(), "{p:?}");
        // A's last write came before B started, B's after: tB could
        // still be A's (A may have begun a new conversation), so neither
        // is guessed; once A's tie is known (it was alone before), B gets
        // the one left.
        let c = [cand("tA", 400), cand("tB", 990)];
        let p = pair(&[claim(1, 100, None), claim(2, 500, None)], &c);
        assert!(p.is_empty(), "{p:?}");
        let p = pair(&[claim(1, 100, Some("tA")), claim(2, 500, None)], &c);
        assert_eq!(p.get(&2).map(String::as_str), Some("tB"));
        // tB can only be A's, but A also could have the newer tA, which
        // B could have too: nothing is guessed.
        let c = [cand("tA", 990), cand("tB", 300)];
        let p = pair(&[claim(1, 100, None), claim(2, 500, None)], &c);
        assert!(p.is_empty(), "{p:?}");
        // A program that started after a transcript's last write cannot
        // own it: the lone candidate written after A alone started goes
        // to A.
        let c = [cand("tA", 300)];
        let p = pair(&[claim(1, 100, None), claim(2, 500, None)], &c);
        assert_eq!(p.get(&1).map(String::as_str), Some("tA"));
    }
}
