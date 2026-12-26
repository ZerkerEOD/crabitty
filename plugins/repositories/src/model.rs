//! What the reading side gives the screen: one immutable [`Snapshot`] at a
//! time. The reading side owns making it; the screen only reads it.
//!
//! Every text in here that came from a repository, a folder name, an agent
//! or a command is already clean (no control or bidirectional characters)
//! and capped, so the screen may draw it as it is.

use std::path::PathBuf;
use std::sync::Arc;

/// Index of a node in [`Snapshot::nodes`]. Stable only within one
/// snapshot; across snapshots a node is recognised by its path.
pub type NodeId = u32;

/// What a row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    /// A folder the person added.
    Location,
    /// A folder that holds repositories and is not one.
    Group,
    /// A repository's main work tree.
    Repository,
    /// A linked worktree.
    Worktree,
}

/// What `HEAD` is at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadFact {
    /// A branch.
    Branch(String),
    /// A commit, not a branch (12 characters of its name).
    Detached(String),
    /// Not known.
    Unknown,
}

/// Whether the facts of a repository are there, and how fresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadState {
    /// Nothing read yet; only what needs no program is filled.
    Waiting,
    /// Kept from an earlier run of the screen (read at this time,
    /// milliseconds since 1970); being read again.
    Kept(u64),
    /// Read at this time.
    Fresh(u64),
    /// Its own config is not plain and the person has not said to read
    /// it. The keys that are not on the list (at most 3, cut).
    NotPlain(Vec<String>),
    /// No git program was found.
    NoGit,
    /// The last read failed: one plain sentence.
    Failed(String),
}

/// The state of the background fetch for one repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FetchState {
    /// Fetch is off, or this repository has no remote to fetch.
    #[default]
    Off,
    /// Waiting for its turn.
    Due,
    /// Running now.
    Running,
    /// It would need a key, a password or an answer; not tried again
    /// until the person reads everything again.
    NeedsPerson,
    /// The last fetch failed: one plain sentence.
    Failed(String),
}

/// One changed path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathFact {
    /// The path inside the repository.
    pub path: String,
    /// What kind of change.
    pub change: crabitty_gitread::status::Change,
}

/// One commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFact {
    /// 12 characters of its name.
    pub short: String,
    /// Committer time, milliseconds since 1970.
    pub at_ms: u64,
    /// Author name.
    pub author: String,
    /// First line of the message.
    pub subject: String,
}

/// The git facts of a repository or worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoFacts {
    /// Whether and when these were read.
    pub read: ReadState,
    /// What `HEAD` is at (read without git, so always filled).
    pub head: HeadFact,
    /// The branch it follows (`origin/main`).
    pub follows: Option<String>,
    /// Commits not pushed and commits behind; `None` when the branch
    /// follows nothing.
    pub ahead_behind: Option<(u32, u32)>,
    /// Paths that differ in the index.
    pub staged: u32,
    /// Paths that differ in the work tree.
    pub changed: u32,
    /// Untracked paths.
    pub untracked: u32,
    /// Unmerged paths.
    pub conflicts: u32,
    /// Stash entries.
    pub stashes: u32,
    /// The first changed paths (at most 200).
    pub paths: Vec<PathFact>,
    /// The newest commit.
    pub last_commit: Option<CommitFact>,
    /// What it is in the middle of.
    pub midway: crabitty_gitread::find::Midway,
    /// The time of the last fetch.
    pub last_fetch_ms: Option<u64>,
    /// `owner/name` when `origin` is on github.com.
    pub github: Option<String>,
    /// Whether it has a remote called `origin`, or the current branch
    /// follows a branch of a remote.
    pub has_remote: bool,
    /// The background fetch.
    pub fetch: FetchState,
}

impl RepoFacts {
    /// Whether anything differs (staged, changed, untracked, conflicts).
    pub fn has_changes(&self) -> bool {
        self.staged + self.changed + self.untracked + self.conflicts > 0
    }

    /// Whether commits are not pushed, or the branch follows nothing
    /// although the repository has a remote.
    pub fn not_pushed(&self) -> bool {
        match self.ahead_behind {
            Some((ahead, _)) => ahead > 0,
            None => self.has_remote && matches!(self.head, HeadFact::Branch(_)),
        }
    }
}

/// Where a run stands (as the agents plugin said).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    /// Running.
    Working,
    /// Running and waiting for the person.
    Waiting,
    /// Ended.
    Ended,
}

/// One agent run, as the agents plugin answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunFact {
    /// The agent's name (`claude`).
    pub agent: String,
    /// The name shown to people.
    pub title: String,
    /// The folder it was started in.
    pub cwd: PathBuf,
    /// Start, milliseconds since 1970.
    pub started_ms: u64,
    /// End; `None` while running.
    pub ended_ms: Option<u64>,
    /// False when the end was not seen.
    pub end_known: bool,
    /// Where it stands.
    pub state: RunState,
    /// The command line that resumes it, when there is one.
    pub resume: Option<Vec<String>>,
}

/// One command from the audit log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandFact {
    /// The command line (cut to 200 characters).
    pub command: String,
    /// Start, milliseconds since 1970.
    pub at_ms: u64,
    /// Exit code, when it ended.
    pub exit: Option<i32>,
}

/// Why "last used" has the value it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsedFrom {
    /// The newest commit.
    Commit,
    /// The newest agent run.
    Agent,
    /// The newest command.
    Command,
    /// The index was written.
    Index,
}

