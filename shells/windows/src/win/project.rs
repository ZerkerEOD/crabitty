//! A project's own layout file, offered in a bar when a window opens
//! inside the project or a shell in the window changes into it; "Open"
//! asks first for a file that is not trusted. It follows the GTK and macOS
//! shells' offer.
//!
//! Where the file is looked for, the list of files not to offer, what
//! "Open" reads and every sentence are the core's
//! (`crabitty_core::project_layout`). This module decides which windows
//! are looked for, runs the look and the read on threads of their own,
//! shows the bar (`offer`) and the trust question (a dialog the window
//! asks, outside the process's own work), and hands an opened file to the
//! apply path (`layouts`), which admits it again.
//!
//! Nothing opens by itself. A look only asks about names, off the UI
//! thread and after the window's first frame; an answer that comes after
//! [`plan::LOOK_LIMIT`] is dropped. Nothing of the file is shown before
//! "Open", and then only the summary the command line's trust question
//! shows.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crabitty_config::layout_trust::TrustKey;
use crabitty_core::LaunchOptions;
use crabitty_core::instance::layouts::Folders;
use crabitty_core::layout::WindowId;
use crabitty_core::project_layout::{self as plan, Found, Prepared};
use crabitty_ipc::{ApplyLayout, LayoutReport};

use super::app::App;
use super::offer::{self, Act};

/// Looks and reads alive at once at most; more are dropped.
const MAX_THREADS: usize = 4;

/// A window a project's layout file may be offered in.
struct Watched {
    id: WindowId,
    /// The folder its last look started from.
    last: Option<PathBuf>,
    /// Folders its shell reported before its first frame.
    early: Option<PathBuf>,
    /// Its first frame is on screen.
    shown: bool,
    /// A session window whose first look waits for its first layout.
    first_pending: bool,
}

/// A trust question that waits for its window's answer.
struct Asking {
    token: u64,
    id: Option<WindowId>,
    /// The window that shows the question.
    asker: WindowId,
    path: PathBuf,
    key: TrustKey,
}

