//! Everything the store knows, and how it changes. No thread, no file and
//! no program in here: the threads put answers in and take work out.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crabitty_gitread::find::Stamps;

use super::activity::Times;
use super::fetch::{Candidate, Fetches};
use super::keep::{self, Kept, Trusted};
use super::threads::Signals;
use crate::model::{
    AgentStart, CommitFact, Details, FetchState, GithubFacts, ReadState, RepoFacts, Snapshot,
    SourceState,
};
use crate::others::Command;
use crate::scan::arrange::{self, Input, Owners, Row, Run};
use crate::scan::paths::{self, Places};
use crate::scan::queue::Queue;
use crate::scan::repo::{self, Access, Permission};
use crate::scan::{Found, Walked};
use crate::settings::Settings;

/// How long the commits of the detail side are kept, in milliseconds.
const KEEP_COMMITS: u64 = 60_000;
/// How long its commands are kept.
const KEEP_COMMANDS: u64 = 5 * 60_000;
/// Rows whose details are kept.
const MAX_DETAILS: usize = 64;
/// Worktrees outside every location that agents are asked about.
const MAX_OUTSIDE: usize = 32;

/// One repository or worktree.
#[derive(Clone, Debug)]
pub struct Entry {
    /// Where it is.
    pub found: Found,
    /// Seen on the disk in this run, not only in the kept answers.
    pub confirmed: bool,
    /// The facts for the row.
    pub facts: RepoFacts,
    /// The time stamps they were read with.
    pub stamps: Option<Stamps>,
    /// The same as numbers, for the kept answers.
    pub stamps_ms: [Option<u64>; 4],
    /// When the index was written.
    pub index_ms: Option<u64>,
    /// What allowed the read.
    pub access: Access,
    /// The branch as its file names it.
    pub branch: Option<String>,
    /// Whether the branch follows a remote.
    pub fetchable: bool,
    /// What the person just allowed, for the next read.
    pub permission: Option<Permission>,
    /// The newest commits, of a row read only once.
    pub commits: Option<Vec<CommitFact>>,
}

impl Entry {
    fn new(found: Found, confirmed: bool) -> Self {
        Self {
            found,
            confirmed,
            facts: repo::unread(ReadState::Waiting),
            stamps: None,
            stamps_ms: [None; 4],
            index_ms: None,
            access: Access::No,
            branch: None,
            fetchable: false,
            permission: None,
            commits: None,
        }
    }

    /// Whether git may be asked about it at any time.
    pub fn lasting(&self) -> bool {
        matches!(self.access, Access::Plain | Access::Trusted(_))
    }

    /// Whether its first read in this run is still to come.
    pub fn waiting(&self) -> bool {
        matches!(self.facts.read, ReadState::Waiting | ReadState::Kept(_))
    }
}

/// The parts of one row's details, each with the time it was read.
#[derive(Clone, Debug, Default)]
pub struct KeptDetails {
    /// Commits.
    pub commits: Option<(u64, Vec<CommitFact>)>,
    /// Commands.
    pub commands: Option<(u64, Vec<crate::model::CommandFact>)>,
    /// GitHub.
    pub github: Option<(u64, GithubFacts)>,
    /// When it was last looked at.
    used: u64,
}

impl KeptDetails {
    /// Forgets what is too old at `now`.
    pub fn age(&mut self, now: u64) {
        let old = |at: u64, keep: u64| now.saturating_sub(at) >= keep;
        if self
            .commits
            .as_ref()
            .is_some_and(|c| old(c.0, KEEP_COMMITS))
        {
            self.commits = None;
        }
        if self
            .commands
            .as_ref()
            .is_some_and(|c| old(c.0, KEEP_COMMANDS))
        {
            self.commands = None;
        }
        if self
            .github
            .as_ref()
            .is_some_and(|c| old(c.0, super::github::KEEP_MS))
        {
            self.github = None;
        }
    }

    /// As the screen gets it.
    pub fn details(&self, path: &Path) -> Details {
        Details {
            path: path.to_path_buf(),
            commits: self.commits.as_ref().map(|c| c.1.clone()),
            commands: self.commands.as_ref().map(|c| c.1.clone()),
            github: self.github.as_ref().map(|c| c.1.clone()),
        }
    }
}

