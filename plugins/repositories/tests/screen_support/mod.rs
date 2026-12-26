//! What the screen's tests share: snapshots made by hand, a reading side
//! and an outside that record what they are asked, the loop on a terminal
//! that is our own engine (on every system, no real terminal), and the
//! real program with private folders in a pseudoterminal or pseudoconsole.
#![allow(dead_code)]

pub mod program;

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_core::shown_time::ShownZone;
use crabitty_gitread::find::Midway;
use crabitty_plugin_repositories::model::*;
use crabitty_plugin_repositories::product::{InSession, Product};
use crabitty_plugin_repositories::screen::app::Start;
use crabitty_plugin_repositories::screen::open::{Command, Openers, Vars};
use crabitty_plugin_repositories::screen::outside::{Failed, Outside};
use crabitty_plugin_repositories::screen::run::{Outcome, Parts, run_on};
use crabitty_plugin_repositories::screen::source::Source;
use crabitty_plugin_repositories::settings::{EditError, OpenIn, Settings};
use crabitty_plugin_repositories::store::Wake;
use crabitty_tui::app::run::Io;
use crabitty_tui::app::term::{ResizeHook, Restorer};
use crabitty_tui::probe::ProbeContext;
use crabitty_vt_core::{Color, Config, Size, Terminal};

/// How long a wait lasts before the test fails.
pub const WAIT: Duration = Duration::from_secs(30);

/// The tests' "now": 2026-12-26 12:00 UTC.
pub const NOW: u64 = 1_798_286_400_000;
pub const MINUTE: u64 = 60_000;
pub const HOUR: u64 = 60 * MINUTE;
pub const DAY: u64 = 24 * HOUR;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A folder of this test's own, removed at the end.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rs-{}-{n}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch folder");
        // macOS: the temporary folder is reached through a link.
        #[cfg(unix)]
        let dir = dir.canonicalize().expect("scratch path");
        Self(dir)
    }

    pub fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// --------------------------------------------------------------- snapshots

/// Facts of a repository on `main` with nothing to do.
pub fn facts() -> RepoFacts {
    RepoFacts {
        read: ReadState::Fresh(NOW - MINUTE),
        head: HeadFact::Branch("main".into()),
        follows: Some("origin/main".into()),
        ahead_behind: Some((0, 0)),
        staged: 0,
        changed: 0,
        untracked: 0,
        conflicts: 0,
        stashes: 0,
        paths: Vec::new(),
        last_commit: None,
        midway: Midway::default(),
        last_fetch_ms: Some(NOW - 2 * HOUR),
        github: None,
        has_remote: true,
        fetch: FetchState::Off,
    }
}

/// Builds a snapshot node by node.
pub struct Tree(pub Snapshot);

impl Tree {
    pub fn new() -> Self {
        Self(Snapshot {
            rev: 1,
            nodes: Vec::new(),
            roots: Vec::new(),
            totals: Totals::default(),
            agents: SourceState::On,
            agent_starts: Vec::new(),
            history: SourceState::On,
            read_at_ms: Some(NOW - MINUTE),
            reading: false,
            notes: Vec::new(),
            git_found: true,
        })
    }

    /// Adds a node; its name is the last part of its path.
    pub fn add(&mut self, parent: Option<NodeId>, kind: NodeKind, path: &Path) -> NodeId {
        let id = self.0.nodes.len() as NodeId;
        self.0.nodes.push(Node {
            id,
            parent,
            kind,
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path: path.to_owned(),
            children: Vec::new(),
            repo: matches!(kind, NodeKind::Repository | NodeKind::Worktree).then(facts),
            worktree_of: None,
            missing: false,
            runs: Vec::new(),
            last_command_ms: None,
            last_used_ms: None,
            last_used_from: None,
            totals: Totals::default(),
        });
        match parent {
            Some(p) => self.0.nodes[p as usize].children.push(id),
            None => self.0.roots.push(id),
        }
        id
    }