/// Sums over a row and everything below it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Repositories (worktrees are not counted).
    pub repositories: u32,
    /// Repositories or worktrees with changes.
    pub with_changes: u32,
    /// Repositories or worktrees with commits not pushed.
    pub not_pushed: u32,
    /// Repositories or worktrees behind what they follow.
    pub behind: u32,
    /// Agents working now.
    pub working: u32,
    /// Agents waiting for the person now.
    pub waiting: u32,
}

/// One row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// Its index.
    pub id: NodeId,
    /// The row above it; `None` for a location.
    pub parent: Option<NodeId>,
    /// What it is.
    pub kind: NodeKind,
    /// The name shown (a folded group shows `a/b`, with the separator the
    /// system writes).
    pub name: String,
    /// Its folder.
    pub path: PathBuf,
    /// The folder does not exist or cannot be read (locations only).
    pub missing: bool,
    /// The rows below it, in name order.
    pub children: Vec<NodeId>,
    /// The git facts (repositories and worktrees).
    pub repo: Option<RepoFacts>,
    /// For a worktree outside every location or whose main repository is
    /// not listed: the main repository's folder.
    pub worktree_of: Option<PathBuf>,
    /// Runs whose folder belongs to this row and to no row below it,
    /// newest first (at most 50). Empty when the agents plugin is off.
    pub runs: Vec<RunFact>,
    /// The newest command whose folder belongs to this row and to no row
    /// below it.
    pub last_command_ms: Option<u64>,
    /// The newest use of this row or anything below it.
    pub last_used_ms: Option<u64>,
    /// Which fact gave `last_used_ms`.
    pub last_used_from: Option<UsedFrom>,
    /// Sums for this row and everything below it.
    pub totals: Totals,
}

/// Whether another plugin's facts are there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceState {
    /// Not asked yet.
    Waiting,
    /// Answered.
    On,
    /// The plugin is switched off.
    Off,
    /// Asked and not answered: one plain sentence.
    NotReachable(String),
}

/// An agent the agents plugin knows, with the command line that starts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentStart {
    /// The name (`claude`).
    pub name: String,
    /// The name shown to people.
    pub title: String,
    /// Program first.
    pub argv: Vec<String>,
}

/// Everything the first page draws.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Counts up with every change.
    pub rev: u64,
    /// All rows; a row's `id` is its index.
    pub nodes: Vec<Node>,
    /// The locations, in the order of the setting.
    pub roots: Vec<NodeId>,
    /// Sums over everything.
    pub totals: Totals,
    /// The agents plugin.
    pub agents: SourceState,
    /// The agents it knows (empty unless `agents` is `On`).
    pub agent_starts: Vec<AgentStart>,
    /// The audit log.
    pub history: SourceState,
    /// When the folders were last read, milliseconds since 1970.
    pub read_at_ms: Option<u64>,
    /// Whether a read of the folders is running.
    pub reading: bool,
    /// Folders that could not be read (a count) and limits that were hit:
    /// plain sentences for the foot line.
    pub notes: Vec<String>,
    /// Whether git was found.
    pub git_found: bool,
}

/// What the detail side shows beyond the row itself; asked for per row and
/// filled in the background.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
    /// The row's folder.
    pub path: PathBuf,
    /// The newest commits (at most 5); `None` while being read.
    pub commits: Option<Vec<CommitFact>>,
    /// The newest commands (at most 5); `None` while being read or when
    /// the audit log is off.
    pub commands: Option<Vec<CommandFact>>,
    /// GitHub; `None` while being read.
    pub github: Option<GithubFacts>,
}

/// What `gh` answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GithubFacts {
    /// Not asked: the setting is off, `origin` is not on github.com, or
    /// `gh` was not found. One faint line saying which.
    Not(String),
    /// Answered.
    Read {
        /// Open pull requests, newest first (at most 20).
        pulls: Vec<PullFact>,
        /// The newest CI run of the current branch.
        run: Option<CiFact>,
    },
}

/// An open pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullFact {
    /// Its number.
    pub number: u64,
    /// Its title.
    pub title: String,
    /// The branch it comes from.
    pub branch: String,
    /// A draft.
    pub draft: bool,
}

/// How a CI run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CiState {
    /// Still running or queued.
    Running,
    /// Passed.
    Passed,
    /// Failed, cancelled or timed out.
    Failed,
    /// Anything else (skipped, neutral).
    Other,
}

/// The newest CI run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CiFact {
    /// The workflow's name.
    pub workflow: String,
    /// How it stands.
    pub state: CiState,
    /// When it was made, milliseconds since 1970.
    pub at_ms: u64,
}

/// The activity page for one row and everything below it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Activity {
    /// The row it is for; `None` for everything.
    pub scope: Option<PathBuf>,
    /// Whether everybody's commits are counted, not only the person's.
    pub everybody: bool,
    /// Commits per day, oldest first, 30 entries (the last is today).
    pub commits_per_day: Vec<u32>,
    /// Agent runs per week per agent title, oldest first, 12 entries each;
    /// empty when the agents plugin is off.
    pub runs_per_week: Vec<(String, Vec<u32>)>,
    /// The repositories used most in the last 30 days: path, commits,
    /// runs, commands (at most 10).
    pub most_used: Vec<(PathBuf, u32, u32, u32)>,
    /// Repositories with changes whose last use is older than 14 days,
    /// oldest first: path, last use (at most 50).
    pub left_with_changes: Vec<(PathBuf, u64)>,
    /// False while it is being read.
    pub complete: bool,
}

/// A snapshot as the screen holds it.
pub type Shared = Arc<Snapshot>;
