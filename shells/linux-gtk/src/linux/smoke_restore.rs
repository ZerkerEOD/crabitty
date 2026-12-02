//! Windows that come back at the next start, and a desktop that puts them
//! back where they were: the `restore` and `placement` scenarios.
//!
//! The parent test runs the child several times against one scratch
//! folder, so one run's record is what the next run finds. Both scenarios
//! go through the product's own start (the configuration in the private
//! config folder, the decision about the records before any program is
//! started), not the fixed start of the other scenarios: a process with a
//! `--config` file or a command records nothing.
//!
//! `SMOKE_STEP` names what this run does:
//!
//! - `seed`: builds the windows (a split, a second window with two tabs,
//!   a program in one pane), waits for the record and ends as a crash
//!   does, with no chance to tidy up;
//! - `check`: waits for the windows to come back by themselves and
//!   reports them: tabs, splits, folders, every process below this one;
//! - `ask`: waits for the question, reports that nothing came back yet
//!   and answers with `SMOKE_ANSWER` (`restore`, `later`, `never`);
//! - `off`: reports that nothing came back and no record of an earlier
//!   run is left.
//! - `kept-seed` (with `restore.persist_scrollback` on): prints a line in
//!   the one pane, waits until the pane's kept text was saved after it and
//!   ends as a crash does;
//! - `kept-check`: waits for the window to come back and reports where the
//!   line, the dim line and the prompt are, and the files of the seed's
//!   kept text that are left (`SMOKE_SEEDED` names the seed's record).
//!
//! A run ends by closing its windows one by one, which keeps no record,
//! or with `SMOKE_LEAVE=quit` by quitting, which keeps its windows in a
//! record with the mark of a quit.
//!
//! `placement` adds a desktop that takes requests: a pretend Hyprland on
//! two sockets inside the test's own runtime folder ([`Desk`]). It keeps
//! a small world (address, workspace, floating, position, size), obeys
//! the dispatch calls it is sent and announces a window of ours when it
//! is mapped. It also takes the window rules the adapter sets before a
//! window shows (a named rule that matches a first title exactly and
//! names a workspace) and their switching off, and opens a window whose
//! title at its mapping meets an enabled rule on that rule's workspace.
//! `SMOKE_HYPR` picks its manner: `ok`, `stuck` (answers `ok`
//! to one move and does not move), `old` (a version before the calls
//! exist) or `silent` (never announces or lists a window).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crabitty_brand::APP_ID;
use crabitty_config::ActionRef;
use crabitty_core::layout::{Axis, Node, PaneId};
use crabitty_core::window_registry::{Desktop, Document, WindowKind, WindowRecord, decode, store};
use crabitty_core::window_restore::{
    OFFER_DISCARD, OFFER_LATER, OFFER_NEVER, OFFER_NEVER_CRASH, OFFER_NEVER_QUIT, OFFER_RESTORE,
};
use crabitty_core::{CloseChoice, LaunchOptions};
use gtk4::prelude::*;

use super::super::app::App;
use super::super::window::Shell;
use super::super::{bridge, placement, restore, waker};
use super::daily::labels;
use super::{Lines, Plan, patient, say, wait};

/// The pretend desktop of this process, or why there is none. Made before
/// the toolkit starts, as a desktop is there before its programs.
static DESK: OnceLock<Result<Arc<Desk>, String>> = OnceLock::new();

/// The start of the two scenarios: the product's own, from the files in
/// the private folders. `None` for every other scenario.
pub(crate) fn start(
    plan: &Plan,
    waker: &Arc<waker::GlibWaker>,
) -> Option<(LaunchOptions, bridge::Prepared, restore::Start)> {
    if !matches!(plan.scenario.as_str(), "restore" | "placement") {
        return None;
    }
    if plan.scenario == "placement" {
        let _ = DESK.set(Desk::install());
    }
    let options = LaunchOptions::default();
    let startup = crabitty_core::Startup::load(&options);
    let restore = restore::Start::decide(&options, &startup.config);
    let prepared = if restore.first.is_some() {
        bridge::prepare_blank(startup, waker.clone())
    } else {
        bridge::prepare_from(startup, &options, &[], waker.clone())
    };
    Some((options, prepared, restore))
}

// ------------------------------------------------------------ the folders

/// The folders a run names things by.
struct Places {
    /// The folders the panes are sent to (`SMOKE_WORK`).
    work: PathBuf,
    home: PathBuf,
    /// Where the records are.
    registry: PathBuf,
}

impl Places {
    fn from_env() -> Self {
        let real = |key: &str| {
            let p = PathBuf::from(std::env::var_os(key).unwrap_or_default());
            std::fs::canonicalize(&p).unwrap_or(p)
        };
        let registry = crabitty_config::dirs::AppDirs::from_env()
            .map(|d| d.state.join(store::FOLDER))
            .unwrap_or_default();
        Self {
            work: real("SMOKE_WORK"),
            home: real("HOME"),
            registry,
        }
    }

    /// A folder as the reports name it: `a` for a work folder, `~` for
    /// the home folder.
    fn name(&self, folder: &Path) -> String {
        if folder == self.home {
            "~".to_owned()
        } else if let Ok(rest) = folder.strip_prefix(&self.work) {
            rest.display().to_string()
        } else {
            folder.display().to_string()
        }
    }
}

// ------------------------------------------------------------ the windows

fn perform(shell: &Rc<Shell>, action: &str) -> String {
    let a = ActionRef::parse(action).expect("valid action");
    shell
        .with_term(|t, h| match t.perform(h, &a) {
            Ok(()) => "ok".to_owned(),
            Err(e) => e.to_string(),
        })
        .unwrap_or_else(|| "no window".into())
}

/// The panes of a window, tab by tab, first to second.
fn pane_ids(shell: &Rc<Shell>) -> Vec<PaneId> {
    shell
        .with_term(|t, _| {
            t.tabs()
                .into_iter()
                .flat_map(|tab| t.tab_panes(tab))
                .collect()
        })
        .unwrap_or_default()
}

fn pane_pid(shell: &Rc<Shell>, id: PaneId) -> Option<u32> {
    shell
        .with_term(|t, _| t.pane_by_id(id).and_then(|p| p.process_id()))
        .flatten()
}

fn pane_folder(shell: &Rc<Shell>, id: PaneId) -> Option<PathBuf> {
    shell
        .with_term(|t, _| t.pane_by_id(id).and_then(|p| p.process_cwd()))
        .flatten()
}