/// The row whose details are wanted.
#[derive(Clone, Debug)]
pub struct WantDetails {
    /// Its folder.
    pub path: PathBuf,
    /// Since when, on the store's clock.
    pub since: u64,
    /// The request this answers ([`Signals::details`]).
    pub seq: u64,
}

/// The activity page that is wanted.
#[derive(Clone, Debug)]
pub struct WantActivity {
    /// The row; `None` for everything.
    pub scope: Option<PathBuf>,
    /// Everybody's commits.
    pub everybody: bool,
    /// The request this answers ([`Signals::activity`]).
    pub seq: u64,
    /// When it was complete.
    pub done: Option<u64>,
}

/// Commit times kept for the activity page.
#[derive(Clone, Debug)]
pub struct KeptTimes {
    /// When they were read.
    pub at: u64,
    /// The times.
    pub times: Times,
}

/// Everything known.
pub struct State {
    /// The settings in force.
    pub settings: Settings,
    /// The home folder.
    pub home: Option<PathBuf>,

    /// The folders are to be read.
    pub walk_wanted: bool,
    /// They are being read.
    pub walking: bool,
    /// git and the other programs are to be looked for.
    pub look_wanted: bool,
    /// The kept answers were read and git was looked for.
    pub ready: bool,
    /// Whether git was found.
    pub git_found: bool,
    /// When the folders were last read to the end.
    pub read_at_ms: Option<u64>,
    walked_notes: Vec<String>,
    /// What the locations really are, as the last read found.
    looked: Places,
    /// The same, with the worktrees outside all of them.
    pub places: Places,
    missing: Vec<PathBuf>,
    walked: Vec<Found>,
    /// Rows from the kept answers that were not seen yet.
    kept: Vec<Found>,
    /// Worktrees by the repository whose list names them.
    listed: HashMap<PathBuf, Vec<Found>>,
    /// The rows, by [`Found::id`].
    pub entries: HashMap<PathBuf, Entry>,
    order: Vec<PathBuf>,
    /// Which one is read next.
    pub queue: Queue,
    /// The folders on the screen, as it names them, and their keys.
    visible: Vec<PathBuf>,
    visible_keys: HashSet<PathBuf>,
    /// The repositories the person trusts.
    pub trusted: Trusted,
    /// The fetches so far.
    pub fetches: Fetches,

    /// The agents plugin.
    pub agents: SourceState,
    /// The agents it knows.
    pub agent_starts: Vec<AgentStart>,
    /// The runs.
    pub runs: Arc<Vec<Run>>,
    /// Ask for all of them.
    pub agents_wanted: bool,
    /// The folders asked about, with the plugin's clock at the answer.
    pub agents_asked: HashMap<PathBuf, u64>,
    /// When the last question began, on the store's clock.
    pub agents_at: u64,
    /// Whether the screen has the keyboard.
    pub focused: bool,

    /// The audit log.
    pub history: SourceState,
    /// Ask for the commands.
    pub history_wanted: bool,
    /// The commands.
    pub commands: Arc<Vec<Command>>,
    command_times: Vec<(PathBuf, u64)>,

    /// The details wanted.
    pub want_details: Option<WantDetails>,
    /// Details by the key of the row's folder.
    pub kept_details: HashMap<PathBuf, KeptDetails>,
    /// The activity page wanted.
    pub want_activity: Option<WantActivity>,
    /// Commit times by [`Found::id`] and "everybody".
    pub times: HashMap<(PathBuf, bool), KeptTimes>,
    /// Which row a folder belongs to, for the newest snapshot.
    pub owners: Arc<Owners>,

    /// The rows are to be laid out again.
    pub dirty: bool,
    /// The kept answers are to be written.
    pub save: bool,
}

