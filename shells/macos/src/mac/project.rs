//! A project's own layout file, offered in a bar when a window opens
//! inside the project or a shell in the window changes into it; "Open"
//! asks first for a file that is not trusted. It follows the GTK shell's
//! offer.
//!
//! Where the file is looked for, the list of files not to offer, what
//! "Open" reads and every sentence are the core's
//! (`crabitty_core::project_layout`). This module decides which windows
//! are looked for, runs the look and the read on threads of their own,
//! shows the bar (`offer`) and the trust question (an alert), and hands
//! an opened file to the apply path (`layouts`), which admits it again.
//!
//! Nothing opens by itself. A look only asks about names (`lstat`), off
//! the main thread and after the window's first frame; an answer that
//! comes after [`plan::LOOK_LIMIT`] is dropped. Nothing of the file is
//! shown before "Open", and then only the summary the command line's trust
//! question shows.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crabitty_config::layout_trust::TrustKey;
use crabitty_core::LaunchOptions;
use crabitty_core::instance::layouts::Folders;
use crabitty_core::project_layout::{self as plan, Found, Prepared};
use crabitty_ipc::{ApplyLayout, LayoutReport};
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::MainThreadMarker;

use super::offer::{Act, Bar};
use super::{app, sys, window};
use crate::dialog::{AlertSpec, FIRST_BUTTON};

/// Looks and reads alive at once at most; more are dropped.
const MAX_THREADS: usize = 4;

/// A window a project's layout file may be offered in.
struct Watched {
    key: u64,
    /// The folder its last look started from.
    last: Option<PathBuf>,
    /// Folders its shell reported before its first frame.
    early: Option<PathBuf>,
    /// Its first frame is on screen.
    shown: bool,
    /// A session window whose first look waits for its first layout.
    first_pending: bool,
}

#[derive(Default)]
struct State {
    watched: Vec<Watched>,
    bars: Vec<(Bar, PathBuf)>,
    offered: HashSet<PathBuf>,
    /// The tokens of the looks under way.
    looks: Vec<u64>,
    /// "Open" reading a file: its token, its window and its path.
    opening: Option<(u64, Option<u64>, PathBuf)>,
    asking: bool,
    token: u64,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Threads alive (looks and reads).
static THREADS: AtomicUsize = AtomicUsize::new(0);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok().map(|mut s| f(&mut s)))
}

fn complain(what: &str, why: &dyn std::fmt::Display) {
    eprintln!("{}: {what}: {why}", crabitty_brand::BINARY_NAME);
}

