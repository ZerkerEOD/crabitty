//! The threads of the store: each waits for work, takes it from the state
//! under the lock, does it without, and puts the answer in.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use crabitty_gitread::run::RunError;

use super::activity::{self, Times};
use super::outside::Parts;
use super::state::{Entry, KeptDetails, KeptTimes, State, WantActivity};
use super::{Wake, github, keep};
use crate::model::{
    Activity, Details, GithubFacts, HeadFact, NodeKind, ReadState, Snapshot, SourceState,
};
use crate::others::{self, Told};
use crate::scan::arrange::Owners;
use crate::scan::repo::{self, Permission, wall_ms};
use crate::scan::{Found, MAX_ENTRIES, MAX_REPOSITORIES, Walk, paths};
use crate::settings::Settings;

/// The least time between two snapshots.
const SETTLE_ROWS: u64 = 80;
/// The least time between two steps of the activity page.
const SETTLE_ACTIVITY: Duration = Duration::from_millis(200);
/// Repositories asked for commit times at once.
const LOGS: usize = 4;
/// Commits in the detail side.
const COMMITS: usize = repo::COMMITS as usize;
/// Commands in the detail side.
const COMMANDS: usize = 5;
/// Without a reason to wake a thread looks this often.
const IDLE: u64 = 60_000;

/// What tells a running answer that it is not wanted any more: each number
/// counts up with a new request.
#[derive(Debug, Default)]
pub struct Signals {
    /// The store is closing.
    pub gone: AtomicBool,
    /// Reads of the folders.
    pub folders: AtomicU64,
    /// Questions to the agents plugin.
    pub agents: AtomicU64,
    /// Questions to the audit log.
    pub history: AtomicU64,
    /// Requests for details.
    pub details: AtomicU64,
    /// Requests for the activity page.
    pub activity: AtomicU64,
}

impl Signals {
    fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }
}

/// What the store and its threads share.
pub struct Shared {
    /// Everything outside this program.
    pub parts: Parts,
    started: Instant,
    state: Mutex<State>,
    bell: Condvar,
    signals: Signals,
    rows: Mutex<Arc<Snapshot>>,
    /// The details asked for last.
    pub details: Mutex<Option<Arc<Details>>>,
    /// The activity asked for last.
    pub activity: Mutex<Option<Arc<Activity>>>,
    email: Mutex<Option<Option<String>>>,
    wake: Wake,
}

fn open<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A thread that ended badly must not take the screen with it.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Asks git again when it was ended for another reason than `over`; an
/// answer that failed is empty.
fn until_whole<T: Default>(
    over: &dyn Fn() -> bool,
    ask: impl Fn() -> Result<T, RunError>,
) -> Option<T> {
    while !over() {
        match ask() {
            Err(RunError::Cancelled) => std::thread::yield_now(),
            answer => return Some(answer.unwrap_or_default()),
        }
    }
    None
}

impl Shared {
    /// Before the threads start; the first snapshot has the locations.
    pub fn new(settings: Settings, wake: Wake, parts: Parts) -> Self {
        let mut state = State::new(settings, parts.home.clone());
        let mut first = state.snapshot();
        first.rev = 1;
        Self {
            started: Instant::now(),
            state: Mutex::new(state),
            bell: Condvar::new(),
            signals: Signals::default(),
            rows: Mutex::new(Arc::new(first)),
            details: Mutex::new(None),
            activity: Mutex::new(None),
            email: Mutex::new(None),
            wake,
            parts,
        }
    }