impl State {
    /// Before anything is read.
    pub fn new(settings: Settings, home: Option<PathBuf>) -> Self {
        let source = |on: bool| {
            if on {
                SourceState::Waiting
            } else {
                SourceState::Off
            }
        };
        Self {
            agents: source(settings.agents_on),
            history: source(settings.history_on),
            settings,
            home,
            walk_wanted: true,
            walking: true,
            look_wanted: true,
            ready: false,
            git_found: true,
            read_at_ms: None,
            walked_notes: Vec::new(),
            looked: Places::default(),
            places: Places::default(),
            missing: Vec::new(),
            walked: Vec::new(),
            kept: Vec::new(),
            listed: HashMap::new(),
            entries: HashMap::new(),
            order: Vec::new(),
            queue: Queue::default(),
            visible: Vec::new(),
            visible_keys: HashSet::new(),
            trusted: Trusted::default(),
            fetches: Fetches::default(),
            agent_starts: Vec::new(),
            runs: Arc::default(),
            agents_wanted: true,
            agents_asked: HashMap::new(),
            agents_at: 0,
            focused: true,
            history_wanted: true,
            commands: Arc::default(),
            command_times: Vec::new(),
            want_details: None,
            kept_details: HashMap::new(),
            want_activity: None,
            times: HashMap::new(),
            owners: Arc::default(),
            dirty: true,
            save: false,
        }
    }

    // -------------------------------------------------------- the rows

    /// Puts the kept answers in, before anything was read.
    pub fn put_kept(&mut self, rows: Vec<(Found, Kept)>) {
        for (found, k) in rows {
            let mut e = Entry::new(found.clone(), false);
            e.facts = k.facts;
            e.index_ms = k.index_ms;
            e.stamps_ms = k.stamps;
            self.entries.entry(found.id.clone()).or_insert(e);
            self.kept.push(found);
        }
        self.rebuild();
    }

    /// Puts in what a read of the folders found so far, or in the end.
    pub fn put_walked(&mut self, w: &Walked, complete: bool, wall_ms: u64) {
        self.walked.clone_from(&w.repos);
        self.looked.clone_from(&w.places);
        self.missing.clone_from(&w.missing);
        // Nothing is shown below a location that is not there.
        let (missing, folders) = (&self.missing, &self.settings.folders);
        self.kept.retain(|f| {
            !f.location
                .and_then(|l| folders.get(l))
                .is_some_and(|l| missing.contains(l))
        });
        if complete {
            self.walked_notes = w.notes(self.home.as_deref());
            self.read_at_ms = Some(wall_ms);
            self.walking = false;
            // Rows of an earlier run that are gone; worktrees elsewhere
            // stay until their repository's own list is read.
            self.kept.retain(|f| f.location.is_none());
            self.save = true;
        }
        self.rebuild();
    }

    /// Puts in the worktrees `main` lists.
    pub fn put_listed(&mut self, main: &Path, list: Vec<Found>) {
        let kept = self.kept.len();
        self.kept
            .retain(|f| f.location.is_some() || f.main_id.as_deref() != Some(main));
        let same = self
            .listed
            .get(main)
            .map_or(list.is_empty(), |l| *l == list);
        if same && kept == self.kept.len() {
            return;
        }
        self.listed.insert(main.to_path_buf(), list);
        self.rebuild();
    }

    /// Makes the rows anew from what was found, keeping what is known of
    /// those that stay.
    fn rebuild(&mut self) {
        let mut old = std::mem::take(&mut self.entries);
        self.order.clear();
        let mut mains = HashSet::new();
        let listed = std::mem::take(&mut self.listed);
        {
            let mut put = |f: &Found, seen: bool| {
                if self.entries.contains_key(&f.id) {
                    return;
                }
                let e = match old.remove(&f.id) {
                    Some(mut e) => {
                        if seen {
                            e.found = f.clone();
                            e.confirmed = true;
                        } else {
                            e.found.location = f.location;
                        }
                        e
                    }
                    None => Entry::new(f.clone(), seen),
                };
                self.order.push(f.id.clone());
                self.entries.insert(f.id.clone(), e);
            };
            for f in &self.walked {
                put(f, true);
            }
            for f in &self.kept {
                if f.location.is_some() {
                    put(f, false);
                }
            }
            let known: Vec<Found> = self
                .walked
                .iter()
                .chain(self.kept.iter().filter(|f| f.location.is_some()))
                .filter(|f| !f.repo.linked)
                .cloned()
                .collect();
            for m in known {
                if !mains.insert(m.id.clone()) {
                    continue;
                }
                for f in listed.get(&m.id).into_iter().flatten() {
                    put(f, true);
                }
                for f in &self.kept {
                    if f.location.is_none() && f.main_id.as_ref() == Some(&m.id) {
                        put(f, false);
                    }
                }
            }
        }
        self.listed = listed;
        if self.read_at_ms.is_some() && !self.walking {
            self.listed.retain(|m, _| mains.contains(m));
        }
        self.places = self.looked.with(
            self.entries
                .values()
                .filter(|e| e.found.location.is_none())
                .map(|e| (paths::key(&e.found.repo.root), e.found.id.clone())),
        );
        self.queue.set(self.order.iter());
        self.show_visible();
        self.dirty = true;
    }