    pub fn node(&mut self, id: NodeId) -> &mut Node {
        &mut self.0.nodes[id as usize]
    }

    pub fn repo(&mut self, id: NodeId) -> &mut RepoFacts {
        self.node(id).repo.as_mut().expect("a repository")
    }

    /// Fills the sums and the last use of everything above.
    pub fn done(mut self) -> Shared {
        let mut all = Totals::default();
        for r in self.0.roots.clone() {
            let t = self.sum(r);
            add(&mut all, &t);
        }
        self.0.totals = all;
        Arc::new(self.0)
    }

    fn sum(&mut self, id: NodeId) -> Totals {
        let n = self.0.nodes[id as usize].clone();
        let mut t = Totals {
            repositories: u32::from(n.kind == NodeKind::Repository),
            ..Totals::default()
        };
        if let Some(r) = &n.repo {
            t.with_changes = u32::from(r.has_changes());
            t.not_pushed = u32::from(r.not_pushed());
            t.behind = u32::from(r.ahead_behind.is_some_and(|(_, b)| b > 0));
        }
        for r in &n.runs {
            t.working += u32::from(r.state == RunState::Working);
            t.waiting += u32::from(r.state == RunState::Waiting);
        }
        let mut used = n.last_used_ms;
        for c in n.children {
            let below = self.sum(c);
            add(&mut t, &below);
            used = used.max(self.0.nodes[c as usize].last_used_ms);
        }
        let n = &mut self.0.nodes[id as usize];
        n.totals = t;
        n.last_used_ms = used;
        t
    }
}

fn add(t: &mut Totals, x: &Totals) {
    t.repositories += x.repositories;
    t.with_changes += x.with_changes;
    t.not_pushed += x.not_pushed;
    t.behind += x.behind;
    t.working += x.working;
    t.waiting += x.waiting;
}

pub fn run(agent: &str, title: &str, cwd: &Path, started: u64, state: RunState) -> RunFact {
    RunFact {
        agent: agent.into(),
        title: title.into(),
        cwd: cwd.to_owned(),
        started_ms: started,
        ended_ms: (state == RunState::Ended).then_some(started + 20 * MINUTE),
        end_known: true,
        state,
        resume: None,
    }
}

/// The tree most tests use, under `root`:
///
/// ```text
/// root                 (location)
///   shell              (group, an agent works in it)
///     term             changed 3, staged 1, not pushed 2, used 4 minutes ago
///       lane           (worktree) untracked 1
///     phone            behind 3, used 5 days ago
///   notes              conflicts 1, used 40 days ago
///   tools              nothing to do, used 3 hours ago
/// ```
pub fn usual(root: &Path) -> Tree {
    let mut t = Tree::new();
    let top = t.add(None, NodeKind::Location, root);
    let shell = t.add(Some(top), NodeKind::Group, &root.join("shell"));
    let term = t.add(
        Some(shell),
        NodeKind::Repository,
        &root.join("shell").join("term"),
    );
    let lane = t.add(
        Some(term),
        NodeKind::Worktree,
        &root.join("shell").join("lane"),
    );
    let phone = t.add(
        Some(shell),
        NodeKind::Repository,
        &root.join("shell").join("phone"),
    );
    let notes = t.add(Some(top), NodeKind::Repository, &root.join("notes"));
    let tools = t.add(Some(top), NodeKind::Repository, &root.join("tools"));
    let r = t.repo(term);
    r.changed = 3;
    r.staged = 1;
    r.ahead_behind = Some((2, 0));
    r.last_commit = Some(CommitFact {
        short: "0123456789ab".into(),
        at_ms: NOW - 3 * HOUR,
        author: "A Person".into(),
        subject: "Close the door behind the last one".into(),
    });
    t.repo(lane).untracked = 1;
    t.repo(lane).head = HeadFact::Branch("work/lane".into());
    t.repo(phone).ahead_behind = Some((0, 3));
    t.repo(notes).conflicts = 1;
    t.node(term).last_used_ms = Some(NOW - 4 * MINUTE);
    t.node(term).last_used_from = Some(UsedFrom::Agent);
    t.node(lane).last_used_ms = Some(NOW - 2 * HOUR);
    t.node(phone).last_used_ms = Some(NOW - 5 * DAY);
    t.node(notes).last_used_ms = Some(NOW - 40 * DAY);
    t.node(tools).last_used_ms = Some(NOW - 3 * HOUR);
    let at = root.join("shell");
    t.node(shell).runs = vec![run(
        "claude",
        "Claude Code",
        &at,
        NOW - HOUR,
        RunState::Working,
    )];
    let mut old = run(
        "codex",
        "Codex",
        &root.join("tools"),
        NOW - 3 * HOUR,
        RunState::Ended,
    );
    old.resume = Some(vec![own_program(), "resume".into(), "--last".into()]);
    t.node(tools).runs = vec![old];
    t.0.agent_starts = vec![
        AgentStart {
            name: "claude".into(),
            title: "Claude Code".into(),
            argv: vec![own_program()],
        },
        AgentStart {
            name: "codex".into(),
            title: "Codex".into(),
            argv: vec!["no-such-agent-here".into()],
        },
    ];
    t
}