/// The visible rows of one pane, trailing spaces removed.
fn pane_rows(shell: &Rc<Shell>, id: PaneId) -> Vec<String> {
    shell
        .with_term(|t, _| {
            let Some(pane) = t.pane_by_id(id) else {
                return Vec::new();
            };
            let p = pane.lock();
            let rows = p.size().rows;
            (0..rows)
                .map(|r| {
                    p.grid()
                        .active_row(r)
                        .map(|x| x.text().trim_end().to_owned())
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Whatever the shell's prompt is, it ends in `$` (or `#` for root).
fn at_prompt(shell: &Rc<Shell>, id: PaneId) -> bool {
    pane_rows(shell, id)
        .iter()
        .any(|r| r.ends_with('$') || r.ends_with('#'))
}

fn all_at_prompt(app: &App) -> bool {
    app.shells()
        .iter()
        .all(|s| pane_ids(s).into_iter().all(|id| at_prompt(s, id)))
}

fn type_line(shell: &Rc<Shell>, id: PaneId, line: &str) {
    shell.with_term(|t, _| {
        if let Some(p) = t.pane_by_id(id) {
            p.write(format!("{line}\n").into_bytes());
        }
    });
}

/// A split tree with each pane named by `name`: `a|b` for panes side by
/// side, `a-b` for one above the other.
fn tree_text(node: &Node, name: &dyn Fn(PaneId) -> String) -> String {
    match node {
        Node::Leaf(id) => name(*id),
        Node::Split {
            axis,
            first,
            second,
            ..
        } => {
            let sign = match axis {
                Axis::Horizontal => '|',
                Axis::Vertical => '-',
            };
            format!(
                "{}{sign}{}",
                tree_text(first, name),
                tree_text(second, name)
            )
        }
    }
}

/// A window as the reports name it: its tabs joined by ` / `, each tab
/// its split tree with every pane named by the folder its program is in.
fn window_text(shell: &Rc<Shell>, places: &Places) -> String {
    shell
        .with_term(|t, _| {
            let name = |id: PaneId| {
                t.pane_by_id(id)
                    .and_then(|p| p.process_cwd())
                    .map_or_else(|| "?".to_owned(), |f| places.name(&f))
            };
            t.tabs()
                .into_iter()
                .map(|tab| {
                    t.tab_tree(tab)
                        .map(|tree| tree_text(tree.root(), &name))
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .unwrap_or_else(|| "?".to_owned())
}

fn tab_count(shell: &Rc<Shell>) -> usize {
    shell.with_term(|t, _| t.tabs().len()).unwrap_or(0)
}

/// One `window` line per window, with what the toolkit says about its
/// state.
fn say_windows(app: &App, places: &Places, lines: &Lines) {
    for s in app.shells() {
        say(
            lines,
            "window",
            format!(
                "maximized={} tabs={} panes={} desc={}",
                s.window.is_maximized(),
                tab_count(&s),
                pane_ids(&s).len(),
                window_text(&s, places)
            ),
        );
    }
}

/// How many windows, tabs and panes there are.
fn counts(app: &App) -> String {
    let shells = app.shells();
    format!(
        "windows={} tabs={} panes={}",
        shells.len(),
        shells.iter().map(tab_count).sum::<usize>(),
        shells.iter().map(|s| pane_ids(s).len()).sum::<usize>()
    )
}

/// One `banner` line per window: the sentence over its terminal, or
/// `none`. The summary of a restore is such a sentence and stays until
/// the user sends it away.
fn say_banners(app: &App, places: &Places, lines: &Lines) {
    for s in app.shells() {
        let text = s
            .with_term(|t, _| t.banner().map(str::to_owned))
            .flatten()
            .unwrap_or_else(|| "none".to_owned());
        say(
            lines,
            "banner",
            format!("[{}] {text}", window_text(&s, places)),
        );
    }
}

/// One `pane_note` line per pane that was told its folder is gone: the
/// rows of the pane, joined.
fn say_pane_notes(app: &App, places: &Places, lines: &Lines) {
    for s in app.shells() {
        for id in pane_ids(&s) {
            let rows = pane_rows(&s, id);
            let all: String = rows.concat();
            let bare: String = all.chars().filter(|c| !c.is_whitespace()).collect();
            if bare.contains("nolongerexists") {
                let folder =
                    pane_folder(&s, id).map_or_else(|| "?".to_owned(), |f| places.name(&f));
                let shown: Vec<&str> = rows
                    .iter()
                    .map(String::as_str)
                    .filter(|r| !r.is_empty())
                    .take(6)
                    .collect();
                say(
                    lines,
                    "pane_note",
                    format!("[{folder}] {}", shown.join(" ")),
                );
            }
        }
    }
}

/// Closes every window as a person closing them one by one does.
fn quit(app: &App) {
    for s in app.shells() {
        s.with_term(|t, host| {
            for id in t.pane_ids() {
                if let Some(p) = t.pane_by_id(id) {
                    p.terminate();
                }
            }
            host.close(None);
        });
    }
}

// ------------------------------------------------------------ the records

/// A record file: its name without the ending, and what it holds when it
/// can be read.
struct OnDisk {
    name: String,
    doc: Option<Document>,
}

fn on_disk(places: &Places) -> Vec<OnDisk> {
    let Ok(dir) = std::fs::read_dir(&places.registry) else {
        return Vec::new();
    };
    let mut out: Vec<OnDisk> = dir
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let name = file.strip_suffix(".reg")?.to_owned();
            let doc = std::fs::read(e.path()).ok().and_then(|b| decode(&b).ok());
            Some(OnDisk { name, doc })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The name of this process's record file, once it has one.
fn own_name(app: &App) -> Option<String> {
    let instance = app.instance.borrow();
    let id = instance.process_state().window_registry().instance_id()?;
    Some(id.to_hex())
}

fn recording(app: &App) -> bool {
    app.instance
        .borrow()
        .process_state()
        .window_registry()
        .is_on()
}

/// This process's record as the disk has it.
fn own_record(app: &App, places: &Places) -> Option<Document> {
    let own = own_name(app)?;
    on_disk(places)
        .into_iter()
        .find(|f| f.name == own)
        .and_then(|f| f.doc)
}

/// The records of other processes: how many, and their attempts added up.
fn others(app: &App, places: &Places) -> (usize, u32) {
    let own = own_name(app);
    let files: Vec<OnDisk> = on_disk(places)
        .into_iter()
        .filter(|f| Some(&f.name) != own.as_ref())
        .collect();
    let attempts = files
        .iter()
        .filter_map(|f| f.doc.as_ref())
        .map(|d| d.attempts)
        .sum();
    (files.len(), attempts)
}

/// A recorded window as the reports name it: its tabs joined by ` / `,
/// the panes of a tab by `,` (a record's tree is read here for its panes
/// only), each pane named by its recorded folder.
fn record_text(w: &WindowRecord, places: &Places) -> String {
    match &w.kind {
        WindowKind::Plain { layout, panes, .. } => layout
            .tabs
            .iter()
            .map(|tab| {
                tab.root
                    .panes()
                    .iter()
                    .map(|id| {
                        panes
                            .iter()
                            .find(|p| p.pane == id.0)
                            .and_then(|p| p.folder.as_deref())
                            .map_or_else(|| "?".to_owned(), |f| places.name(Path::new(f)))
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join(" / "),
        _ => "not a plain window".to_owned(),
    }
}

fn record_texts(doc: &Document, places: &Places) -> Vec<String> {
    let mut out: Vec<String> = doc.windows.iter().map(|w| record_text(w, places)).collect();
    out.sort();
    out
}

/// One `record` line per recorded window of every record file.
fn say_records(app: &App, places: &Places, lines: &Lines) {
    let own = own_name(app);
    let files = on_disk(places);
    say(lines, "reg_files", files.len());
    for f in files {
        let mine = Some(&f.name) == own.as_ref();
        let Some(doc) = f.doc else {
            say(lines, "record", format!("own={mine} unreadable"));
            continue;
        };
        if doc.windows.is_empty() {
            say(
                lines,
                "record",
                format!("own={mine} attempts={} no window", doc.attempts),
            );
        }
        for w in &doc.windows {
            let workspace = w.workspace.as_ref().map_or_else(
                || "none".to_owned(),
                |ws| ws.number.map_or_else(|| ws.name.clone(), |n| n.to_string()),
            );
            say(
                lines,
                "record",
                format!(
                    "own={mine} attempts={} grid={}x{} state={:?} desktop={:?} \
                     workspace={workspace} floating={:?} position={:?} size={:?} desc={}",
                    doc.attempts,
                    w.cols,
                    w.rows,
                    w.state,
                    w.desktop,
                    w.floating,
                    w.position,
                    w.pixel_size,
                    record_text(w, places)
                ),
            );
        }
    }
}

// ---------------------------------------------------------- the processes

/// A process of this machine.
struct Proc {
    pid: u32,
    parent: u32,
    exe: String,
    cmd: String,
}

fn processes() -> Vec<Proc> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
            // The name is in brackets and may hold anything; the parent
            // is the second field after it.
            let rest = &stat[stat.rfind(')')? + 1..];
            let parent = rest.split_whitespace().nth(1)?.parse().ok()?;
            let exe = std::fs::read_link(e.path().join("exe"))
                .map_or_else(|_| "?".to_owned(), |p| p.display().to_string());
            let cmd = std::fs::read(e.path().join("cmdline"))
                .map(|b| {
                    String::from_utf8_lossy(&b)
                        .replace('\0', " ")
                        .trim_end()
                        .to_owned()
                })
                .unwrap_or_default();
            Some(Proc {
                pid,
                parent,
                exe,
                cmd,
            })
        })
        .collect()
}

/// Every process below `root`, however deep.
fn below(root: u32, all: &[Proc]) -> Vec<&Proc> {
    let mut out: Vec<&Proc> = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for p in all.iter().filter(|p| p.parent == parent) {
            if !out.iter().any(|o| o.pid == p.pid) {
                out.push(p);
                parents.push(p.pid);
            }
        }
    }
    out
}

fn pane_pids(app: &App) -> Vec<u32> {
    app.shells()
        .iter()
        .flat_map(|s| {
            pane_ids(s)
                .into_iter()
                .filter_map(|id| pane_pid(s, id))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The program a pane is started with when nothing else is asked for.
fn profile_shell() -> String {
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
    std::fs::canonicalize(&shell)
        .unwrap_or_else(|_| PathBuf::from(&shell))
        .display()
        .to_string()
}

/// Every pane's program has replaced the copy of this process it starts
/// as.
fn panes_started(app: &App) -> bool {
    let me = std::fs::read_link("/proc/self/exe").ok();
    let panes: usize = app.shells().iter().map(|s| pane_ids(s).len()).sum();
    let pids = pane_pids(app);
    pids.len() == panes
        && pids.iter().all(|pid| {
            std::fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .is_some_and(|exe| Some(&exe) != me.as_ref())
        })
}

/// Walks the processes below this one: a `proc` line for each, and an
/// `r1` line that counts the ones that are not a pane (`strangers`), the
/// ones a pane started (`grandchildren`) and the panes that run something
/// other than the profile shell (`not_shell`).
fn say_processes(app: &App, lines: &Lines) {
    let me = std::process::id();
    let all = processes();
    let found = below(me, &all);
    let panes = pane_pids(app);
    let shell = profile_shell();
    for p in &found {
        say(
            lines,
            "proc",
            format!(
                "{} parent={} pane={} exe={} cmd={}",
                p.pid,
                p.parent,
                panes.contains(&p.pid),
                p.exe,
                p.cmd
            ),
        );
    }
    let strangers = found
        .iter()
        .filter(|p| p.parent == me && !panes.contains(&p.pid))
        .count();
    let grandchildren = found.iter().filter(|p| p.parent != me).count();
    let not_shell = found
        .iter()
        .filter(|p| panes.contains(&p.pid) && p.exe != shell)
        .count();
    say(
        lines,
        "r1",
        format!(
            "panes={} descendants={} strangers={strangers} grandchildren={grandchildren} \
             not_shell={not_shell} shell={shell}",
            panes.len(),
            found.len()
        ),
    );
}

// ------------------------------------------------------- the pretend desk

/// How the pretend desktop behaves in this run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Manner {
    /// Does what it is asked.
    Obeys,
    /// Answers `ok` to a move to [`STUCK_WORKSPACE`] and does not move.
    Stuck,
    /// Says it is a version from before the calls existed.
    Old,
    /// Never announces a window and lists none.
    Silent,
}

/// The workspace a [`Manner::Stuck`] desktop does not move a window to.
const STUCK_WORKSPACE: i32 = 3;

/// The workspace a new window opens on.
const OPEN_WORKSPACE: i32 = 1;

/// A window of the pretend desktop.
#[derive(Clone, Debug)]
struct DeskWindow {
    address: u64,
    workspace: i32,
    floating: bool,
    at: (i32, i32),
    size: (i32, i32),
    /// As Hyprland lists it: 0 neither, 1 maximised, 2 full screen.
    fullscreen: u8,
}

struct World {
    manner: Manner,
    windows: Vec<DeskWindow>,
    /// Every request, in the order it came.
    requests: Vec<String>,
    request_connections: usize,
    event_connections: usize,
    events: UnixListener,
    listeners: Vec<UnixStream>,
    /// Window rules by name: the first title they match, the workspace
    /// they name and whether they are on.
    rules: BTreeMap<String, (String, i32, bool)>,
}

impl World {
    /// Takes the connections to the event socket that are waiting. Done
    /// before every event and every count, so that an event is never
    /// written before a connection that was made earlier is served.
    fn accept(&mut self) {
        while let Ok((stream, _)) = self.events.accept() {
            self.event_connections += 1;
            self.listeners.push(stream);
        }
    }

    fn emit(&mut self, event: &str) {
        self.accept();
        for l in &mut self.listeners {
            let _ = l.write_all(format!("{event}\n").as_bytes());
        }
    }

    fn clients(&self, pid: u32) -> String {
        if self.manner == Manner::Silent {
            return "[]".to_owned();
        }
        let items: Vec<String> = self
            .windows
            .iter()
            .map(|w| {
                format!(
                    "{{\"address\":\"0x{:x}\",\"mapped\":true,\"hidden\":false,\
                     \"at\":[{},{}],\"size\":[{},{}],\
                     \"workspace\":{{\"id\":{},\"name\":\"{}\"}},\"floating\":{},\
                     \"monitor\":0,\"class\":\"{APP_ID}\",\"title\":\"sh\",\"pid\":{pid},\
                     \"xwayland\":false,\"pinned\":false,\"fullscreen\":{}}}",
                    w.address,
                    w.at.0,
                    w.at.1,
                    w.size.0,
                    w.size.1,
                    w.workspace,
                    w.workspace,
                    w.floating,
                    w.fullscreen
                )
            })
            .collect();
        format!("[{}]", items.join(","))
    }

    /// The two pieces of Lua the adapter sends: a named window rule that
    /// matches a first title and names a workspace, and switching one off.
    fn eval(&mut self, code: &str) -> String {
        let between = |text: &str, from: &str, to: &str| -> Option<String> {
            let (_, rest) = text.split_once(from)?;
            rest.split_once(to).map(|(v, _)| v.to_owned())
        };
        if code.contains("hl.window_rule(") {
            let name = between(code, "name = \"", "\"");
            let title = between(code, "initial_title = \"^", "$\"");
            let workspace =
                between(code, "workspace = \"", " silent\"").and_then(|w| w.parse::<i32>().ok());
            return match (name, title, workspace) {
                (Some(name), Some(title), Some(workspace)) => {
                    self.rules.insert(name, (title, workspace, true));
                    "ok".to_owned()
                }
                _ => "not a rule".to_owned(),
            };
        }
        if code.contains("set_enabled(false)") {
            if let Some(rule) = between(code, "_G[\"", "\"]").and_then(|n| self.rules.get_mut(&n)) {
                rule.2 = false;
            }
            return "ok".to_owned();
        }
        "unknown code".to_owned()
    }

    /// The workspace an enabled rule gives a window whose first title is
    /// `title`.
    /// A [`Manner::Stuck`] desktop takes a rule for
    /// [`STUCK_WORKSPACE`] and does not follow it either.
    fn ruled(&self, title: &str) -> Option<i32> {
        self.rules
            .values()
            .find(|(t, _, on)| *on && t == title)
            .map(|(_, w, _)| *w)
            .filter(|w| !(self.manner == Manner::Stuck && *w == STUCK_WORKSPACE))
    }

    /// Obeys one dispatch call, as far as this desktop's manner goes.
    fn dispatch(&mut self, call: &str) -> String {
        let Some((name, rest)) = call.split_once("({") else {
            return "not a call".to_owned();
        };
        let Some(body) = rest.trim_end().strip_suffix("})") else {
            return "not a call".to_owned();
        };
        let args: BTreeMap<&str, &str> = body
            .split(',')
            .filter_map(|part| part.split_once('='))
            .map(|(k, v)| (k.trim(), v.trim().trim_matches('"')))
            .collect();
        let address = args
            .get("window")
            .and_then(|w| w.strip_prefix("address:0x"))
            .and_then(|hex| u64::from_str_radix(hex, 16).ok());
        let Some(at) = address.and_then(|a| self.windows.iter().position(|w| w.address == a))
        else {
            return "no such window".to_owned();
        };
        let number = |key: &str| args.get(key).and_then(|v| v.parse::<i32>().ok());
        match name.trim() {
            "hl.dsp.window.move" if args.contains_key("workspace") => {
                let Some(target) = number("workspace") else {
                    return "no such workspace".to_owned();
                };
                if self.manner == Manner::Stuck && target == STUCK_WORKSPACE {
                    return "ok".to_owned();
                }
                self.windows[at].workspace = target;
                let address = self.windows[at].address;
                self.emit(&format!("movewindowv2>>{address:x},{target},{target}"));
            }
            "hl.dsp.window.move" => {
                let (Some(x), Some(y)) = (number("x"), number("y")) else {
                    return "no position".to_owned();
                };
                self.windows[at].at = (x, y);
            }
            "hl.dsp.window.resize" => {
                let (Some(x), Some(y)) = (number("x"), number("y")) else {
                    return "no size".to_owned();
                };
                self.windows[at].size = (x, y);
            }
            "hl.dsp.window.fullscreen" => {
                self.windows[at].fullscreen = match args.get("mode") {
                    Some(&"maximized") => 1,
                    Some(&"fullscreen") => 2,
                    _ => return "no such mode".to_owned(),
                };
                self.emit("fullscreen>>1");
            }
            "hl.dsp.window.float" => {
                if args.get("action") != Some(&"enable") {
                    return "no such action".to_owned();
                }
                self.windows[at].floating = true;
                let address = self.windows[at].address;
                self.emit(&format!("changefloatingmode>>{address:x},1"));
            }
            _ => return "no such dispatcher".to_owned(),
        }
        "ok".to_owned()
    }
}

/// The pretend desktop: two sockets where Hyprland has its own, inside
/// the runtime folder the test made for this run.
struct Desk {
    world: Mutex<World>,
    pid: u32,
}

impl Desk {
    /// Makes the sockets and starts answering. Refuses any runtime folder
    /// that is not the test's own, so nothing is ever made in a session's.
    fn install() -> Result<Arc<Self>, String> {
        let var = |key: &str| {
            std::env::var_os(key)
                .map(PathBuf::from)
                .ok_or_else(|| format!("{key} is not set"))
        };
        let runtime = var("XDG_RUNTIME_DIR")?;
        if runtime != var("SMOKE_RUNTIME")? {
            return Err("the runtime folder is not the one the test made".to_owned());
        }
        let home = var("HOME")?;
        if runtime.parent().is_none() || runtime.parent() != home.parent() {
            return Err("the runtime folder is not beside the test's home folder".to_owned());
        }
        let instance = var("HYPRLAND_INSTANCE_SIGNATURE")?;
        let manner = match std::env::var("SMOKE_HYPR").as_deref() {
            Ok("stuck") => Manner::Stuck,
            Ok("old") => Manner::Old,
            Ok("silent") => Manner::Silent,
            _ => Manner::Obeys,
        };
        let dir = runtime.join("hypr").join(instance);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let bind = |name: &str| {
            let path = dir.join(name);
            // The run before this one ended as a crash does and left its
            // sockets behind in the test's folder.
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
            UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))
        };
        let requests = bind(".socket.sock")?;
        let events = bind(".socket2.sock")?;
        events
            .set_nonblocking(true)
            .map_err(|e| format!("the event socket: {e}"))?;
        let desk = Arc::new(Self {
            world: Mutex::new(World {
                manner,
                windows: Vec::new(),
                requests: Vec::new(),
                request_connections: 0,
                event_connections: 0,
                events,
                listeners: Vec::new(),
                rules: BTreeMap::new(),
            }),
            pid: std::process::id(),
        });
        let served = desk.clone();
        std::thread::Builder::new()
            .name("pretend-desk".to_owned())
            .spawn(move || served.serve(&requests))
            .map_err(|e| format!("the desk's thread: {e}"))?;
        Ok(desk)
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One request per connection: read it, answer, hang up.
    fn serve(&self, requests: &UnixListener) {
        for stream in requests.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).trim().to_owned();
            let reply = self.answer(&request);
            let _ = stream.write_all(reply.as_bytes());
        }
    }

    fn answer(&self, request: &str) -> String {
        let mut w = self.world();
        w.request_connections += 1;
        w.requests.push(request.to_owned());
        w.accept();
        if request == "j/version" {
            let version = if w.manner == Manner::Old {
                "0.55.4"
            } else {
                "0.57.2"
            };
            return format!(
                "{{\"branch\":\"\",\"commit\":\"0123\",\"version\":\"{version}\",\
                 \"dirty\":false,\"tag\":\"v{version}\",\"flags\":[]}}"
            );
        }
        if request == "j/clients" {
            return w.clients(self.pid);
        }
        if let Some(call) = request.strip_prefix("/dispatch ") {
            return w.dispatch(call);
        }
        match request.strip_prefix("/eval ") {
            Some(code) => w.eval(code),
            None => "unknown request".to_owned(),
        }
    }

    /// A window of ours came to the desktop: on the workspace new windows
    /// open on, tiled, unless an enabled rule matches its first title.
    fn open(&self, title: &str) -> u64 {
        let mut w = self.world();
        let address = 0x5000_0000 + 0x10 * (w.windows.len() as u64 + 1);
        let workspace = w.ruled(title).unwrap_or(OPEN_WORKSPACE);
        w.windows.push(DeskWindow {
            address,
            workspace,
            floating: false,
            at: (0, 0),
            size: (640, 480),
            fullscreen: 0,
        });
        address
    }

    /// Tells the listeners about a new window, as the desktop does when
    /// it maps one: with the title the window has then.
    fn announce(&self, address: u64, title: &str) {
        let mut w = self.world();
        let workspace = w
            .windows
            .iter()
            .find(|x| x.address == address)
            .map_or(OPEN_WORKSPACE, |x| x.workspace);
        if w.manner != Manner::Silent {
            w.emit(&format!(
                "openwindow>>{address:x},{workspace},{APP_ID},{title}"
            ));
        }
    }

    /// The user moves a window to another workspace.
    fn user_moves(&self, address: u64, workspace: i32) {
        let mut w = self.world();
        if let Some(win) = w.windows.iter_mut().find(|x| x.address == address) {
            win.workspace = workspace;
        }
        w.emit(&format!(
            "movewindowv2>>{address:x},{workspace},{workspace}"
        ));
    }

    /// The user makes a window float, at a place and with a size.
    fn user_floats(&self, address: u64, at: (i32, i32), size: (i32, i32)) {
        let mut w = self.world();
        if let Some(win) = w.windows.iter_mut().find(|x| x.address == address) {
            win.floating = true;
            win.at = at;
            win.size = size;
        }
        w.emit(&format!("changefloatingmode>>{address:x},1"));
    }
}

/// The pretend desktop and which of its windows is which of ours.
struct Seat {
    desk: Arc<Desk>,
    bound: RefCell<Vec<(Rc<Shell>, u64)>>,
}

impl Seat {
    /// Puts the first window on the desk and has every later one put
    /// there and announced when it is mapped. `None` (with an
    /// `hypr_install` line) when there is no desk.
    fn take(shell: &Rc<Shell>, app: &Rc<App>, lines: &Lines) -> Option<Rc<Self>> {
        let desk = match DESK.get() {
            Some(Ok(desk)) => desk.clone(),
            Some(Err(e)) => {
                say(lines, "hypr_install", e);
                return None;
            }
            None => {
                say(lines, "hypr_install", "not asked for");
                return None;
            }
        };
        say(lines, "hypr_install", "ok");
        let seat = Rc::new(Self {
            desk,
            bound: RefCell::new(Vec::new()),
        });
        // The first window is on screen before the product looks for a
        // desktop: it is found in the desktop's list of windows.
        let first = seat.desk.open("");
        seat.bound.borrow_mut().push((shell.clone(), first));
        let (s, l) = (seat.clone(), lines.clone());
        app.hooks.borrow_mut().on_window_mapped = Some(Box::new(move |shell, us| {
            say(&l, "window_mapped_us", us);
            // The title the desktop sees first.
            let title = shell
                .window
                .title()
                .map(|t| t.to_string())
                .unwrap_or_default();
            say(&l, "first_title", &title);
            let address = s.desk.open(&title);
            s.bound.borrow_mut().push((shell.clone(), address));
            s.desk.announce(address, &title);
        }));
        Some(seat)
    }

    fn address(&self, shell: &Rc<Shell>) -> Option<u64> {
        self.bound
            .borrow()
            .iter()
            .find(|(s, _)| Rc::ptr_eq(s, shell))
            .map(|(_, a)| *a)
    }

    /// The requests the desk was sent, its connections and its windows.
    fn report(&self, places: &Places, lines: &Lines) {
        let (requests, counts, windows) = {
            let mut w = self.desk.world();
            w.accept();
            (
                w.requests.clone(),
                format!(
                    "requests={} events={}",
                    w.request_connections, w.event_connections
                ),
                w.windows.clone(),
            )
        };
        for (n, r) in requests.iter().enumerate() {
            say(lines, "hypr_request", format!("{n} {r}"));
        }
        say(lines, "hypr_connections", counts);
        for w in windows {
            let desc = self
                .bound
                .borrow()
                .iter()
                .find(|(_, a)| *a == w.address)
                .map_or_else(|| "?".to_owned(), |(s, _)| window_text(s, places));
            say(
                lines,
                "hypr_window",
                format!(
                    "address=0x{:x} workspace={} floating={} at={},{} size={}x{} desc={desc}",
                    w.address, w.workspace, w.floating, w.at.0, w.at.1, w.size.0, w.size.1
                ),
            );
        }
    }
}

// ---------------------------------------------------------- the scenarios

/// What a run needs all the way through.
struct Run {
    app: Rc<App>,
    first: Rc<Shell>,
    places: Places,
    lines: Lines,
    seat: Option<Rc<Seat>>,
    placement: bool,
    began: Instant,
}

/// The scenario of a `restore` or `placement` run. What must be in place
/// before the product looks at the desktop (which it does right after
/// the first frame, before this future is polled a second time) is done
/// here, before the future exists.
pub(crate) fn scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) -> impl Future<Output = ()> {
    let began = Instant::now();
    let placement = plan.scenario == "placement";
    let app = shell.app();
    let seat = match (&app, placement) {
        (Some(app), true) => Seat::take(&shell, app, &lines),
        _ => None,
    };
    async move {
        let step = std::env::var("SMOKE_STEP").unwrap_or_default();
        say(&lines, "step", &step);
        let Some(app) = app else {
            say(&lines, "no_app", "");
            return;
        };
        let run = Run {
            app,
            first: shell,
            places: Places::from_env(),
            lines,
            seat,
            placement,
            began,
        };
        match step.as_str() {
            "seed" => run.seed().await,
            "check" => run.check().await,
            "ask" => run.ask().await,
            "kept-seed" => run.kept_seed().await,
            "kept-check" => run.kept_check().await,
            _ => run.off().await,
        }
    }
}

/// The folders of the seed: the first window's two panes, the second
/// window's two tabs, and the third window a placement run adds.
const SEED: [&str; 5] = ["a", "b", "c", "d", "e"];

impl Run {
    fn say(&self, key: &str, value: impl std::fmt::Display) {
        say(&self.lines, key, value);
    }

    /// How many windows the seed leaves.
    fn seeded(&self) -> usize {
        if self.placement { 3 } else { 2 }
    }

    /// What the seed's record holds, in the order of [`record_texts`].
    fn seeded_texts(&self) -> Vec<String> {
        let mut out = vec!["a,b".to_owned(), "c / d".to_owned()];
        if self.placement {
            out.push("e".to_owned());
        }
        out
    }

    /// Sends a pane to a work folder and has the shell say so, as a
    /// shell with the integration does at every prompt (the record is
    /// written again when a pane reports a folder).
    async fn send_to(&self, shell: &Rc<Shell>, id: PaneId, folder: &str, then: &str) -> bool {
        if !wait(patient(10), || at_prompt(shell, id)).await {
            self.say("seed_no_prompt", folder);
            return false;
        }
        let path = self.places.work.join(folder);
        type_line(
            shell,
            id,
            &format!(
                "cd '{}'; printf '\\033]7;file://%s\\033\\\\' \"$PWD\"{then}",
                path.display()
            ),
        );
        let there = wait(patient(10), || {
            pane_folder(shell, id).is_some_and(|f| f == path)
        })
        .await;
        if !there {
            self.say(
                "seed_not_there",
                format!("{folder} {:?}", pane_folder(shell, id)),
            );
        }
        there
    }

    /// Opens another window from the first and returns it.
    async fn another_window(&self) -> Option<Rc<Shell>> {
        let before = self.app.shells();
        let asked = perform(&self.first, "new_window");
        let came = wait(patient(10), || self.app.shells().len() == before.len() + 1).await;
        if !came {
            self.say("seed_window", format!("{asked} and no window"));
            return None;
        }
        self.app
            .shells()
            .into_iter()
            .find(|s| !before.iter().any(|b| Rc::ptr_eq(b, s)))
    }

    /// The desktop has told the product where every window is, and the
    /// record on the disk says so. A window is opened only after this:
    /// the desktop is asked about one new window at a time.
    async fn all_known_to_desk(&self) -> bool {
        if self.seat.is_none() {
            return true;
        }
        let want = self.app.shells().len();
        wait(patient(15), || {
            own_record(&self.app, &self.places).is_some_and(|d| {
                d.windows.len() == want
                    && d.windows
                        .iter()
                        .all(|w| w.desktop == Some(Desktop::Hyprland) && w.workspace.is_some())
            })
        })
        .await
    }

    /// The first run: builds the windows, waits for the record, and ends
    /// the way a crash does.
    async fn seed(&self) {
        let prompt = wait(patient(10), || all_at_prompt(&self.app)).await;
        self.say("prompt", prompt);
        // The record starts on the idle after the first frame.
        let recording = wait(patient(10), || recording(&self.app)).await;
        self.say("recording", recording);
        let mut ok = self.all_known_to_desk().await;
        self.say("desk_knows_first", ok);

        // The first window: two panes side by side.
        let split = perform(&self.first, "split_right");
        let panes = pane_ids(&self.first);
        ok &= split == "ok" && panes.len() == 2;
        self.say("seed_split", format!("{split} panes={}", panes.len()));

        // The second: two tabs.
        let second = self.another_window().await;
        if let Some(second) = &second {
            let tab = perform(second, "new_tab");
            ok &= tab == "ok" && tab_count(second) == 2;
            self.say("seed_tab", format!("{tab} tabs={}", tab_count(second)));
            ok &= self.all_known_to_desk().await;
        } else {
            ok = false;
        }
        // The third, for a desktop that places windows: one pane.
        let third = if self.placement {
            let third = self.another_window().await;
            ok &= third.is_some() && self.all_known_to_desk().await;
            third
        } else {
            None
        };
        self.say("seed_layout", ok);

        // Every pane in a folder of its own; a program in one of them.
        let mut there = true;
        if let [a, b] = panes[..] {
            there &= self.send_to(&self.first, a, SEED[0], "").await;
            there &= self.send_to(&self.first, b, SEED[1], "; sleep 600").await;
        }
        if let Some(second) = &second
            && let [c, d] = pane_ids(second)[..]
        {
            there &= self.send_to(second, c, SEED[2], "").await;
            there &= self.send_to(second, d, SEED[3], "").await;
        }
        if let Some(third) = &third
            && let [e] = pane_ids(third)[..]
        {
            there &= self.send_to(third, e, SEED[4], "").await;
        }
        self.say("seed_folders", there);

        // The walk that later proves no program came back must be able
        // to see one: the program this run started.
        let sleeping = wait(patient(10), || {
            let all = processes();
            below(std::process::id(), &all)
                .iter()
                .any(|p| p.cmd == "sleep 600")
        })
        .await;
        self.say("seed_sleep", sleeping);
        say_processes(&self.app, &self.lines);

        // The user arranges the windows on the desktop.
        if let (Some(seat), Some(second)) = (&self.seat, &second) {
            if let Some(a) = seat.address(&self.first) {
                seat.desk.user_moves(a, 3);
            }
            if let Some(a) = seat.address(second) {
                seat.desk.user_floats(a, (120, 90), (800, 500));
                seat.desk.user_moves(a, 2);
            }
        }

        let ready = wait(patient(20), || self.seed_recorded()).await;
        self.say("record_ready", ready);
        say_records(&self.app, &self.places, &self.lines);
        say_windows(&self.app, &self.places, &self.lines);
        if let Some(seat) = &self.seat {
            seat.report(&self.places, &self.lines);
        }
        let pids: Vec<String> = pane_pids(&self.app)
            .iter()
            .map(ToString::to_string)
            .collect();
        self.say("pane_pids", pids.join(" "));
        self.say("crash", "now");
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        // No goodbye: nothing is written, closed or let go in order.
        let _ = Command::new("kill")
            .args(["-KILL", &std::process::id().to_string()])
            .status();
    }

    /// The record on the disk holds what the seed built.
    fn seed_recorded(&self) -> bool {
        let Some(doc) = own_record(&self.app, &self.places) else {
            return false;
        };
        if record_texts(&doc, &self.places) != self.seeded_texts() {
            return false;
        }
        if self.seat.is_none() {
            return true;
        }
        doc.windows.iter().all(|w| {
            let number = w.workspace.as_ref().and_then(|ws| ws.number);
            let on_desk = w.desktop == Some(Desktop::Hyprland);
            match record_text(w, &self.places).as_str() {
                "a,b" => on_desk && number == Some(3),
                "c / d" => {
                    on_desk
                        && number == Some(2)
                        && w.floating == Some(true)
                        && w.position == Some((120, 90))
                        && w.pixel_size == Some((800, 500))
                }
                _ => on_desk && number == Some(OPEN_WORKSPACE),
            }
        })
    }

    /// The windows came back: as many as the seed left, nothing of the
    /// restore still going on, the older records taken over and this
    /// process's record the only one.
    async fn restored(&self) -> bool {
        let want = self.seeded();
        let done = wait(patient(30), || {
            if self.app.shells().len() != want
                || !self.app.restore.on()
                || placement::busy(&self.app)
            {
                return false;
            }
            let files = on_disk(&self.places);
            let own = own_name(&self.app);
            files.len() == 1
                && Some(&files[0].name) == own.as_ref()
                && files[0]
                    .doc
                    .as_ref()
                    .is_some_and(|d| d.windows.len() == want)
        })
        .await;
        self.say("restore_finished", done);
        self.say("restore_ms", self.began.elapsed().as_millis());
        done
    }

    /// What every run reports about the windows it has once a restore is
    /// over, and the end of the run.
    async fn report_and_leave(&self) {
        let started = wait(patient(10), || {
            panes_started(&self.app) && all_at_prompt(&self.app)
        })
        .await;
        self.say("prompts", started);
        say_processes(&self.app, &self.lines);
        say_windows(&self.app, &self.places, &self.lines);
        say_banners(&self.app, &self.places, &self.lines);
        say_pane_notes(&self.app, &self.places, &self.lines);
        say_records(&self.app, &self.places, &self.lines);
        if let Some(seat) = &self.seat {
            seat.report(&self.places, &self.lines);
            for shell in self.app.shells() {
                let title = shell
                    .window
                    .title()
                    .map(|t| t.to_string())
                    .unwrap_or_default();
                self.say("title_now", title);
            }
        }
        if self.placement {
            self.say(
                "placement_note",
                placement::note(&self.app).unwrap_or_else(|| "none".to_owned()),
            );
        }
        self.leave();
    }

    fn leave(&self) {
        if std::env::var("SMOKE_LEAVE").is_ok_and(|v| v == "quit") {
            // As after the answer Close to the question of the quit
            // action: the windows open now stay in the record.
            self.say("exiting", "quit");
            for s in self.app.shells() {
                s.with_term(|t, host| t.quit_close(host, Some(CloseChoice::Close)));
            }
            return;
        }
        self.say("exiting", "");
        quit(&self.app);
    }

    /// A start that brings the windows back without a question.
    async fn check(&self) {
        self.restored().await;
        self.report_and_leave().await;
    }

    /// The question bar, if it is on screen: the popover over a window's
    /// terminal that holds the button to restore.
    fn offer(&self) -> Option<gtk4::Widget> {
        for s in self.app.shells() {
            let mut child = s.area.first_child();
            while let Some(w) = child {
                if w.is_visible() && w.is_mapped() && find_button(&w, OFFER_RESTORE).is_some() {
                    return Some(w);
                }
                child = w.next_sibling();
            }
        }
        None
    }

    /// A start that asks first.
    async fn ask(&self) {
        let answer = std::env::var("SMOKE_ANSWER").unwrap_or_default();
        let shown = wait(patient(15), || self.offer().is_some()).await;
        self.say("offer_shown", shown);
        let Some(offer) = self.offer() else {
            say_records(&self.app, &self.places, &self.lines);
            self.leave();
            return;
        };
        let mut texts = Vec::new();
        labels(&offer, &mut texts);
        self.say("offer_text", texts.join(" | "));
        // Nothing comes back before an answer: when the bar shows, and
        // still once this process has written a record of its own (which
        // it does a moment after it asked).
        let (old, attempts) = others(&self.app, &self.places);
        self.say(
            "at_offer",
            format!(
                "{} old_records={old} old_attempts={attempts}",
                counts(&self.app)
            ),
        );
        let own = wait(patient(10), || {
            recording(&self.app) && own_record(&self.app, &self.places).is_some()
        })
        .await;
        let (old, attempts) = others(&self.app, &self.places);
        self.say(
            "before_answer",
            format!(
                "{} old_records={old} old_attempts={attempts} own_record={own} bar={}",
                counts(&self.app),
                self.offer().is_some()
            ),
        );
        let label = match answer.as_str() {
            "restore" => OFFER_RESTORE,
            // The third button says which key it turns off, or that it
            // turns none off.
            "never" => [
                OFFER_NEVER_CRASH,
                OFFER_NEVER_QUIT,
                OFFER_NEVER,
                OFFER_DISCARD,
            ]
            .into_iter()
            .find(|l| find_button(&offer, l).is_some())
            .unwrap_or(OFFER_NEVER),
            _ => OFFER_LATER,
        };
        let button = find_button(&offer, label);
        self.say("answer", format!("{label:?} found={}", button.is_some()));
        let before = self.setting();
        if let Some(b) = button {
            b.emit_clicked();
        }
        match answer.as_str() {
            "restore" => {
                self.restored().await;
                self.report_and_leave().await;
            }
            "never" => {
                let gone = wait(patient(10), || others(&self.app, &self.places).0 == 0).await;
                self.say("records_gone", gone);
                // The file was written; the running configuration follows
                // when the file is read again. Discarding writes nothing.
                if label != OFFER_DISCARD {
                    wait(patient(10), || self.setting() != before).await;
                }
                self.after_answer();
            }
            _ => {
                let gone = wait(patient(10), || self.offer().is_none()).await;
                self.say("offer_gone", gone);
                self.after_answer();
            }
        }
    }

    /// `restore.after_crash` and `restore.after_quit` in the
    /// configuration in force.
    fn setting(&self) -> String {
        self.app
            .config_in_force()
            .map(|c| format!("{:?} {:?}", c.restore.after_crash, c.restore.after_quit))
            .unwrap_or_default()
    }

    /// The end of a run whose answer brings nothing back.
    fn after_answer(&self) {
        self.say("setting", self.setting());
        self.say("glue_records", self.app.restore.records());
        let (old, attempts) = others(&self.app, &self.places);
        self.say(
            "after_answer",
            format!(
                "{} old_records={old} old_attempts={attempts} recording={} bar={}",
                counts(&self.app),
                recording(&self.app),
                self.offer().is_some()
            ),
        );
        say_records(&self.app, &self.places, &self.lines);
        self.leave();
    }

    /// A start whose key for the records there is off: nothing comes back
    /// and the records of earlier runs are removed.
    async fn off(&self) {
        let prompt = wait(patient(10), || all_at_prompt(&self.app)).await;
        self.say("prompt", prompt);
        let gone = wait(patient(10), || others(&self.app, &self.places).0 == 0).await;
        self.say("records_gone", gone);
        self.say("setting", self.setting());
        // The record of this process starts on the idle after the first
        // frame, when one of the keys is on.
        wait(patient(10), || {
            recording(&self.app) == self.app.restore.records()
        })
        .await;
        self.say(
            "after",
            format!(
                "{} recording={} bar={}",
                counts(&self.app),
                recording(&self.app),
                self.offer().is_some()
            ),
        );
        say_records(&self.app, &self.places, &self.lines);
        self.leave();
    }

    /// The folder of the kept text.
    fn kept_folder(&self) -> PathBuf {
        self.places
            .registry
            .parent()
            .map(|state| state.join(crabitty_core::kept_text::FOLDER))
            .unwrap_or_default()
    }

    /// The first run of the kept-text chain: one window, one line printed,
    /// a save of the pane after the line, and a crash.
    async fn kept_seed(&self) {
        let prompt = wait(patient(10), || all_at_prompt(&self.app)).await;
        self.say("prompt", prompt);
        let recording = wait(patient(10), || recording(&self.app)).await;
        self.say("recording", recording);
        let Some(id) = pane_ids(&self.first).first().copied() else {
            self.say("kept_shown", "no pane");
            return;
        };
        // The typed line holds `%s`, so only the output reads `kept-marker`.
        type_line(&self.first, id, "printf 'kept-%s\\n' marker");
        let shown = wait(patient(10), || {
            pane_rows(&self.first, id)
                .iter()
                .any(|r| r == "kept-marker")
        })
        .await;
        self.say("kept_shown", shown);
        // A save that ended two seconds after the line was on screen began
        // after it (a save of one small pane takes milliseconds). A pane is
        // saved at most once a minute.
        let at = std::time::SystemTime::now() + Duration::from_secs(2);
        let path =
            own_name(&self.app).map(|own| self.kept_folder().join(format!("{own}-{}.snap", id.0)));
        let saved = wait(patient(90), || {
            path.as_ref()
                .and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
                .is_some_and(|m| m >= at)
        })
        .await;
        self.say("kept_saved", saved);
        let ready = wait(patient(20), || {
            own_record(&self.app, &self.places).is_some_and(|d| d.windows.len() == 1)
        })
        .await;
        self.say("record_ready", ready);
        self.say("seeded_as", own_name(&self.app).unwrap_or_default());
        self.say("crash", "now");
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        let _ = Command::new("kill")
            .args(["-KILL", &std::process::id().to_string()])
            .status();
    }

    /// The window of the kept-text seed is back: its line above a dim line
    /// above the new prompt, and the seed's file gone.
    async fn kept_check(&self) {
        let done = wait(patient(30), || {
            let files = on_disk(&self.places);
            self.app.shells().len() == 1
                && files.len() == 1
                && Some(&files[0].name) == own_name(&self.app).as_ref()
        })
        .await;
        self.say("kept_restored", done);
        let shell = self.app.shells().into_iter().next();
        let id = shell.as_ref().and_then(|s| pane_ids(s).first().copied());
        let (Some(shell), Some(id)) = (shell, id) else {
            self.say("kept_order", "no pane");
            self.leave();
            return;
        };
        let prompt = wait(patient(10), || at_prompt(&shell, id)).await;
        self.say("prompts", prompt);
        let rows = pane_rows(&shell, id);
        let marker = rows.iter().position(|r| r == "kept-marker");
        let line = rows
            .iter()
            .position(|r| r.starts_with("--- restored scrollback, saved "));
        let prompt_row = rows
            .iter()
            .rposition(|r| r.ends_with('$') || r.ends_with('#'));
        let ordered =
            matches!((marker, line, prompt_row), (Some(m), Some(l), Some(p)) if m < l && l < p);
        self.say("kept_order", ordered);
        let shown: Vec<&str> = rows
            .iter()
            .map(String::as_str)
            .filter(|r| !r.is_empty())
            .collect();
        self.say("kept_rows", shown.join(" | "));
        let dim = line.is_some_and(|row| {
            shell
                .with_term(|t, _| {
                    let pane = t.pane_by_id(id)?;
                    let p = pane.lock();
                    let row = p.grid().active_row(u16::try_from(row).ok()?)?;
                    let first = row.cells().next()?;
                    Some(first.style().attributes.faint)
                })
                .flatten()
                .unwrap_or(false)
        });
        self.say("kept_dim", dim);
        let seeded = std::env::var("SMOKE_SEEDED").unwrap_or_default();
        let left = std::fs::read_dir(self.kept_folder())
            .map(|d| {
                d.flatten()
                    .filter(|e| {
                        !seeded.is_empty() && e.file_name().to_string_lossy().starts_with(&seeded)
                    })
                    .count()
            })
            .unwrap_or(0);
        self.say("kept_left", left);
        self.leave();
    }
}

fn find_button(w: &gtk4::Widget, label: &str) -> Option<gtk4::Button> {
    if let Some(b) = w.downcast_ref::<gtk4::Button>()
        && b.label().is_some_and(|l| l == label)
    {
        return Some(b.clone());
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        if let Some(b) = find_button(&ch, label) {
            return Some(b);
        }
        c = ch.next_sibling();
    }
    None
}