    /// Takes over the rows on the screen, by their folders.
    pub fn set_visible(&mut self, folders: &[PathBuf]) {
        if folders != self.visible {
            self.visible = folders.to_vec();
            self.show_visible();
        }
    }

    fn show_visible(&mut self) {
        self.visible_keys = self.visible.iter().map(|f| self.places.key(f)).collect();
        let (entries, visible, places) = (&self.entries, &self.visible_keys, &self.places);
        self.queue.set_visible(|id| {
            entries
                .get(id)
                .is_some_and(|e| visible.contains(&places.key(&e.found.repo.root)))
        });
    }

    /// The row with the folder `path`.
    pub fn entry_at(&self, path: &Path) -> Option<&Entry> {
        let key = self.places.key(path);
        self.entries.get(&key).or_else(|| {
            self.entries
                .values()
                .find(|e| self.places.key(&e.found.repo.root) == key)
        })
    }

    /// The person said to read a repository with settings of its own.
    pub fn permit(&mut self, path: &Path, always: bool) {
        let Some(id) = self.entry_at(path).map(|e| e.found.id.clone()) else {
            return;
        };
        if let Some(e) = self.entries.get_mut(&id) {
            e.permission = Some(if always {
                Permission::FromNow
            } else {
                Permission::Once
            });
            self.queue.urge(&id);
        }
    }

    /// Puts in what a read of the row `id` gave; the stamp to write down
    /// when the person just said to trust it.
    pub fn put_read(
        &mut self,
        id: &Path,
        found: Found,
        asked: &Permission,
        a: repo::Answer,
        now: u64,
        signals: &Signals,
    ) -> Option<(PathBuf, String)> {
        self.queue.done(id, now);
        let e = self.entries.get_mut(id)?;
        let path = found.repo.root.clone();
        e.found = found;
        e.confirmed = true;
        e.facts = a.facts;
        e.stamps = Some(a.stamps);
        e.stamps_ms = keep::stamps_ms(&a.stamps);
        e.index_ms = arrange::index_ms(&a.stamps);
        e.access = a.access;
        e.branch = a.branch;
        e.fetchable = a.fetchable;
        e.commits = a.commits;
        // Read once: not again before the person says so.
        let once = e.access == Access::Once;
        let trust = match (&e.access, asked) {
            (Access::Trusted(s), Permission::FromNow) => Some((path.clone(), s.clone())),
            _ => None,
        };
        self.queue.hold(id, once);
        if let Some(list) = a.worktrees {
            self.put_listed(id, list);
        }
        // Details that are open follow.
        let key = self.places.key(&path);
        if let Some(k) = self.kept_details.get_mut(&key) {
            k.commits = None;
        }
        if self
            .want_details
            .as_ref()
            .is_some_and(|w| self.places.key(&w.path) == key)
        {
            self.again_details(now, signals);
        }
        self.dirty = true;
        self.save = true;
        trust
    }

    // ---------------------------------------------- the screen's wishes