/// A program that is surely there: this test.
pub fn own_program() -> String {
    std::env::current_exe()
        .expect("test executable")
        .to_string_lossy()
        .into_owned()
}

pub fn settings(folders: &[&Path]) -> Settings {
    Settings {
        folders: folders.iter().map(|p| (*p).to_owned()).collect(),
        depth: 4,
        skip: Vec::new(),
        editor: vec![own_program(), "--edit".into()],
        open_with: Vec::new(),
        open_in: OpenIn::Tab,
        fetch: false,
        fetch_minutes: 15,
        github: true,
        agents_on: true,
        history_on: true,
    }
}

// ------------------------------------------------------------ the doubles

/// What the reading side was asked, and what it answers.
#[derive(Default)]
pub struct Asked {
    pub snapshot: Option<Shared>,
    pub details: Option<Arc<Details>>,
    pub activity: Option<Arc<Activity>>,
    pub settings: Option<Settings>,
    pub visible: Vec<PathBuf>,
    pub focused: Option<bool>,
    pub read_again: u32,
    pub not_plain: Vec<(PathBuf, bool)>,
    pub want_details: Vec<PathBuf>,
    pub want_activity: Vec<(Option<PathBuf>, bool)>,
}

struct FakeSource(Arc<Mutex<Asked>>);

impl Source for FakeSource {
    fn snapshot(&self) -> Shared {
        lock(&self.0).snapshot.clone().expect("a snapshot")
    }
    fn set_settings(&self, s: Settings) {
        lock(&self.0).settings = Some(s);
    }
    fn set_visible(&self, folders: &[PathBuf]) {
        lock(&self.0).visible = folders.to_vec();
    }
    fn set_focused(&self, focused: bool) {
        lock(&self.0).focused = Some(focused);
    }
    fn read_all_again(&self) {
        lock(&self.0).read_again += 1;
    }
    fn read_not_plain(&self, folder: &Path, always: bool) {
        lock(&self.0).not_plain.push((folder.to_owned(), always));
    }
    fn want_details(&self, folder: &Path) {
        lock(&self.0).want_details.push(folder.to_owned());
    }
    fn details(&self) -> Option<Arc<Details>> {
        lock(&self.0).details.clone()
    }
    fn want_activity(&self, scope: Option<&Path>, everybody: bool) {
        lock(&self.0)
            .want_activity
            .push((scope.map(Path::to_owned), everybody));
    }
    fn activity(&self) -> Option<Arc<Activity>> {
        lock(&self.0).activity.clone()
    }
}