fn state_dir() -> Option<PathBuf> {
    crabitty_config::dirs::AppDirs::from_env().map(|d| d.state)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Whether the setting offers project layout files now.
fn offers() -> bool {
    app::with_app(|a| a.config_now())
        .flatten()
        .is_some_and(|c| c.layouts.offer_project)
}

fn next_token() -> u64 {
    with(|s| {
        s.token += 1;
        s.token
    })
    .unwrap_or(0)
}

/// A thread of ours is alive while this is.
struct Alive;

impl Alive {
    fn start() -> Option<Self> {
        let n = THREADS.fetch_add(1, Ordering::SeqCst);
        if n >= MAX_THREADS {
            THREADS.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self)
    }
}

impl Drop for Alive {
    fn drop(&mut self) {
        THREADS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn after(d: std::time::Duration, f: impl FnOnce() + Send + 'static) {
    match DispatchTime::try_from(d) {
        Ok(when) => {
            let _ = DispatchQueue::main().after(when, f);
        }
        Err(()) => DispatchQueue::main().exec_async(f),
    }
}

// ------------------------------------------------------ which windows

/// Whether the first window of a start with `options` is an ordinary
/// window: no window of its own on the command line, no restore asked
/// for, not a one-off process.
pub(crate) fn ordinary_start(options: &LaunchOptions) -> bool {
    crabitty_core::window_registry::Recorder::may_record(options)
        && options.command.is_empty()
        && options.session.is_none()
        && options.layout.is_none()
        && options.restore != Some(true)
}

/// Whether a window opened for `request` may be offered a project's layout
/// file: no command, and no session or one only because new windows are
/// kept running.
pub(crate) fn offered_for(request: &crabitty_core::instance::WindowRequest) -> bool {
    request.command.is_empty() && request.session.as_ref().is_none_or(|s| s.auto)
}

/// Window `key` is an ordinary new window the person opened: it is looked
/// for once its first frame is on screen, and again whenever its shell
/// reports another folder.
pub(crate) fn mark(key: u64) {
    with(|s| {
        s.watched.push(Watched {
            key,
            last: None,
            early: None,
            shown: false,
            first_pending: false,
        });
    });
}

/// The first frame of window `key` is on screen.
pub(crate) fn first_frame(key: u64) {
    let marked = with(|s| {
        s.watched
            .iter_mut()
            .find(|w| w.key == key && !w.shown)
            .map(|w| w.shown = true)
            .is_some()
    })
    .unwrap_or(false);
    if marked {
        DispatchQueue::main().exec_async(move || first_look(key));
    }
}

/// Window `key` woke: folders its shell reported, and a session window
/// whose first look waited for its first layout.
pub(crate) fn window_woke(key: u64) {
    let watched = with(|s| s.watched.iter().any(|w| w.key == key)).unwrap_or(false);
    if !watched {
        return;
    }
    let reported = window::with_shell(key, |s| {
        s.terminal_mut()
            .map(crabitty_core::TerminalWindow::take_reported_folders)
    })
    .flatten()
    .unwrap_or_default();
    for (_, folder) in reported {
        folder_changed(key, folder);
    }
    let pending =
        with(|s| s.watched.iter().any(|w| w.key == key && w.first_pending)).unwrap_or(false);
    if pending {
        let laid_out = window::with_shell(key, |s| {
            s.terminal()
                .map(|t| !t.is_session() || t.session_size().is_some())
        })
        .flatten()
        .unwrap_or(false);
        if laid_out {
            with(|s| {
                if let Some(w) = s.watched.iter_mut().find(|w| w.key == key) {
                    w.first_pending = false;
                }
            });
            DispatchQueue::main().exec_async(move || first_look(key));
        }
    }
}

/// The shell of window `key` reported `folder`: looked for again from
/// there; before the window's first frame the folder waits.
fn folder_changed(key: u64, folder: PathBuf) {
    let now = with(|s| {
        let w = s.watched.iter_mut().find(|w| w.key == key)?;
        if w.shown {
            Some(true)
        } else {
            w.early = Some(folder.clone());
            Some(false)
        }
    })
    .flatten();
    if now == Some(true) {
        let k = key;
        start_look(k, LookFrom::Folder(folder));
    }
}

/// Where a look starts.
enum LookFrom {
    /// A folder known here.
    Folder(PathBuf),
    /// The folder of a session's pane, as this machine's service tells it
    /// (read on the look's thread).
    Service(crabitty_core::window_registry::FolderProbe),
}

/// The look of a window that has just opened: from the folder of its
/// first pane, then from a folder its shell reported before the first
/// frame.
fn first_look(key: u64) {
    let from = window::with_shell(key, |s| {
        let t = s.terminal()?;
        let tab = t.tabs().into_iter().next()?;
        let pane = t.tab_panes(tab).into_iter().next()?;
        if !t.is_session() {
            return t.pane_by_id(pane)?.process_cwd().map(LookFrom::Folder);
        }
        t.session_size()?;
        Some(LookFrom::Service(t.pane_folder_reader(pane)))
    })
    .flatten();
    let waiting = window::with_shell(key, |s| {
        s.terminal()
            .map(|t| t.is_session() && t.session_size().is_none())
    })
    .flatten()
    .unwrap_or(false);
    if waiting {
        with(|s| {
            if let Some(w) = s.watched.iter_mut().find(|w| w.key == key) {
                w.first_pending = true;
            }
        });
        return;
    }
    if let Some(from) = from {
        start_look(key, from);
    }
    let early = with(|s| {
        s.watched
            .iter_mut()
            .find(|w| w.key == key)
            .and_then(|w| w.early.take())
    })
    .flatten();
    if let Some(early) = early {
        start_look(key, LookFrom::Folder(early));
    }
}

/// Starts a look for window `key` on a thread of its own. Nothing happens
/// with the setting off, while the restore question shows or a restore
/// runs, for a window on a session of another host, when this window's
/// last look started from the same folder, or with too many threads alive.
fn start_look(key: u64, from: LookFrom) {
    if !offers() || super::restore::busy() {
        return;
    }
    let ours = window::with_shell(key, |s| {
        s.terminal()
            .map(|t| !t.is_session() || t.session_of_this_machine())
    })
    .flatten();
    if ours != Some(true) {
        return;
    }
    if let LookFrom::Folder(folder) = &from {
        let same = with(|s| {
            s.watched
                .iter()
                .any(|w| w.key == key && w.last.as_ref() == Some(folder))
        })
        .unwrap_or(true);
        if same {
            return;
        }
    }
    let (Some(home), Some(state)) = (home_dir(), state_dir()) else {
        return;
    };
    let Some(alive) = Alive::start() else { return };
    let token = next_token();
    let (start, last) = match from {
        LookFrom::Folder(folder) => (Ok(folder.clone()), Some(folder)),
        LookFrom::Service(probe) => (Err(probe), None),
    };
    let spawned = std::thread::Builder::new()
        .name("project-look".to_owned())
        .spawn(move || {
            let _alive = alive;
            let start = start.map_or_else(|p| p.read(), Some);
            let found = start.and_then(|start| plan::look(&start, &home, &state));
            DispatchQueue::main().exec_async(move || looked(key, token, found));
        });
    if let Err(e) = spawned {
        complain("the folder cannot be looked at", &e);
        return;
    }
    with(|s| {
        if let (Some(folder), Some(w)) = (last, s.watched.iter_mut().find(|w| w.key == key)) {
            w.last = Some(folder);
        }
        s.looks.push(token);
    });
    // A look that takes longer gives no offer.
    after(plan::LOOK_LIMIT, move || {
        with(|s| s.looks.retain(|t| *t != token));
    });
}

/// A look answered.
fn looked(key: u64, token: u64, found: Option<Found>) {
    let in_time = with(|s| {
        let before = s.looks.len();
        s.looks.retain(|t| *t != token);
        s.looks.len() != before
    })
    .unwrap_or(false);
    if let (true, Some(found)) = (in_time, found)
        && window::cell(key).is_some()
    {
        offer(key, found);
    }
}

// ------------------------------------------------------------- the bar

/// Shows the bar for `found` over window `key`, unless the setting was
/// turned off, the restore question or a restore came first, or the file
/// was offered in this process before.
fn offer(key: u64, found: Found) {
    if !offers() || super::restore::busy() {
        return;
    }
    let fresh = with(|s| s.offered.insert(found.path.clone())).unwrap_or(false);
    if !fresh {
        return;
    }
    dismiss_where(|b| !b.is_in(key));
    let lines = [plan::offer_title(&found.shown), plan::OFFER_BODY.to_owned()];
    let path = found.path;
    let open_act: Act = {
        let path = path.clone();
        Rc::new(move |shown: Option<u64>| {
            if busy() {
                return;
            }
            dismiss_path(&path);
            open(shown, &path);
        })
    };
    let later: Act = {
        let path = path.clone();
        Rc::new(move |_| dismiss_path(&path))
    };
    let never: Act = {
        let path = path.clone();
        Rc::new(move |_| {
            dismiss_path(&path);
            decline(&path);
        })
    };
    let bar = Bar::show(
        key,
        &lines,
        vec![
            (plan::OFFER_OPEN.to_owned(), open_act),
            (plan::OFFER_LATER.to_owned(), later),
            (plan::OFFER_NEVER.to_owned(), never),
        ],
    );
    if let Some(bar) = bar {
        with(|s| s.bars.push((bar, path)));
    }
}

/// "Don't offer here": the file goes on the list in the state folder.
fn decline(path: &Path) {
    let Some(state) = state_dir() else { return };
    if let Err(e) = plan::Declined::new(&state).remember(path) {
        complain("the answer cannot be kept", &e);
    }
}

/// Takes away the bars `keep` says no to.
fn dismiss_where(keep: impl Fn(&Bar) -> bool) {
    let gone = with(|s| {
        let (stay, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut s.bars)
            .into_iter()
            .partition(|(b, _)| keep(b));
        s.bars = stay;
        gone
    })
    .unwrap_or_default();
    for (b, _) in gone {
        b.dismiss();
    }
}

fn dismiss_path(path: &Path) {
    let gone = with(|s| {
        let (stay, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut s.bars)
            .into_iter()
            .partition(|(_, p)| p != path);
        s.bars = stay;
        gone
    })
    .unwrap_or_default();
    for (b, _) in gone {
        b.dismiss();
    }
}

/// The text of the bars on screen (tests).
pub(crate) fn bar_text() -> Vec<String> {
    with(|s| s.bars.iter().flat_map(|(b, _)| b.text()).collect()).unwrap_or_default()
}

/// The restore question is shown: it wins, and a bar of ours goes.
pub(crate) fn restore_asks() {
    dismiss_where(|_| false);
}

/// A window closed: its bar and its entry go.
pub(crate) fn window_closed(key: u64) {
    dismiss_where(|b| !b.is_in(key));
    with(|s| s.watched.retain(|w| w.key != key));
}

/// A layout file is to open, whichever way it was asked for: it counts as
/// offered, and a bar that offers it goes.
pub(crate) fn opened_by_route(file: &Path) {
    with(|s| s.offered.insert(file.to_path_buf()));
    dismiss_path(file);
}

/// A reload: with the setting off the bars go.
pub(crate) fn config_reloaded(config: &crabitty_config::Config) {
    if !config.layouts.offer_project {
        dismiss_where(|_| false);
    }
}

// ------------------------------------------------------------- "Open"

/// Whether a file is being read for "Open" or its trust question shows.
fn busy() -> bool {
    with(|s| s.opening.is_some() || s.asking).unwrap_or(true)
}

/// "Open": the file is read once on a thread of its own.
fn open(key: Option<u64>, path: &Path) {
    if busy() {
        return;
    }
    let Some(folders) = Folders::from_env() else {
        return banner(key, &plan::late_text(path));
    };
    let Some(alive) = Alive::start() else {
        return banner(key, &plan::late_text(path));
    };
    let token = next_token();
    let file = path.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("project-open".to_owned())
        .spawn(move || {
            let _alive = alive;
            let prepared = plan::prepare(&file, &folders, &plan::find_on_path);
            DispatchQueue::main().exec_async(move || read(token, prepared));
        });
    if let Err(e) = spawned {
        complain("the layout file cannot be read", &e);
        return banner(key, &plan::late_text(path));
    }
    with(|s| s.opening = Some((token, key, path.to_path_buf())));
    after(plan::OPEN_LIMIT, move || {
        let late = with(|s| {
            if s.opening.as_ref().is_some_and(|o| o.0 == token) {
                s.opening.take()
            } else {
                None
            }
        })
        .flatten();
        if let Some((_, key, path)) = late {
            banner(key, &plan::late_text(&path));
        }
    });
}

/// What the read found: a banner, the apply, or the question first.
fn read(token: u64, prepared: Prepared) {
    let Some((_, key, _)) = with(|s| {
        if s.opening.as_ref().is_some_and(|o| o.0 == token) {
            s.opening.take()
        } else {
            None
        }
    })
    .flatten() else {
        return;
    };
    match prepared {
        Prepared::Fault { path } => banner(key, &plan::fault_text(&path)),
        Prepared::TrustList { reason } => banner(key, &plan::trust_list_text(&reason)),
        Prepared::Trusted { path, hash } => apply(key, path, hash),
        Prepared::Ask {
            path,
            key: trust,
            summary,
        } => ask(key, path, trust, &summary),
    }
}

/// Hands the file to the apply path, which reads it again and refuses
/// other bytes than `hash`.
fn apply(key: Option<u64>, path: PathBuf, hash: [u8; 32]) {
    super::layouts::request_from_bar(
        ApplyLayout {
            path,
            file_hash: hash,
            user: false,
        },
        key,
    );
}

/// The question before an untrusted file opens: what the file would do,
/// and Cancel (the default) or Trust and Open, which records trust for
/// exactly the bytes that were read and shown, then applies them.
fn ask(key: Option<u64>, path: PathBuf, trust: TrustKey, summary: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    with(|s| s.asking = true);
    let spec = AlertSpec {
        message: plan::TRUST_TITLE.to_owned(),
        informative: format!("{}\n\n{summary}", plan::TRUST_BODY),
        buttons: vec![plan::TRUST_CANCEL.to_owned(), plan::TRUST_OPEN.to_owned()],
        destructive: None,
        tick: None,
        field: None,
    };
    let answer = sys::run_alert(mtm, &spec);
    with(|s| s.asking = false);
    if answer.response - FIRST_BUTTON != 1 {
        return;
    }
    let Some(state) = state_dir() else { return };
    if let Err(reason) = plan::trust(&state, &trust) {
        return banner(key, &plan::not_trusted_text(&reason));
    }
    apply(key, path, trust.file_hash);
}

/// A sentence over the terminal of window `key` (or the window that has
/// the keyboard).
fn banner(key: Option<u64>, text: &str) {
    let target = key
        .filter(|k| window::cell(*k).is_some())
        .or_else(|| window::key_cell().map(|c| c.key));
    if let Some(k) = target {
        window::with_shell(k, |s| {
            s.with_terminal(|t, h| t.show_restore_summary(h, text))
        });
    }
}

/// The apply of a file the bar opened did not open every window.
pub(crate) fn apply_failed(key: Option<u64>, report: &LayoutReport) {
    let mut text = report.message.clone();
    for line in report.details.iter().take(3) {
        text.push(' ');
        text.push_str(line);
    }
    banner(key, &text);
}