    /// New settings; whether what git does now is not wanted any more.
    pub fn set_settings(&mut self, new: Settings, signals: &Signals) -> bool {
        let old = std::mem::replace(&mut self.settings, new);
        let n = &self.settings;
        let mut end = old.fetch && !n.fetch;
        if (&old.folders, old.depth, &old.skip) != (&n.folders, n.depth, &n.skip) {
            let locations = &self.settings.folders;
            for f in self.walked.iter_mut().chain(&mut self.kept) {
                if f.location.is_some() {
                    f.location = locations
                        .iter()
                        .position(|l| paths::is_under(&f.repo.root, l));
                }
            }
            end = true;
            self.walked.retain(|f| f.location.is_some());
            self.kept
                .retain(|f| f.location.is_some() || f.main.is_some());
            self.rebuild();
            self.walk_wanted = true;
            self.walking = true;
            signals.folders.fetch_add(1, Ordering::Relaxed);
        }
        if old.agents_on != self.settings.agents_on || old.folders != self.settings.folders {
            self.agents_wanted = true;
            signals.agents.fetch_add(1, Ordering::Relaxed);
            if !self.settings.agents_on {
                self.put_agents_gone(SourceState::Off);
            } else if !old.agents_on {
                self.agents = SourceState::Waiting;
            }
        }
        if old.history_on != self.settings.history_on {
            signals.history.fetch_add(1, Ordering::Relaxed);
            self.put_history_gone(if self.settings.history_on {
                SourceState::Waiting
            } else {
                SourceState::Off
            });
            self.history_wanted = true;
            for k in self.kept_details.values_mut() {
                k.commands = None;
            }
        }
        if old.github != self.settings.github {
            for k in self.kept_details.values_mut() {
                k.github = None;
            }
        }
        if (old.github, old.history_on) != (self.settings.github, self.settings.history_on) {
            self.again_details(0, signals);
        }
        self.dirty = true;
        end
    }

    /// Everything again.
    pub fn read_all_again(&mut self, signals: &Signals) {
        self.walk_wanted = true;
        self.walking = true;
        self.look_wanted = true;
        signals.folders.fetch_add(1, Ordering::Relaxed);
        self.queue.urge_all();
        self.fetches.again();
        self.agents_wanted = true;
        signals.agents.fetch_add(1, Ordering::Relaxed);
        self.history_wanted = true;
        signals.history.fetch_add(1, Ordering::Relaxed);
        self.kept_details.clear();
        self.again_details(0, signals);
        self.times.clear();
        if let Some(w) = &mut self.want_activity {
            w.seq = signals.activity.fetch_add(1, Ordering::Relaxed) + 1;
            w.done = None;
        }
        self.dirty = true;
    }

    fn again_details(&mut self, now: u64, signals: &Signals) {
        if let Some(w) = &mut self.want_details {
            w.seq = signals.details.fetch_add(1, Ordering::Relaxed) + 1;
            w.since = now;
        }
    }

    /// The details of `path` are wanted; what is known of them, when they
    /// were not the ones wanted already. While a row stays chosen nothing
    /// is asked again by the clock: every search of the audit log is
    /// written down there. Its commits follow each read of the row.
    pub fn details_wanted(&mut self, path: &Path, now: u64, signals: &Signals) -> Option<Details> {
        if self
            .want_details
            .as_ref()
            .is_some_and(|w| w.path.as_os_str() == path.as_os_str())
        {
            return None;
        }
        let key = self.places.key(path);
        let k = self.kept_details.entry(key.clone()).or_default();
        k.age(now);
        k.used = now;
        let out = k.details(path);
        if self.kept_details.len() > MAX_DETAILS
            && let Some(oldest) = self
                .kept_details
                .iter()
                .filter(|(p, _)| **p != key)
                .min_by_key(|(_, k)| k.used)
                .map(|(p, _)| p.clone())
        {
            self.kept_details.remove(&oldest);
        }
        self.want_details = Some(WantDetails {
            path: path.to_path_buf(),
            since: now,
            seq: signals.details.fetch_add(1, Ordering::Relaxed) + 1,
        });
        Some(out)
    }

    // ------------------------------------------------ the other plugins

    /// The folders agents are asked about: the locations, and worktrees
    /// that lie outside all of them.
    pub fn agent_folders(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for l in &self.settings.folders {
            // One inside another is asked about with it.
            let inside = self
                .settings
                .folders
                .iter()
                .any(|o| !self.places.same(o, l) && self.places.is_under(l, o));
            if !inside && !out.iter().any(|o| self.places.same(o, l)) {
                out.push(l.clone());
            }
        }
        let outside: Vec<PathBuf> = self
            .order
            .iter()
            .filter_map(|id| self.entries.get(id))
            .filter(|e| e.found.location.is_none() && e.confirmed)
            .map(|e| e.found.repo.root.clone())
            .filter(|r| !out.iter().any(|l| self.places.is_under(r, l)))
            .take(MAX_OUTSIDE)
            .collect();
        out.extend(outside);
        out
    }