/// The outside: keeps the settings, records commands.
pub struct FakeOutside {
    pub settings: Mutex<Settings>,
    pub commands: Mutex<Vec<Command>>,
    /// What the next commands answer.
    pub answer: Mutex<Result<(), String>>,
    /// What an edit of the locations answers.
    pub edit: Mutex<Result<(), EditError>>,
    /// Whether git knows the person's address.
    pub address: Mutex<bool>,
    /// Programs that are gone.
    pub gone: Mutex<Vec<PathBuf>>,
    /// What looking for the product's programs again finds.
    pub product: Mutex<Product>,
    /// How often that was done.
    pub looked: AtomicU64,
}

impl Outside for FakeOutside {
    fn run(&self, command: &Command) -> Result<(), Failed> {
        if lock(&self.gone).contains(&command.program) {
            return Err(Failed::NotThere);
        }
        lock(&self.commands).push(command.clone());
        lock(&self.answer).clone().map_err(Failed::Said)
    }
    fn product(&self) -> Product {
        self.looked.fetch_add(1, Ordering::Relaxed);
        lock(&self.product).clone()
    }
    fn add_folder(&self, folder: &Path) -> Result<(), EditError> {
        lock(&self.edit).clone()?;
        lock(&self.settings).folders.push(folder.to_owned());
        Ok(())
    }
    fn remove_folder(&self, folder: &Path) -> Result<(), EditError> {
        lock(&self.edit).clone()?;
        lock(&self.settings).folders.retain(|f| f != folder);
        Ok(())
    }
    fn settings(&self) -> (Settings, Vec<String>) {
        (lock(&self.settings).clone(), Vec::new())
    }
    fn knows_address(&self, _: &[PathBuf]) -> bool {
        *lock(&self.address)
    }
}

/// How things open in a test: in a session, unless changed.
pub fn openers() -> Openers {
    Openers {
        product: Product {
            session: Some("/product/session".into()),
            launcher: Some("/product/launcher".into()),
        },
        session: Some(InSession { pane: "7".into() }),
        vars: Vars::default(),
        guardian: true,
    }
}

// ---------------------------------------------------------------- the loop

/// How the loop starts.
pub struct Setup {
    pub settings: Settings,
    pub snapshot: Shared,
    pub openers: Openers,
    pub start: Start,
    pub state_file: Option<PathBuf>,
    pub size: (u16, u16),
    pub terminal: ProbeContext,
}

impl Setup {
    pub fn new(settings: Settings, snapshot: Shared) -> Self {
        Self {
            settings,
            snapshot,
            openers: openers(),
            start: Start::default(),
            state_file: None,
            size: (140, 40),
            terminal: ProbeContext::default(),
        }
    }

    pub fn size(mut self, cols: u16, rows: u16) -> Self {
        self.size = (cols, rows);
        self
    }

    pub fn start(self) -> Screen {
        Screen::start(self)
    }
}

struct Keys {
    from: Receiver<Vec<u8>>,
    left: Vec<u8>,
    taken: Arc<AtomicU64>,
}