    /// The newest snapshot.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        open(&self.rows).clone()
    }

    /// Milliseconds on the store's clock, which only goes forward.
    fn now(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Changes the state and rings the bell.
    pub fn change<T>(&self, f: impl FnOnce(&mut State, &Signals) -> T) -> T {
        let out = f(&mut open(&self.state), &self.signals);
        self.bell.notify_all();
        out
    }

    /// Changes the state, ends every git that runs when `f` says so, and
    /// rings the bell. What is still wanted is asked again by the new
    /// state.
    pub fn change_and_end(&self, f: impl FnOnce(&mut State, &Signals) -> bool) {
        if self.change(f) {
            self.parts.git.end_running(false);
        }
    }

    /// The store closes: every thread leaves, every program ends.
    pub fn close(&self) {
        self.change(|_, s| s.gone.store(true, Ordering::Relaxed));
        self.parts.git.end_running(true);
    }

    /// Waits for the bell, or until `until` on the store's clock.
    fn wait<'a>(&self, g: MutexGuard<'a, State>, until: Option<u64>) -> MutexGuard<'a, State> {
        if self.signals.is_gone() {
            return g;
        }
        let ms = until
            .map_or(IDLE, |u| u.saturating_sub(self.now()))
            .clamp(1, IDLE);
        self.bell
            .wait_timeout(g, Duration::from_millis(ms))
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    fn call_wake(&self) {
        if !self.signals.is_gone() {
            (self.wake)();
        }
    }

    /// Whether the answer to the request `seq` is not wanted any more.
    fn over(&self, counter: &AtomicU64, seq: u64) -> bool {
        self.signals.is_gone() || counter.load(Ordering::Relaxed) != seq
    }

    // -------------------------------------------------------- the rows

    /// Lays out the rows whenever something changed, and writes the kept
    /// answers.
    pub fn publish(&self) {
        let mut last = 0u64;
        let mut saved = 0u64;
        loop {
            let mut g = open(&self.state);
            loop {
                if self.signals.is_gone() {
                    let rows = g.save.then(|| g.to_keep());
                    drop(g);
                    self.save(rows);
                    return;
                }
                let now = self.now();
                let rows_at = g.dirty.then_some(last + SETTLE_ROWS);
                // Nothing is written before the old answers were read.
                let save_at = (g.save && g.ready).then_some(saved + self.parts.pace.save);
                let next = rows_at.into_iter().chain(save_at).min();
                if next.is_some_and(|n| n <= now) {
                    break;
                }
                g = self.wait(g, next);
            }
            let now = self.now();
            let snapshot = g.dirty.then(|| g.snapshot());
            let rows = (g.save && g.ready && saved + self.parts.pace.save <= now).then(|| {
                saved = now;
                g.save = false;
                g.to_keep()
            });
            drop(g);
            if let Some(s) = snapshot {
                last = now;
                if self.put_rows(s) {
                    self.call_wake();
                }
            }
            self.save(rows);
        }
    }

    fn save(&self, rows: Option<Vec<keep::Kept>>) {
        if let (Some(rows), Some(state)) = (rows, &self.parts.state) {
            // Only the next start would be slower without it.
            let _ = keep::save(state, &rows);
        }
    }

    /// Puts the snapshot out unless it says what the last one said.
    fn put_rows(&self, mut s: Snapshot) -> bool {
        let mut out = open(&self.rows);
        s.rev = out.rev;
        let same = s.nodes == out.nodes
            && s.roots == out.roots
            && s.totals == out.totals
            && s.agents == out.agents
            && s.agent_starts == out.agent_starts
            && s.history == out.history
            && s.read_at_ms == out.read_at_ms
            && s.reading == out.reading
            && s.notes == out.notes
            && s.git_found == out.git_found;
        if same {
            return false;
        }
        s.rev += 1;
        *out = Arc::new(s);
        true
    }

    // ----------------------------------------------------- the folders

    /// Reads the kept answers once, then the locations whenever they are
    /// wanted.
    pub fn read_folders(&self) {
        loop {
            let mut g = open(&self.state);
            while !g.walk_wanted && !self.signals.is_gone() {
                g = self.wait(g, None);
            }
            if self.signals.is_gone() {
                return;
            }
            let seq = self.signals.folders.load(Ordering::Relaxed);
            let s = g.settings.clone();
            let first = !g.ready;
            let look = g.look_wanted;
            let complete_before = g.read_at_ms.is_some();
            drop(g);
            let over = || self.over(&self.signals.folders, seq);

            if first && let Some(state) = &self.parts.state {
                let kept: Vec<(Found, keep::Kept)> = keep::load(state)
                    .into_iter()
                    .filter_map(|k| Some((keep::found(&k, &s.folders)?, k)))
                    .collect();
                let trusted = keep::Trusted::load(state);
                if over() {
                    continue;
                }
                self.change(|st, _| {
                    st.trusted = trusted;
                    st.put_kept(kept);
                });
            }
            if look {
                self.parts.git.look();
                self.parts.outside.look();
                let found = self.parts.git.found();
                self.change(|st, _| {
                    st.look_wanted = false;
                    st.git_found = found;
                    st.dirty = true;
                });
            }
            self.change(|st, _| st.ready = true);

            let walk = Walk {
                git: &*self.parts.git,
                depth: s.depth,
                skip: &s.skip,
                cancelled: &over,
                max_repositories: MAX_REPOSITORIES,
                max_entries: MAX_ENTRIES,
            };
            let walked = walk.run(&s.folders, &mut |w| {
                // The first time rows appear location by location.
                if !complete_before {
                    self.change(|st, _| {
                        if !over() {
                            st.put_walked(w, false, 0);
                        }
                    });
                }
            });
            if let Some(w) = walked {
                self.change(|st, _| {
                    if !over() {
                        st.walk_wanted = false;
                        st.put_walked(&w, true, wall_ms());
                    }
                });
            }
        }
    }

    // ------------------------------------------------ the repositories

    /// Reads one repository after the other, the most wanted first.
    pub fn read_repositories(&self) {
        let pace = &self.parts.pace;
        loop {
            let mut g = open(&self.state);
            let id = loop {
                if self.signals.is_gone() {
                    return;
                }
                if g.ready
                    && let Some(id) = g.queue.take(self.now(), pace)
                {
                    break id;
                }
                let next = if g.ready { g.queue.next_at(pace) } else { None };
                g = self.wait(g, next);
            };
            let trusted = |g: &State, p: &Path| {
                g.trusted
                    .stamp(p)
                    .map_or(Permission::None, |s| Permission::While(s.to_owned()))
            };
            let Some((found, confirmed, given)) = g
                .entries
                .get_mut(&id)
                .map(|e| (e.found.clone(), e.confirmed, e.permission.take()))
            else {
                let now = self.now();
                g.queue.done(&id, now);
                continue;
            };
            let permission = given.unwrap_or_else(|| trusted(&g, &found.repo.root));
            drop(g);

            // A row from the kept answers names its git folder by guess.
            let found = if confirmed {
                Some(found)
            } else {
                self.parts
                    .git
                    .at(&found.repo.root)
                    .map(|r| Found::new(r, found.location))
                    .filter(|f| f.id == id)
            };
            let Some(found) = found else {
                let now = self.now();
                self.change(|st, _| st.queue.done(&id, now));
                continue;
            };
            let Some(answer) = repo::read(&*self.parts.git, &found, &permission) else {
                // Ended in the middle, for the store closes or reads
                // everything again; a word of the person's still counts.
                self.change(|st, _| {
                    if let Some(e) = st.entries.get_mut(&id)
                        && e.permission.is_none()
                        && matches!(permission, Permission::Once | Permission::FromNow)
                    {
                        e.permission = Some(permission);
                    }
                    st.queue.again(&id);
                });
                continue;
            };
            let now = self.now();
            let trust =
                self.change(|st, sig| st.put_read(&id, found, &permission, answer, now, sig));
            if let Some((path, stamp)) = trust {
                let mut list = self.change(|st, _| {
                    st.trusted.add(&path, &stamp);
                    st.trusted.clone()
                });
                if let Some(state) = &self.parts.state {
                    // It holds for this run also when it cannot be written.
                    let _ = list.add_and_save(state, &path, &stamp);
                }
            }
        }
    }

    /// Looks at the time stamps of the rows on the screen and has those
    /// that changed read at once.
    pub fn watch_stamps(&self) {
        let every = self.parts.pace.stamps;
        let mut next = every;
        loop {
            let mut g = open(&self.state);
            while self.now() < next && !self.signals.is_gone() {
                g = self.wait(g, Some(next));
            }
            if self.signals.is_gone() {
                return;
            }
            let rows: Vec<_> = g
                .queue
                .visible()
                .into_iter()
                .filter_map(|id| {
                    let e = g.entries.get(&id)?;
                    Some((id, e.found.repo.clone(), e.stamps?))
                })
                .collect();
            drop(g);
            let changed: Vec<PathBuf> = rows
                .into_iter()
                .take_while(|_| !self.signals.is_gone())
                .filter(|(_, r, before)| self.parts.git.stamps(r) != *before)
                .map(|(id, _, _)| id)
                .collect();
            if !changed.is_empty() {
                self.change(|st, _| {
                    for id in &changed {
                        st.queue.urge(id);
                    }
                });
            }
            next = self.now() + every;
        }
    }

    // ------------------------------------------------ the other plugins

    /// Asks the agents plugin: everything at the start and when the person
    /// reads everything again, then what changed, while the screen has the
    /// keyboard.
    pub fn ask_agents(&self) {
        const WHO: &str = "The agents plugin";
        loop {
            let mut g = open(&self.state);
            let (all, folders, asked) = loop {
                if self.signals.is_gone() {
                    return;
                }
                let next = g.agents_at + self.parts.pace.agents;
                if g.settings.agents_on && !g.settings.folders.is_empty() {
                    let folders = g.agent_folders();
                    let all = g.agents_wanted;
                    let due = g.focused && self.now() >= next;
                    if all || due {
                        break (all, folders, g.agents_asked.clone());
                    }
                    let new: Vec<PathBuf> = folders
                        .into_iter()
                        .filter(|f| !g.agents_asked.contains_key(f))
                        .collect();
                    if g.agents == SourceState::On && !new.is_empty() {
                        break (false, new, g.agents_asked.clone());
                    }
                }
                let until = (g.settings.agents_on && g.focused && !g.settings.folders.is_empty())
                    .then_some(next);
                g = self.wait(g, until);
            };
            let seq = self.signals.agents.load(Ordering::Relaxed);
            // After "not reachable" nothing is known: ask for everything.
            let all = all || g.agents != SourceState::On;
            g.agents_wanted = false;
            g.agents_at = self.now();
            drop(g);

            let over = || self.over(&self.signals.agents, seq);
            let ask = |q: Vec<std::ffi::OsString>| {
                self.parts.outside.product(&q, others::AGENTS_TIME, &over)
            };
            let mut failed = None;
            let mut starts = None;
            if all {
                match others::told(WHO, ask(others::agents_question()), others::parse_agents) {
                    None => continue,
                    Some(Told::Whole(a)) => starts = Some(a),
                    Some(Told::Off) => failed = Some(SourceState::Off),
                    Some(Told::Not(s)) => failed = Some(SourceState::NotReachable(s)),
                }
            }
            let mut answers = Vec::new();
            for f in folders {
                if failed.is_some() || over() {
                    break;
                }
                let since = asked.get(&f).copied().filter(|_| !all);
                // Agents say the folder they really run in.
                let real = if cfg!(windows) {
                    f.clone()
                } else {
                    paths::real(&f).unwrap_or_else(|| f.clone())
                };
                let begun = wall_ms();
                let q = others::runs_question(&real, since);
                match others::told(WHO, ask(q), others::parse_runs) {
                    None => break,
                    Some(Told::Whole(mut r)) => {
                        for run in &mut r.runs {
                            run.fact.cwd = paths::as_named(&run.fact.cwd);
                        }
                        answers.push((f, r.as_of_ms.unwrap_or(begun), r.runs));
                    }
                    Some(Told::Off) => failed = Some(SourceState::Off),
                    Some(Told::Not(s)) => failed = Some(SourceState::NotReachable(s)),
                }
            }
            self.change(|st, _| {
                if over() {
                    return;
                }
                if let Some(why) = failed {
                    st.put_agents_gone(why);
                    return;
                }
                if all {
                    st.agents_asked.clear();
                    st.runs = Arc::default();
                }
                if let Some(s) = starts {
                    st.agent_starts = s;
                }
                let mut runs = (*st.runs).clone();
                for (f, at, newer) in answers {
                    st.agents_asked.insert(f, at);
                    others::merge(&mut runs, newer);
                }
                st.runs = Arc::new(runs);
                st.agents = SourceState::On;
                st.dirty = true;
            });
        }
    }

    /// Asks the audit log at the start and when the person reads
    /// everything again; never by the clock, because every search is
    /// written to its list of accesses.
    pub fn ask_history(&self) {
        loop {
            let mut g = open(&self.state);
            while !self.signals.is_gone()
                && !(g.history_wanted && g.settings.history_on && !g.settings.folders.is_empty())
            {
                g = self.wait(g, None);
            }
            if self.signals.is_gone() {
                return;
            }
            let seq = self.signals.history.load(Ordering::Relaxed);
            g.history_wanted = false;
            drop(g);
            let over = || self.over(&self.signals.history, seq);
            let ran = self.parts.outside.product(
                &others::commands_question(),
                others::HISTORY_TIME,
                &over,
            );
            let host = self.parts.host.as_deref();
            let mut told = others::told("The audit log", ran, |o| others::parse_commands(o, host));
            if let Some(Told::Whole(all)) = &mut told {
                for c in all {
                    c.cwd = paths::as_named(&c.cwd);
                }
            }
            self.change(|st, _| {
                if over() {
                    return;
                }
                match told {
                    None => {}
                    Some(Told::Whole(c)) => st.put_commands(c),
                    Some(Told::Off) => st.put_history_gone(SourceState::Off),
                    Some(Told::Not(s)) => st.put_history_gone(SourceState::NotReachable(s)),
                }
            });
        }
    }

    // ------------------------------------------------------ the details

    /// The details of the row with the folder `path` are wanted.
    pub fn want_details(&self, path: &Path) {
        let now = self.now();
        // The screen asks after every snapshot; most ask nothing new.
        let is_same = |st: &State| {
            st.want_details
                .as_ref()
                .is_some_and(|w| w.path.as_os_str() == path.as_os_str())
        };
        if is_same(&open(&self.state)) {
            return;
        }
        let known = self.change(|st, sig| {
            let d = st.details_wanted(path, now, sig)?;
            // Under the lock of the state, as every other change of it.
            *open(&self.details) = Some(Arc::new(d));
            Some(())
        });
        if known.is_some() {
            self.call_wake();
        }
    }

    /// Reads the details of the row the person stays on.
    pub fn read_details(&self) {
        let mut done = 0u64;
        loop {
            let mut g = open(&self.state);
            let want = loop {
                if self.signals.is_gone() {
                    return;
                }
                let mut until = None;
                if let Some(w) = g.want_details.clone().filter(|w| w.seq != done) {
                    // A cursor that runs over the rows starts nothing.
                    let at = w.since + self.parts.pace.settle;
                    if self.now() >= at {
                        break w;
                    }
                    until = Some(at);
                }
                g = self.wait(g, until);
            };
            done = want.seq;
            let entry = g.entry_at(&want.path).cloned();
            let settings = g.settings.clone();
            let known = g
                .kept_details
                .get(&g.places.key(&want.path))
                .cloned()
                .unwrap_or_default();
            drop(g);
            let over = || self.over(&self.signals.details, want.seq);
            let put = |f: &dyn Fn(&mut KeptDetails, u64)| {
                let now = self.now();
                self.change(|st, _| {
                    if over() {
                        return;
                    }
                    let key = st.places.key(&want.path);
                    let k = st.kept_details.entry(key).or_default();
                    f(k, now);
                    *open(&self.details) = Some(Arc::new(k.details(&want.path)));
                });
                self.call_wake();
            };

            if known.commits.is_none()
                && let Some(c) = self.commits(entry.as_ref(), &over)
            {
                put(&|k, now| k.commits = Some((now, c.clone())));
            }
            std::thread::scope(|scope| {
                if known.commands.is_none() && settings.history_on {
                    // A search of the audit log may take a while; GitHub
                    // does not wait for it.
                    scope.spawn(|| {
                        if let Some(c) = self.commands(&want.path, &over) {
                            put(&|k, now| k.commands = Some((now, c.clone())));
                        }
                    });
                }
                if known.github.is_none()
                    && let Some(facts) = self.github(entry.as_ref(), settings.github, &over)
                {
                    put(&|k, now| k.github = Some((now, facts.clone())));
                }
            });
        }
    }

    /// The newest commits; `None` while the row itself is being read, or
    /// when they are not wanted any more.
    fn commits(
        &self,
        entry: Option<&Entry>,
        over: &dyn Fn() -> bool,
    ) -> Option<Vec<crate::model::CommitFact>> {
        let Some(e) = entry else {
            return Some(Vec::new());
        };
        if let Some(c) = &e.commits {
            return Some(c.clone());
        }
        if e.waiting() {
            return None;
        }
        let git = &*self.parts.git;
        // Nothing to ask for before the first commit.
        let Some(trust) = e
            .access
            .trust(git, &e.found.repo)
            .filter(|_| e.facts.last_commit.is_some())
        else {
            return Some(Vec::new());
        };
        let list = until_whole(over, || git.recent(&e.found.repo, trust, repo::COMMITS))?;
        Some(list.iter().take(COMMITS).map(repo::commit_fact).collect())
    }

    /// The newest commands that belong to the row with the folder `path`.
    fn commands(
        &self,
        path: &Path,
        over: &dyn Fn() -> bool,
    ) -> Option<Vec<crate::model::CommandFact>> {
        // A shell may have said the folder as it is written or as it
        // really is; the search looks for words, so each is asked for.
        let mut names = vec![path.to_path_buf()];
        names.extend(paths::real(path).filter(|r| paths::key(r) != paths::key(path)));
        let host = self.parts.host.as_deref();
        let mut list = Vec::new();
        for name in names {
            let q = others::folder_question(&name);
            let ran = self.parts.outside.product(&q, others::HISTORY_TIME, over);
            match others::told("The audit log", ran, |o| others::parse_commands(o, host))? {
                Told::Whole(l) => list.extend(l),
                Told::Off | Told::Not(_) => {}
            }
        }
        list.sort_by_key(|c| std::cmp::Reverse(c.fact.at_ms));
        // One command found under both names is one.
        list.dedup();
        let owners = open(&self.state).owners.clone();
        let row = owners.find(path);
        Some(
            list.into_iter()
                .filter(|c| row.is_some() && owners.find(&paths::as_named(&c.cwd)) == row)
                .take(COMMANDS)
                .map(|c| c.fact)
                .collect(),
        )
    }

    fn github(
        &self,
        entry: Option<&Entry>,
        on: bool,
        over: &(dyn Fn() -> bool + Sync),
    ) -> Option<GithubFacts> {
        let not = |s: &str| Some(GithubFacts::Not(s.to_owned()));
        let Some(e) = entry else {
            // A location or a group has no such section.
            return not("");
        };
        if !on {
            return not("Pull requests and CI are switched off in the settings.");
        }
        // Its read brings the details up again.
        if e.waiting() {
            return None;
        }
        let Some(name) = &e.facts.github else {
            return not("Its origin is not on github.com.");
        };
        github::read(name, e.branch.as_deref(), &|q| {
            self.parts.outside.gh(q, over)
        })
    }

    // ------------------------------------------------------------ fetch

    /// Fetches one repository after the other while the setting is on.
    pub fn fetch(&self) {
        loop {
            let mut g = open(&self.state);
            let e = loop {
                if self.signals.is_gone() {
                    return;
                }
                if let Some(e) = g.take_fetch(wall_ms()) {
                    break e;
                }
                // The time to the next one is in minutes; a row that comes
                // onto the screen rings the bell.
                let until = g.settings.fetch.then(|| self.now() + 5_000);
                g = self.wait(g, until);
            };
            drop(g);
            self.bell.notify_all();
            let git = &*self.parts.git;
            let result = match e.access.trust(git, &e.found.repo) {
                Some(trust) => git.fetch(&e.found.repo, trust),
                None => Err(RunError::NotPlain(Vec::new())),
            };
            self.change(|st, _| {
                st.fetches.done(&e.found, wall_ms(), &result);
                st.urge_shared(&e.found.shared);
                st.dirty = true;
            });
        }
    }

    // --------------------------------------------------------- activity

    /// The activity page of a row, or of everything, is wanted.
    pub fn want_activity(&self, scope: Option<&Path>, everybody: bool) {
        let now = self.now();
        let is_new = self.change(|st, sig| {
            let fresh = st.want_activity.as_ref().is_some_and(|w| {
                // To the letter: the screen compares the answer so.
                w.scope.as_deref().map(Path::as_os_str) == scope.map(Path::as_os_str)
                    && w.everybody == everybody
                    && w.done
                        .is_none_or(|d| now.saturating_sub(d) < activity::KEEP_MS)
            });
            if fresh {
                return false;
            }
            st.want_activity = Some(WantActivity {
                scope: scope.map(Path::to_path_buf),
                everybody,
                seq: sig.activity.fetch_add(1, Ordering::Relaxed) + 1,
                done: None,
            });
            // Never the page of another row.
            *open(&self.activity) = Some(Arc::new(Activity {
                scope: scope.map(Path::to_path_buf),
                everybody,
                ..Activity::default()
            }));
            true
        });
        if is_new {
            self.call_wake();
        }
    }

    /// The address the person commits with, looked up once.
    fn own_email(&self) -> Option<String> {
        open(&self.email)
            .get_or_insert_with(|| {
                activity::own_email(
                    self.parts.home.as_deref(),
                    self.parts.settings_folder.as_deref(),
                )
            })
            .clone()
    }

    /// Reads the activity page.
    pub fn read_activity(&self) {
        loop {
            let mut g = open(&self.state);
            let want = loop {
                if self.signals.is_gone() {
                    return;
                }
                if let Some(w) = g.want_activity.clone().filter(|w| w.done.is_none()) {
                    break w;
                }
                g = self.wait(g, None);
            };
            drop(g);
            let snapshot = self.snapshot();
            let g = open(&self.state);
            let rows = activity::below(&snapshot, &g.places, want.scope.as_deref());
            let entries: Vec<Entry> = snapshot
                .nodes
                .iter()
                .filter(|n| rows.contains(&n.id) && n.kind != NodeKind::Location)
                .filter(|n| n.repo.is_some())
                .filter_map(|n| g.entry_at(&n.path))
                .cloned()
                .collect();
            let now = self.now();
            let fresh = |e: &Entry| {
                g.times
                    .get(&(e.found.id.clone(), want.everybody))
                    .is_some_and(|t| now.saturating_sub(t.at) < activity::KEEP_MS)
            };
            // Rows not read yet have no answer; the page stays open for
            // them.
            let waiting = snapshot.reading || entries.iter().any(Entry::waiting);
            let todo: VecDeque<Entry> = entries
                .iter()
                .filter(|e| e.lasting() && !matches!(e.facts.head, HeadFact::Unknown))
                .filter(|e| matches!(e.facts.read, ReadState::Fresh(_)) && !fresh(e))
                .cloned()
                .collect();
            drop(g);
            let over = || self.over(&self.signals.activity, want.seq);
            self.put_activity(&want, &entries, false);
            self.read_times(&want, &entries, todo, &over);
            if over() {
                continue;
            }
            if waiting {
                let until = self.now() + 300;
                let mut g = open(&self.state);
                while self.now() < until && !over() {
                    g = self.wait(g, Some(until));
                }
                continue;
            }
            self.put_activity(&want, &entries, true);
        }
    }

    /// Reads the commit times of `todo`, a few at once, and shows the page
    /// as it fills.
    fn read_times(
        &self,
        want: &WantActivity,
        entries: &[Entry],
        todo: VecDeque<Entry>,
        over: &(dyn Fn() -> bool + Sync),
    ) {
        if todo.is_empty() {
            return;
        }
        let own = if want.everybody {
            None
        } else {
            self.own_email()
        };
        let todo = Mutex::new(todo);
        let git = &*self.parts.git;
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            for _ in 0..LOGS {
                let (tx, todo, own) = (tx.clone(), &todo, &own);
                scope.spawn(move || {
                    while !over() {
                        let Some(e) = open(todo).pop_front() else {
                            return;
                        };
                        let r = &e.found.repo;
                        let email = if want.everybody {
                            None
                        } else {
                            git.user_email(r).or_else(|| own.clone())
                        };
                        // Without an address no commit is known to be the
                        // person's, and nobody else's is shown as theirs.
                        let trust = e
                            .access
                            .trust(git, r)
                            .filter(|_| want.everybody || email.is_some());
                        let times = match trust {
                            Some(t) => until_whole(over, || {
                                git.commit_times(r, t, activity::DAYS, email.as_deref())
                            }),
                            None => Some(Vec::new()),
                        };
                        let Some(times) = times else {
                            return;
                        };
                        let _ = tx.send((e, times));
                    }
                });
            }
            drop(tx);
            let mut shown = Instant::now();
            for (e, times) in rx {
                let kept = KeptTimes {
                    at: self.now(),
                    times: Times {
                        shared: e.found.shared.clone(),
                        times: Arc::new(times),
                    },
                };
                open(&self.state)
                    .times
                    .insert((e.found.id.clone(), want.everybody), kept);
                if shown.elapsed() >= SETTLE_ACTIVITY {
                    self.put_activity(want, entries, false);
                    shown = Instant::now();
                }
            }
        });
    }

    /// Counts the page from what is known and puts it out.
    fn put_activity(&self, want: &WantActivity, entries: &[Entry], complete: bool) {
        let g = open(&self.state);
        let times = entries
            .iter()
            .filter_map(|e| {
                let t = g.times.get(&(e.found.id.clone(), want.everybody))?;
                Some((e.found.repo.root.clone(), t.times.clone()))
            })
            .collect();
        let (runs, commands, places) = (g.runs.clone(), g.commands.clone(), g.places.clone());
        drop(g);
        // The rows and which folder belongs to which, of one moment.
        let snapshot = self.snapshot();
        let owners = Owners::of(&snapshot.nodes, &places);
        let zone = crabitty_core::shown_time::Zone::local_shared();
        let mut page = activity::count(&activity::Input {
            snapshot: &snapshot,
            owners: &owners,
            scope: want.scope.as_deref(),
            everybody: want.everybody,
            times: &times,
            runs: &runs,
            commands: &commands,
            now_ms: wall_ms(),
            offset: &|t| zone.offset_at(t),
        });
        page.complete = complete;
        let put = self.change(|st, _| {
            if self.over(&self.signals.activity, want.seq) {
                return false;
            }
            if complete && let Some(w) = &mut st.want_activity {
                w.done = Some(self.now());
            }
            *open(&self.activity) = Some(Arc::new(page));
            true
        });
        if put {
            self.call_wake();
        }
    }
}