    /// The agents plugin gave no answer.
    pub fn put_agents_gone(&mut self, state: SourceState) {
        self.agents = state;
        self.agents_asked.clear();
        self.agent_starts.clear();
        self.runs = Arc::default();
        self.dirty = true;
    }

    /// The audit log gave no answer.
    pub fn put_history_gone(&mut self, state: SourceState) {
        self.history = state;
        self.commands = Arc::default();
        self.command_times.clear();
        self.dirty = true;
    }

    /// The commands of the audit log.
    pub fn put_commands(&mut self, commands: Vec<Command>) {
        self.history = SourceState::On;
        self.command_times = commands
            .iter()
            .map(|c| (c.cwd.clone(), c.fact.at_ms))
            .collect();
        self.commands = Arc::new(commands);
        self.dirty = true;
    }

    // ----------------------------------------------------------- fetch

    /// The row to fetch for now, marked as running.
    pub fn take_fetch(&mut self, wall_ms: u64) -> Option<Entry> {
        if !self.settings.fetch {
            return None;
        }
        let all = self
            .order
            .iter()
            .filter_map(|id| self.entries.get(id))
            .filter(|e| {
                e.confirmed
                    && e.fetchable
                    && e.lasting()
                    && matches!(e.facts.read, ReadState::Fresh(_))
            });
        let (visible, places) = (&self.visible_keys, &self.places);
        let id = self
            .fetches
            .take(
                all.map(|e| Candidate {
                    found: &e.found,
                    visible: visible.contains(&places.key(&e.found.repo.root)),
                    last_fetch_ms: e.facts.last_fetch_ms,
                }),
                wall_ms,
                self.settings.fetch_minutes,
            )?
            .id
            .clone();
        self.dirty = true;
        self.entries.get(&id).cloned()
    }

    /// Reads every work tree of the repository again.
    pub fn urge_shared(&mut self, shared: &Path) {
        for (id, e) in &self.entries {
            if e.found.shared == shared {
                self.queue.urge(id);
            }
        }
    }

    // -------------------------------------------------------- the rows

    /// Lays out the rows. `rev` is the caller's to count.
    pub fn snapshot(&mut self) -> Snapshot {
        self.dirty = false;
        let fetch_on = self.settings.fetch;
        for e in self.entries.values_mut() {
            e.facts.fetch = if fetch_on && e.fetchable && e.lasting() {
                self.fetches.state(&e.found)
            } else {
                FetchState::Off
            };
        }
        let rows: Vec<Row<'_>> = self
            .order
            .iter()
            .filter_map(|id| self.entries.get(id))
            .map(|e| Row {
                found: &e.found,
                facts: &e.facts,
                index_ms: e.index_ms,
            })
            .collect();
        let a = arrange::arrange(&Input {
            locations: &self.settings.folders,
            places: &self.places,
            missing: &self.missing,
            home: self.home.as_deref(),
            rows: &rows,
            runs: &self.runs,
            commands: &self.command_times,
        });
        self.owners = Arc::new(Owners::of(&a.nodes, &self.places));
        let mut notes = self.walked_notes.clone();
        if !self.git_found {
            notes.push(
                "git was not found, so only the branch of each repository is shown.".to_owned(),
            );
        }
        Snapshot {
            rev: 0,
            nodes: a.nodes,
            roots: a.roots,
            totals: a.totals,
            agents: self.agents.clone(),
            agent_starts: if self.agents == SourceState::On {
                self.agent_starts.clone()
            } else {
                Vec::new()
            },
            history: self.history.clone(),
            read_at_ms: self.read_at_ms,
            reading: self.walking,
            notes,
            git_found: self.git_found,
        }
    }

    /// The answers to keep for the next run.
    pub fn to_keep(&self) -> Vec<Kept> {
        self.order
            .iter()
            .filter_map(|id| self.entries.get(id))
            .map(|e| Kept {
                path: e.found.repo.root.clone(),
                main: e.found.main.clone(),
                facts: e.facts.clone(),
                index_ms: e.index_ms,
                stamps: e.stamps_ms,
            })
            .collect()
    }
}