impl Read for Keys {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left.is_empty() {
            match self.from.recv() {
                Ok(b) => self.left = b,
                Err(_) => return Ok(0),
            }
        }
        let n = self.left.len().min(buf.len());
        buf[..n].copy_from_slice(&self.left[..n]);
        self.left.drain(..n);
        self.taken.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

struct Shown {
    engine: Arc<Mutex<Terminal>>,
    raw: Arc<Mutex<Vec<u8>>>,
}

impl Write for Shown {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        lock(&self.raw).extend_from_slice(b);
        lock(&self.engine).advance(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The loop running on a terminal that is our own engine.
pub struct Screen {
    pub engine: Arc<Mutex<Terminal>>,
    /// Every byte written to the terminal.
    pub raw: Arc<Mutex<Vec<u8>>>,
    pub asked: Arc<Mutex<Asked>>,
    pub outside: Arc<FakeOutside>,
    /// How many bytes the screen read from the terminal.
    pub taken: Arc<AtomicU64>,
    keys: Option<Sender<Vec<u8>>>,
    size: Arc<Mutex<(u16, u16)>>,
    resized: Arc<Mutex<Option<ResizeHook>>>,
    wake: Arc<Mutex<Option<Wake>>>,
    thread: Option<JoinHandle<Outcome>>,
}

impl Screen {
    fn start(s: Setup) -> Self {
        let engine = Arc::new(Mutex::new(Terminal::new(Config {
            size: Size::new(s.size.0, s.size.1),
            ..Config::default()
        })));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let asked = Arc::new(Mutex::new(Asked {
            snapshot: Some(s.snapshot),
            ..Asked::default()
        }));
        let outside = Arc::new(FakeOutside {
            settings: Mutex::new(s.settings.clone()),
            commands: Mutex::new(Vec::new()),
            answer: Mutex::new(Ok(())),
            edit: Mutex::new(Ok(())),
            address: Mutex::new(true),
            gone: Mutex::default(),
            product: Mutex::new(Product {
                session: None,
                launcher: None,
            }),
            looked: AtomicU64::new(0),
        });
        let (keys, from) = channel();
        // The answer that ends the probe: a terminal that names nothing it
        // can do, so the screen runs with 16 colours and no extras.
        keys.send(b"\x1b[?62c".to_vec())
            .expect("the probe's answer");
        let taken = Arc::new(AtomicU64::new(0));
        let size = Arc::new(Mutex::new(s.size));
        let resized: Arc<Mutex<Option<ResizeHook>>> = Arc::default();
        let wake: Arc<Mutex<Option<Wake>>> = Arc::default();
        let restorer = Restorer::new(
            Box::new(Shown {
                engine: engine.clone(),
                raw: raw.clone(),
            }),
            None,
        );
        let io = Io {
            restorer,
            size: Box::new({
                let size = size.clone();
                move || Some(*lock(&size))
            }),
            on_resize: Box::new({
                let resized = resized.clone();
                move |hook| *lock(&resized) = Some(hook)
            }),
            input: Box::new(Keys {
                from,
                left: Vec::new(),
                taken: taken.clone(),
            }),
        };
        let thread = {
            let (asked, outside, wake) = (asked.clone(), outside.clone(), wake.clone());
            let (settings, openers, start) = (s.settings, s.openers, s.start);
            let (state_file, terminal) = (s.state_file, s.terminal);
            std::thread::spawn(move || {
                run_on(
                    io,
                    Parts {
                        source: Box::new(move |_, w| {
                            *lock(&wake) = Some(w);
                            Box::new(FakeSource(asked))
                        }),
                        outside,
                        watch: Box::new(|_| None),
                        openers,
                        settings,
                        notes: Vec::new(),
                        state_file,
                        start,
                        zone: ShownZone::unread(),
                        clock: Box::new(|| NOW),
                        terminal,
                    },
                )
            })
        };
        Self {
            engine,
            raw,
            asked,
            outside,
            taken,
            keys: Some(keys),
            size,
            resized,
            wake,
            thread: Some(thread),
        }
    }

    /// Bytes as the terminal sends them.
    pub fn send(&self, bytes: &[u8]) {
        let _ = self.keys.as_ref().expect("open").send(bytes.to_vec());
    }

    pub fn typed(&self, s: &str) {
        self.send(s.as_bytes());
    }

    /// Presses the left button at a column and row (from 0).
    pub fn press(&self, col: u16, row: u16) {
        self.send(format!("\x1b[<0;{};{}M", col + 1, row + 1).as_bytes());
        self.send(format!("\x1b[<0;{};{}m", col + 1, row + 1).as_bytes());
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        lock(&self.engine).resize(Size::new(cols, rows));
        *lock(&self.size) = (cols, rows);
        if let Some(f) = lock(&self.resized).as_ref() {
            f();
        }
    }

    /// Changes what the reading side holds and wakes the screen.
    pub fn change(&self, f: impl FnOnce(&mut Asked)) {
        f(&mut lock(&self.asked));
        let end = Instant::now() + WAIT;
        loop {
            if let Some(w) = lock(&self.wake).as_ref() {
                w();
                return;
            }
            assert!(Instant::now() < end, "the reading side was never started");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn rows(&self) -> Vec<String> {
        rows(&lock(&self.engine))
    }

    /// Waits until the rows are as `f` wants them; returns them.
    pub fn wait(&self, what: &str, f: impl Fn(&[String]) -> bool) -> Vec<String> {
        let end = Instant::now() + WAIT;
        loop {
            let now = self.rows();
            if f(&now) {
                return now;
            }
            let ended = self.thread.as_ref().is_none_or(JoinHandle::is_finished);
            assert!(
                Instant::now() < end && !ended,
                "waiting for {what} (ended: {ended}); the screen shows:\n{}",
                now.join("\n")
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn shows(&self, text: &str) -> Vec<String> {
        self.wait(text, |r| r.iter().any(|l| l.contains(text)))
    }

    pub fn hides(&self, text: &str) -> Vec<String> {
        self.wait(&format!("no {text}"), |r| {
            !r.iter().any(|l| l.contains(text))
        })
    }

    /// Waits until the selected row (drawn inverse) holds `text`.
    pub fn selected(&self, text: &str) {
        let end = Instant::now() + WAIT;
        loop {
            let row = selected(&lock(&self.engine));
            if row.as_deref().is_some_and(|r| r.contains(text)) {
                return;
            }
            assert!(
                Instant::now() < end,
                "waiting for {text} to be selected; selected is {row:?} on:\n{}",
                self.rows().join("\n")
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits until something recorded is as `f` wants it.
    pub fn until<T>(&self, what: &str, f: impl Fn(&Self) -> Option<T>) -> T {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(t) = f(self) {
                return t;
            }
            assert!(
                Instant::now() < end,
                "waiting for {what}; the screen shows:\n{}",
                self.rows().join("\n")
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The command that was run last, once there are `n`.
    pub fn command(&self, n: usize) -> Command {
        self.until("a command", |s| {
            let c = lock(&s.outside.commands);
            (c.len() >= n).then(|| c[n - 1].clone())
        })
    }

    /// Waits for the end.
    pub fn end(mut self) -> Outcome {
        let t = self.thread.take().expect("running");
        let end = Instant::now() + WAIT;
        while !t.is_finished() {
            assert!(
                Instant::now() < end,
                "the screen did not end; it shows:\n{}",
                self.rows().join("\n")
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        t.join().expect("the screen's thread")
    }
}

/// The visible text of an engine.
pub fn rows(t: &Terminal) -> Vec<String> {
    let g = t.grid();
    (0..t.size().rows)
        .map(|r| {
            g.active_row(r)
                .map(|row| row.text().trim_end().to_owned())
                .unwrap_or_default()
        })
        .collect()
}

/// The text of the first row with inverse cells: those cells.
pub fn selected(t: &Terminal) -> Option<String> {
    let g = t.grid();
    let size = t.size();
    (0..size.rows).find_map(|r| {
        let row = g.active_row(r)?;
        let text: String = (0..size.cols)
            .filter_map(|c| row.cell(c))
            .filter(|c| c.style().attributes.inverse)
            .map(|c| {
                if c.cell().is_empty() {
                    " ".to_owned()
                } else {
                    c.text()
                }
            })
            .collect();
        (!text.is_empty()).then_some(text)
    })
}

/// Checks the colour rule on every cell: the default colours, or 1 to 6 as
/// text; never another index, never direct colours, never a background.
pub fn only_theme_colours(t: &Terminal) {
    let g = t.grid();
    let size = t.size();
    for r in 0..size.rows {
        let Some(row) = g.active_row(r) else { continue };
        for c in 0..size.cols {
            let Some(cell) = row.cell(c) else { continue };
            let s = cell.style();
            let ok = matches!(s.fg, Color::Default | Color::Palette(1..=6));
            assert!(
                ok && s.bg == Color::Default,
                "cell ({c},{r}) {:?}: {:?} on {:?}",
                cell.text(),
                s.fg,
                s.bg
            );
        }
    }
}