#[derive(Default)]
struct State {
    watched: Vec<Watched>,
    /// Bars on screen, with the file each offers.
    bars: Vec<(u64, PathBuf)>,
    offered: HashSet<PathBuf>,
    /// The tokens of the looks under way.
    looks: Vec<u64>,
    /// "Open" reading a file: its token, its window and its path.
    opening: Option<(u64, Option<WindowId>, PathBuf)>,
    asking: Option<Asking>,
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
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Whether the setting offers project layout files now.
fn offers(app: &App) -> bool {
    app.config_now().is_some_and(|c| c.layouts.offer_project)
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

/// Window `id` is an ordinary new window the person opened: it is looked
/// for once its first frame is on screen, and again whenever its shell
/// reports another folder.
pub(crate) fn mark(id: WindowId) {
    with(|s| {
        s.watched.push(Watched {
            id,
            last: None,
            early: None,
            shown: false,
            first_pending: false,
        });
    });
}

/// The first frame of window `id` is on screen.
pub(crate) fn first_frame(app: &mut App, id: WindowId) {
    let marked = with(|s| {
        s.watched
            .iter_mut()
            .find(|w| w.id == id && !w.shown)
            .map(|w| w.shown = true)
            .is_some()
    })
    .unwrap_or(false);
    if marked {
        app.soon(move |app| first_look(app, id));
    }
}

/// Window `id` woke with `folders` its shell reported, and `laid_out`
/// when a session window got its first layout.
pub(crate) fn window_woke(app: &mut App, id: WindowId, folders: Vec<PathBuf>, laid_out: bool) {
    let watched = with(|s| s.watched.iter().any(|w| w.id == id)).unwrap_or(false);
    if !watched {
        return;
    }
    for folder in folders {
        folder_changed(app, id, folder);
    }
    let pending =
        with(|s| s.watched.iter().any(|w| w.id == id && w.first_pending)).unwrap_or(false);
    if pending && laid_out {
        with(|s| {
            if let Some(w) = s.watched.iter_mut().find(|w| w.id == id) {
                w.first_pending = false;
            }
        });
        app.soon(move |app| first_look(app, id));
    }
}

/// The shell of window `id` reported `folder`: looked for again from
/// there; before the window's first frame the folder waits.
fn folder_changed(app: &mut App, id: WindowId, folder: PathBuf) {
    let now = with(|s| {
        let w = s.watched.iter_mut().find(|w| w.id == id)?;
        if w.shown {
            Some(true)
        } else {
            w.early = Some(folder.clone());
            Some(false)
        }
    })
    .flatten();
    if now == Some(true) {
        start_look(app, id, LookFrom::Folder(folder));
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
fn first_look(app: &mut App, id: WindowId) {
    let from = app
        .with_terminal(id, |t, _| {
            let tab = t.tabs().into_iter().next()?;
            let pane = t.tab_panes(tab).into_iter().next()?;
            if !t.is_session() {
                return t.pane_by_id(pane)?.process_cwd().map(LookFrom::Folder);
            }
            t.session_size()?;
            Some(LookFrom::Service(t.pane_folder_reader(pane)))
        })
        .flatten();
    let waiting = app
        .with_terminal(id, |t, _| t.is_session() && t.session_size().is_none())
        .unwrap_or(false);
    if waiting {
        with(|s| {
            if let Some(w) = s.watched.iter_mut().find(|w| w.id == id) {
                w.first_pending = true;
            }
        });
        return;
    }
    if let Some(from) = from {
        start_look(app, id, from);
    }
    let early = with(|s| {
        s.watched
            .iter_mut()
            .find(|w| w.id == id)
            .and_then(|w| w.early.take())
    })
    .flatten();
    if let Some(early) = early {
        start_look(app, id, LookFrom::Folder(early));
    }
}

/// Starts a look for window `id` on a thread of its own. Nothing happens
/// with the setting off, while the restore question shows or a restore
/// runs, for a window on a session of another host, when this window's
/// last look started from the same folder, or with too many threads alive.
fn start_look(app: &mut App, id: WindowId, from: LookFrom) {
    if !offers(app) || super::restore::busy() {
        return;
    }
    let ours = app.with_terminal(id, |t, _| !t.is_session() || t.session_of_this_machine());
    if ours != Some(true) {
        return;
    }
    if let LookFrom::Folder(folder) = &from {
        let same = with(|s| {
            s.watched
                .iter()
                .any(|w| w.id == id && w.last.as_ref() == Some(folder))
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
    let mail = app.mailbox();
    let spawned = std::thread::Builder::new()
        .name("project-look".to_owned())
        .spawn(move || {
            let _alive = alive;
            let start = start.map_or_else(|p| p.read(), Some);
            let found = start.and_then(|start| plan::look(&start, &home, &state));
            mail.send(move |app| looked(app, id, token, found));
        });
    if let Err(e) = spawned {
        complain("the folder cannot be looked at", &e);
        return;
    }
    with(|s| {
        if let (Some(folder), Some(w)) = (last, s.watched.iter_mut().find(|w| w.id == id)) {
            w.last = Some(folder);
        }
        s.looks.push(token);
    });
    // A look that takes longer gives no offer.
    app.after(plan::LOOK_LIMIT, move |_| {
        with(|s| s.looks.retain(|t| *t != token));
    });
}

/// A look answered.
fn looked(app: &mut App, id: WindowId, token: u64, found: Option<Found>) {
    let in_time = with(|s| {
        let before = s.looks.len();
        s.looks.retain(|t| *t != token);
        s.looks.len() != before
    })
    .unwrap_or(false);
    if let (true, Some(found)) = (in_time, found)
        && app.window_ids().contains(&id)
    {
        offer_file(app, id, found);
    }
}

// ------------------------------------------------------------- the bar

/// Shows the bar for `found` over window `id`, unless the setting was
/// turned off, the restore question or a restore came first, or the file
/// was offered in this process before.
fn offer_file(app: &mut App, id: WindowId, found: Found) {
    if !offers(app) || super::restore::busy() {
        return;
    }
    let fresh = with(|s| s.offered.insert(found.path.clone())).unwrap_or(false);
    if !fresh {
        return;
    }
    dismiss_where(app, |a, b| offer::owner(a, b) != Some(id));
    let lines = crate::offer_bar::project_lines(&found.shown);
    let path = found.path;
    let open_act: Act = {
        let path = path.clone();
        Rc::new(move |app: &mut App, shown: Option<WindowId>| {
            if busy() {
                return;
            }
            dismiss_path(app, &path);
            open(app, shown, &path);
        })
    };
    let later: Act = {
        let path = path.clone();
        Rc::new(move |app: &mut App, _| dismiss_path(app, &path))
    };
    let never: Act = {
        let path = path.clone();
        Rc::new(move |app: &mut App, _| {
            dismiss_path(app, &path);
            decline(&path);
        })
    };
    let bar = offer::show(
        app,
        id,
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
fn dismiss_where(app: &mut App, keep: impl Fn(&App, u64) -> bool) {
    let all = with(|s| std::mem::take(&mut s.bars)).unwrap_or_default();
    let (stay, gone): (Vec<_>, Vec<_>) = all.into_iter().partition(|(b, _)| keep(app, *b));
    with(|s| s.bars = stay);
    for (b, _) in gone {
        offer::dismiss(app, b);
    }
}

fn dismiss_path(app: &mut App, path: &Path) {
    let path = path.to_path_buf();
    let all = with(|s| std::mem::take(&mut s.bars)).unwrap_or_default();
    let (stay, gone): (Vec<_>, Vec<_>) = all.into_iter().partition(|(_, p)| *p != path);
    with(|s| s.bars = stay);
    for (b, _) in gone {
        offer::dismiss(app, b);
    }
}

/// The restore question is shown: it wins, and a bar of ours goes.
pub(crate) fn restore_asks(app: &mut App) {
    dismiss_where(app, |_, _| false);
}

/// A window closed: its bar and its entry go, and a trust question it was
/// to show (which then never answers).
pub(crate) fn window_closed(app: &mut App, id: WindowId) {
    dismiss_where(app, |a, b| offer::owner(a, b).is_some_and(|o| o != id));
    with(|s| {
        s.watched.retain(|w| w.id != id);
        if s.asking.as_ref().is_some_and(|a| a.asker == id) {
            s.asking = None;
        }
    });
}

/// A layout file is to open, whichever way it was asked for: it counts as
/// offered, and a bar that offers it goes.
pub(crate) fn opened_by_route(app: &mut App, file: &Path) {
    with(|s| s.offered.insert(file.to_path_buf()));
    dismiss_path(app, file);
}

/// A reload: with the setting off the bars go.
pub(crate) fn config_reloaded(app: &mut App, config: &crabitty_config::Config) {
    if !config.layouts.offer_project {
        dismiss_where(app, |_, _| false);
    }
}

// ------------------------------------------------------------- "Open"

/// Whether a file is being read for "Open" or its trust question shows.
fn busy() -> bool {
    with(|s| s.opening.is_some() || s.asking.is_some()).unwrap_or(true)
}

/// "Open": the file is read once on a thread of its own.
fn open(app: &mut App, id: Option<WindowId>, path: &Path) {
    if busy() {
        return;
    }
    let Some(folders) = Folders::from_env() else {
        return banner(app, id, &plan::late_text(path));
    };
    let Some(alive) = Alive::start() else {
        return banner(app, id, &plan::late_text(path));
    };
    let token = next_token();
    let file = path.to_path_buf();
    let mail = app.mailbox();
    let spawned = std::thread::Builder::new()
        .name("project-open".to_owned())
        .spawn(move || {
            let _alive = alive;
            let prepared = plan::prepare(&file, &folders, &plan::find_on_path);
            mail.send(move |app| read(app, token, prepared));
        });
    if let Err(e) = spawned {
        complain("the layout file cannot be read", &e);
        return banner(app, id, &plan::late_text(path));
    }
    with(|s| s.opening = Some((token, id, path.to_path_buf())));
    app.after(plan::OPEN_LIMIT, move |app| {
        let late = with(|s| {
            if s.opening.as_ref().is_some_and(|o| o.0 == token) {
                s.opening.take()
            } else {
                None
            }
        })
        .flatten();
        if let Some((_, id, path)) = late {
            banner(app, id, &plan::late_text(&path));
        }
    });
}

/// What the read found: a banner, the apply, or the question first.
fn read(app: &mut App, token: u64, prepared: Prepared) {
    let Some((_, id, _)) = with(|s| {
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
        Prepared::Fault { path } => banner(app, id, &plan::fault_text(&path)),
        Prepared::TrustList { reason } => banner(app, id, &plan::trust_list_text(&reason)),
        Prepared::Trusted { path, hash } => apply(app, id, path, hash),
        Prepared::Ask {
            path,
            key: trust,
            summary,
        } => ask(app, id, path, trust, &summary),
    }
}

/// Hands the file to the apply path, which reads it again and refuses
/// other bytes than `hash`.
fn apply(app: &mut App, id: Option<WindowId>, path: PathBuf, hash: [u8; 32]) {
    super::layouts::request_from_bar(
        app,
        ApplyLayout {
            path,
            file_hash: hash,
            user: false,
        },
        id,
    );
}

/// The question before an untrusted file opens: what the file would do,
/// and Cancel or Trust and Open, which records trust for exactly the bytes
/// that were read and shown, then applies them. The dialog is modal, so
/// the window that showed the bar (or the most recent one) asks it from a
/// message of its own; the answer comes back in [`trust_answered`].
fn ask(app: &mut App, id: Option<WindowId>, path: PathBuf, trust: TrustKey, summary: &str) {
    let asker = id
        .filter(|i| app.window_ids().contains(i))
        .or_else(|| app.recent_id());
    let Some(asker) = asker else { return };
    let token = next_token();
    with(|s| {
        s.asking = Some(Asking {
            token,
            id,
            asker,
            path,
            key: trust,
        });
    });
    let detail = format!("{}\n\n{summary}", plan::TRUST_BODY);
    let asked = app.window(asker).and_then(|w| {
        let hwnd = w.hwnd;
        w.with(|s, _| s.ask_trust(hwnd, token, plan::TRUST_TITLE, &detail, plan::TRUST_OPEN))
    });
    if asked.is_none() {
        with(|s| s.asking = None);
    }
}

/// The answer to the trust question `token`.
pub(crate) fn trust_answered(app: &mut App, token: u64, yes: bool) {
    let Some(asking) = with(|s| s.asking.take_if(|a| a.token == token)).flatten() else {
        return;
    };
    if !yes {
        return;
    }
    let Some(state) = state_dir() else { return };
    if let Err(reason) = plan::trust(&state, &asking.key) {
        return banner(app, asking.id, &plan::not_trusted_text(&reason));
    }
    let hash = asking.key.file_hash;
    apply(app, asking.id, asking.path, hash);
}

/// A sentence over the terminal of window `id` (or the most recent one).
fn banner(app: &mut App, id: Option<WindowId>, text: &str) {
    let target = id
        .filter(|i| app.window_ids().contains(i))
        .or_else(|| app.recent_id());
    if let Some(k) = target {
        app.with_terminal(k, |t, h| t.show_restore_summary(h, text));
    }
}

/// The apply of a file the bar opened did not open every window.
pub(crate) fn apply_failed(app: &mut App, id: Option<WindowId>, report: &LayoutReport) {
    let mut text = report.message.clone();
    for line in report.details.iter().take(3) {
        text.push(' ');
        text.push_str(line);
    }
    banner(app, id, &text);
}
