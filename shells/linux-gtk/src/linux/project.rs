//! A project's own layout file, offered in a bar when a window opens
//! inside the project or a shell in the window changes into it; "Open"
//! asks first for a file that is not trusted.
//!
//! Where the file is looked for, the list of files not to offer, what
//! "Open" reads and every sentence are the core's
//! (`crabitty_core::project_layout`). This module is the part that needs
//! the toolkit: which windows are looked for, the threads the look and
//! the read run on, the bar, the dialog, and the hand-over to the apply
//! path of `layouts`, which admits the file again and opens its windows.
//!
//! Nothing opens by itself. A look only asks about names (`lstat`), off
//! the window's thread and after its first frame, and an answer that comes
//! too late is dropped. Nothing of the file is shown before "Open", and
//! then only the summary the command line's trust question shows.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use crabitty_config::Config;
use crabitty_config::layout_trust::TrustKey;
use crabitty_core::instance::layouts::Folders;
use crabitty_core::project_layout::{self as plan, Found, Prepared};
use crabitty_core::{LaunchOptions, Waker};
use crabitty_ipc::{ApplyLayout, LayoutReport};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::app::App;
use super::offer_bar::{Act, OfferBar};
use super::window::Shell;

/// A look under way.
struct Look {
    shell: Weak<Shell>,
    answer: mpsc::Receiver<Option<Found>>,
    token: u64,
}

/// A window a project's layout file may be offered in: one marked when
/// it opened ([`mark`]).
struct Watched {
    shell: Weak<Shell>,
    /// The folder this window's last look started from.
    last: Option<PathBuf>,
    /// The latest folder its shell reported before its first frame.
    early: Option<PathBuf>,
}

/// A bar on screen, and the file it offers.
struct Bar {
    bar: OfferBar,
    path: PathBuf,
}

/// "Open" reading the file.
struct Opening {
    shell: Weak<Shell>,
    path: PathBuf,
    answer: mpsc::Receiver<Prepared>,
    token: u64,
}

/// Threads of looks and reads that may be alive at once. A look or a read
/// that did not answer in time leaves its thread behind, because a folder
/// that does not answer cannot be interrupted; with this many behind,
/// nothing more is started, so windows opened in such a folder do not
/// gather threads.
const MAX_THREADS: usize = 4;

/// One thread of a look or a read, counted while it is alive.
struct Alive(Arc<AtomicUsize>);

impl Alive {
    /// Counts one more thread, unless [`MAX_THREADS`] are alive.
    fn start(count: &Arc<AtomicUsize>) -> Option<Self> {
        // Only the main thread adds, so the check and the add do not race.
        if count.load(Ordering::Relaxed) >= MAX_THREADS {
            return None;
        }
        count.fetch_add(1, Ordering::Relaxed);
        Some(Self(count.clone()))
    }
}

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The process's part of project layout files (one per [`App`]).
#[derive(Default)]
pub(crate) struct State {
    /// The threads of looks and reads that are alive.
    threads: Arc<AtomicUsize>,
    /// Windows to look for once their first frame is on screen.
    waiting: RefCell<Vec<Weak<Shell>>>,
    /// Windows to look for when their shell reports another folder.
    watched: RefCell<Vec<Watched>>,
    looks: RefCell<Vec<Look>>,
    /// The files offered in this process: each is offered once.
    offered: RefCell<HashSet<PathBuf>>,
    bars: RefCell<Vec<Bar>>,
    opening: RefCell<Option<Opening>>,
    dialog: RefCell<Option<gtk4::Window>>,
    token: Cell<u64>,
    /// Looks started, and looks that ended (with an answer, without one,
    /// or given up), for the smoke test.
    started: Cell<u32>,
    ended: Cell<u32>,
}

impl State {
    fn next_token(&self) -> u64 {
        let token = self.token.get() + 1;
        self.token.set(token);
        token
    }

    /// Looks started and looks ended in this process.
    pub(crate) fn looks(&self) -> (u32, u32) {
        (self.started.get(), self.ended.get())
    }

    /// The trust dialog, while it shows.
    pub(crate) fn dialog(&self) -> Option<gtk4::Window> {
        self.dialog.borrow().clone()
    }
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("bars", &self.bars.borrow().len())
            .finish_non_exhaustive()
    }
}

/// One line on standard error.
fn complain(what: &str, why: &dyn std::fmt::Display) {
    eprintln!("{}: {what}: {why}", crabitty_brand::BINARY_NAME);
}

/// The user's state folder.
fn state_dir() -> Option<PathBuf> {
    crabitty_config::dirs::AppDirs::from_env().map(|d| d.state)
}

/// The home folder.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Whether the setting offers project layout files now.
fn offers(app: &App) -> bool {
    app.config_in_force()
        .is_some_and(|c| c.layouts.offer_project)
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

/// `shell` is an ordinary new window the person opened: it is looked for
/// once its first frame is on screen, and again whenever its shell reports
/// another folder.
pub(crate) fn mark(app: &App, shell: &Rc<Shell>) {
    app.project.waiting.borrow_mut().push(Rc::downgrade(shell));
    app.project.watched.borrow_mut().push(Watched {
        shell: Rc::downgrade(shell),
        last: None,
        early: None,
    });
}

/// Runs `f` on the entry of `shell` among the windows that are looked
/// for; `None` for a window that is not one of them.
fn with_watched<R>(app: &App, shell: &Rc<Shell>, f: impl FnOnce(&mut Watched) -> R) -> Option<R> {
    let mut watched = app.project.watched.try_borrow_mut().ok()?;
    watched
        .iter_mut()
        .find(|w| w.shell.upgrade().is_some_and(|s| Rc::ptr_eq(&s, shell)))
        .map(f)
}

/// The first frame of `shell` is on screen: a window that was marked is
/// looked for from a fresh turn of the main loop.
pub(crate) fn first_frame(app: &Rc<App>, shell: &Rc<Shell>) {
    let marked = {
        let mut waiting = app.project.waiting.borrow_mut();
        let marked = waiting
            .iter()
            .any(|w| w.upgrade().is_some_and(|s| Rc::ptr_eq(&s, shell)));
        waiting.retain(|w| w.upgrade().is_some_and(|s| !Rc::ptr_eq(&s, shell)));
        marked
    };
    if !marked {
        return;
    }
    let (app, shell) = (Rc::downgrade(app), Rc::downgrade(shell));
    glib::idle_add_local_once(move || {
        if let (Some(app), Some(shell)) = (app.upgrade(), shell.upgrade()) {
            first_look(&app, &shell);
        }
    });
}

/// The shell of `shell` reported `folder`, another folder than before. A
/// window that is looked for is looked for again from there; before its
/// first frame the folder waits for the look that follows it.
pub(crate) fn folder_changed(app: &Rc<App>, shell: &Rc<Shell>, folder: PathBuf) {
    let before_first_frame = app
        .project
        .waiting
        .borrow()
        .iter()
        .any(|w| w.upgrade().is_some_and(|s| Rc::ptr_eq(&s, shell)));
    let now = with_watched(app, shell, |w| {
        if before_first_frame {
            w.early = Some(folder.clone());
            false
        } else {
            true
        }
    });
    if now == Some(true) {
        start_look(app, shell, folder);
    }
}

// ------------------------------------------------------------ the look

/// The look of a window that has just opened: from the folder of its
/// first pane of the first tab, the kernel's name of its program's folder
/// (`/proc`), which touches no file of the project. Then from a folder
/// its shell reported before the first frame, if that is another.
fn first_look(app: &Rc<App>, shell: &Rc<Shell>) {
    let folder = shell
        .with_term(|t, _| {
            let tab = t.tabs().into_iter().next()?;
            let pane = t.tab_panes(tab).into_iter().next()?;
            t.pane_by_id(pane)?.process_cwd()
        })
        .flatten();
    if let Some(folder) = folder {
        start_look(app, shell, folder);
    }
    if let Some(early) = with_watched(app, shell, |w| w.early.take()).flatten() {
        start_look(app, shell, early);
    }
}

/// Starts a look for `shell` from `folder` on a thread of its own, for
/// the window that opened and for a folder its shell reported. Nothing
/// happens with the setting off, while the restore question shows or a
/// restore runs, for a session window, when this window's last look
/// started from the same folder, or with [`MAX_THREADS`] threads alive.
fn start_look(app: &Rc<App>, shell: &Rc<Shell>, folder: PathBuf) {
    if !offers(app) || app.restore.busy() {
        return;
    }
    let session = shell.with_term(|t, _| t.is_session() || t.is_guest());
    if session != Some(false) {
        return;
    }
    if with_watched(app, shell, |w| w.last.as_ref() == Some(&folder)) == Some(true) {
        return;
    }
    let (Some(home), Some(state)) = (home_dir(), state_dir()) else {
        return;
    };
    // Earlier looks that never answered: this look is dropped.
    let Some(alive) = Alive::start(&app.project.threads) else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let waker = app.waker.clone();
    let start = folder.clone();
    let thread = std::thread::Builder::new()
        .name("project-look".to_owned())
        .spawn(move || {
            let _alive = alive;
            let _ = tx.send(plan::look(&start, &home, &state));
            Waker::wake(&*waker);
        });
    if let Err(e) = thread {
        complain("the folder cannot be looked at", &e);
        return;
    }
    with_watched(app, shell, |w| w.last = Some(folder));
    let st = &app.project;
    let token = st.next_token();
    st.started.set(st.started.get() + 1);
    st.looks.borrow_mut().push(Look {
        shell: Rc::downgrade(shell),
        answer: rx,
        token,
    });
    // A look that takes longer gives no offer; its thread is left to
    // finish, and its answer goes nowhere.
    let weak = Rc::downgrade(app);
    glib::timeout_add_local_once(plan::LOOK_LIMIT, move || {
        let Some(app) = weak.upgrade() else { return };
        let st = &app.project;
        let mut looks = st.looks.borrow_mut();
        let before = looks.len();
        looks.retain(|l| l.token != token);
        if looks.len() != before {
            st.ended.set(st.ended.get() + 1);
        }
    });
}

/// A wake: a look or a read may have answered.
pub(crate) fn on_wake(app: &Rc<App>) {
    let st = &app.project;
    let answered: Vec<(Weak<Shell>, Option<Found>)> = {
        let Ok(mut looks) = st.looks.try_borrow_mut() else {
            return;
        };
        let mut out = Vec::new();
        looks.retain(|l| match l.answer.try_recv() {
            Ok(found) => {
                out.push((l.shell.clone(), found));
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
            Err(mpsc::TryRecvError::Disconnected) => {
                out.push((l.shell.clone(), None));
                false
            }
        });
        out
    };
    for (shell, found) in answered {
        st.ended.set(st.ended.get() + 1);
        if let (Some(shell), Some(found)) = (shell.upgrade(), found) {
            offer(app, &shell, found);
        }
    }
    let read = {
        let Ok(mut opening) = st.opening.try_borrow_mut() else {
            return;
        };
        let got = match opening.as_ref().map(|o| o.answer.try_recv()) {
            None | Some(Err(mpsc::TryRecvError::Empty)) => None,
            Some(Ok(prepared)) => Some(Some(prepared)),
            Some(Err(mpsc::TryRecvError::Disconnected)) => Some(None),
        };
        got.and_then(|p| opening.take().map(|o| (o, p)))
    };
    if let Some((opening, prepared)) = read {
        let shell = opening.shell.upgrade();
        match prepared {
            Some(prepared) => opened(app, shell, prepared),
            None => banner(app, shell, &plan::late_text(&opening.path)),
        }
    }
}

// ------------------------------------------------------------- the bar

/// Shows the bar for `found` in `shell`, unless the setting was turned
/// off, the restore question or a restore came first, or the file was
/// offered in this process before.
fn offer(app: &Rc<App>, shell: &Rc<Shell>, found: Found) {
    let st = &app.project;
    if !offers(app) || app.restore.busy() {
        return;
    }
    if !st.offered.borrow_mut().insert(found.path.clone()) {
        return;
    }
    dismiss_in(app, shell);
    let lines = [plan::offer_title(&found.shown), plan::OFFER_BODY.to_owned()];
    let path = found.path;
    let open: Act = {
        let path = path.clone();
        Rc::new(move |app: &Rc<App>, shell: Option<Rc<Shell>>| {
            // One file at a time: while another file is read or asked
            // about, this bar stays and "Open" can be chosen again.
            if busy(app) {
                return;
            }
            dismiss_path(app, &path);
            open(app, shell.as_ref(), &path);
        })
    };
    let later: Act = {
        let path = path.clone();
        Rc::new(move |app: &Rc<App>, _: Option<Rc<Shell>>| dismiss_path(app, &path))
    };
    let never: Act = {
        let path = path.clone();
        Rc::new(move |app: &Rc<App>, _: Option<Rc<Shell>>| {
            dismiss_path(app, &path);
            decline(&path);
        })
    };
    let bar = OfferBar::show(
        app,
        shell,
        &lines,
        vec![
            (plan::OFFER_OPEN, open),
            (plan::OFFER_LATER, later),
            (plan::OFFER_NEVER, never),
        ],
    );
    st.bars.borrow_mut().push(Bar { bar, path });
}

/// "Don't offer here": the file goes on the list in the state folder.
fn decline(path: &std::path::Path) {
    let Some(state) = state_dir() else { return };
    if let Err(e) = plan::Declined::new(&state).remember(path) {
        complain("the answer cannot be kept", &e);
    }
}

/// Takes away the bars `keep` says no to.
fn dismiss_where(app: &App, keep: impl Fn(&Bar) -> bool) {
    let gone: Vec<Bar> = {
        let Ok(mut bars) = app.project.bars.try_borrow_mut() else {
            return;
        };
        let (stay, gone): (Vec<Bar>, Vec<Bar>) =
            std::mem::take(&mut *bars).into_iter().partition(&keep);
        *bars = stay;
        gone
    };
    for b in gone {
        b.bar.dismiss();
    }
}

fn dismiss_path(app: &App, path: &Path) {
    dismiss_where(app, |b| b.path != path);
}

fn dismiss_in(app: &App, shell: &Rc<Shell>) {
    dismiss_where(app, |b| !b.bar.is_in(shell));
}

/// The restore question is shown: it wins, and a bar of ours goes.
pub(crate) fn restore_asks(app: &App) {
    dismiss_where(app, |_| false);
}

/// A window closed: its bar goes with it.
pub(crate) fn window_closed(app: &App, shell: &Rc<Shell>) {
    dismiss_in(app, shell);
    app.project
        .waiting
        .borrow_mut()
        .retain(|w| w.upgrade().is_some_and(|s| !Rc::ptr_eq(&s, shell)));
    app.project
        .watched
        .borrow_mut()
        .retain(|w| w.shell.upgrade().is_some_and(|s| !Rc::ptr_eq(&s, shell)));
}

/// A layout file is to open, whichever way it was asked for: it counts as
/// offered in this process, and a bar that offers it goes.
pub(crate) fn opened_by_route(app: &App, file: &Path) {
    if let Ok(mut offered) = app.project.offered.try_borrow_mut() {
        offered.insert(file.to_path_buf());
    }
    dismiss_path(app, file);
}

/// A reload brought `config`: with the setting off the bars go.
pub(crate) fn config_reloaded(app: &App, config: &Config) {
    if !config.layouts.offer_project {
        dismiss_where(app, |_| false);
    }
}

/// The main loop ended: nothing shows any more.
pub(crate) fn stop(app: &App) {
    dismiss_where(app, |_| false);
    app.project.looks.borrow_mut().clear();
    app.project.opening.borrow_mut().take();
    let dialog = app.project.dialog.borrow_mut().take();
    if let Some(d) = dialog {
        d.destroy();
    }
}

// ------------------------------------------------------------- "Open"

/// Whether a file is being read for "Open" or its trust question shows.
fn busy(app: &App) -> bool {
    let st = &app.project;
    st.opening.try_borrow().map_or(true, |o| o.is_some())
        || st.dialog.try_borrow().map_or(true, |d| d.is_some())
}

/// "Open": the file is read once on a thread of its own; what follows
/// comes with a wake ([`opened`]). One file at a time.
fn open(app: &Rc<App>, shell: Option<&Rc<Shell>>, path: &std::path::Path) {
    let st = &app.project;
    if busy(app) {
        return;
    }
    let Some(folders) = Folders::from_env() else {
        return banner(app, shell.cloned(), &plan::late_text(path));
    };
    // Earlier reads or looks that never answered: this one would not
    // either.
    let Some(alive) = Alive::start(&st.threads) else {
        return banner(app, shell.cloned(), &plan::late_text(path));
    };
    let (tx, rx) = mpsc::channel();
    let waker = app.waker.clone();
    let file = path.to_path_buf();
    let thread = std::thread::Builder::new()
        .name("project-open".to_owned())
        .spawn(move || {
            let _alive = alive;
            let _ = tx.send(plan::prepare(&file, &folders, &plan::find_on_path));
            Waker::wake(&*waker);
        });
    if let Err(e) = thread {
        complain("the layout file cannot be read", &e);
        return banner(app, shell.cloned(), &plan::late_text(path));
    }
    let token = st.next_token();
    *st.opening.borrow_mut() = Some(Opening {
        shell: shell.map_or_else(Weak::new, Rc::downgrade),
        path: path.to_path_buf(),
        answer: rx,
        token,
    });
    let weak = Rc::downgrade(app);
    glib::timeout_add_local_once(plan::OPEN_LIMIT, move || {
        let Some(app) = weak.upgrade() else { return };
        let late = {
            let mut opening = app.project.opening.borrow_mut();
            if opening.as_ref().is_some_and(|o| o.token == token) {
                opening.take()
            } else {
                None
            }
        };
        if let Some(o) = late {
            banner(&app, o.shell.upgrade(), &plan::late_text(&o.path));
        }
    });
}

/// What the read found: a banner, the apply, or the dialog first.
fn opened(app: &Rc<App>, shell: Option<Rc<Shell>>, prepared: Prepared) {
    match prepared {
        Prepared::Fault { path } => banner(app, shell, &plan::fault_text(&path)),
        Prepared::TrustList { reason } => banner(app, shell, &plan::trust_list_text(&reason)),
        Prepared::Trusted { path, hash } => apply(app, shell.as_ref(), path, hash),
        Prepared::Ask { path, key, summary } => ask(app, shell, path, key, &summary),
    }
}

/// Hands the file to the apply path, which reads it again and refuses
/// other bytes than `hash`.
fn apply(app: &Rc<App>, shell: Option<&Rc<Shell>>, path: PathBuf, hash: [u8; 32]) {
    let request = ApplyLayout {
        path,
        file_hash: hash,
        user: false,
    };
    super::layouts::request_from_bar(app, request, shell);
}

/// The dialog before an untrusted file opens. "Trust and Open" records
/// trust for exactly the bytes that were read and shown, then applies
/// them.
fn ask(app: &Rc<App>, shell: Option<Rc<Shell>>, path: PathBuf, key: TrustKey, summary: &str) {
    let parent = shell
        .clone()
        .or_else(|| app.most_recent())
        .or_else(|| app.shells().into_iter().next());
    let Some(parent) = parent else { return };
    let weak = Rc::downgrade(app);
    let shell_weak = shell.as_ref().map_or_else(Weak::new, Rc::downgrade);
    let answer = Box::new(move |trusted: bool| {
        let Some(app) = weak.upgrade() else { return };
        app.project.dialog.borrow_mut().take();
        if !trusted {
            return;
        }
        let shell = shell_weak.upgrade();
        let Some(state) = state_dir() else { return };
        if let Err(reason) = plan::trust(&state, &key) {
            return banner(&app, shell, &plan::not_trusted_text(&reason));
        }
        apply(&app, shell.as_ref(), path, key.file_hash);
    });
    let dialog = trust_dialog(&parent.window, summary, answer);
    *app.project.dialog.borrow_mut() = Some(dialog);
}

/// A sentence over the terminal of `shell` (or the most recent window).
fn banner(app: &Rc<App>, shell: Option<Rc<Shell>>, text: &str) {
    let target = shell
        .or_else(|| app.most_recent())
        .or_else(|| app.shells().into_iter().next());
    if let Some(s) = target {
        s.with_term(|t, host| t.show_restore_summary(host, text));
    }
}

/// The apply of a file the bar opened did not open every window: its
/// sentence, and the first lines of its details, over the window.
pub(crate) fn apply_failed(app: &Rc<App>, shell: Option<Rc<Shell>>, report: &LayoutReport) {
    let mut text = report.message.clone();
    for line in report.details.iter().take(3) {
        text.push(' ');
        text.push_str(line);
    }
    banner(app, shell, &text);
}

// ------------------------------------------------------------ the dialog

/// Gets the dialog's answer: `true` for Trust and Open.
type TrustAnswer = Box<dyn FnOnce(bool)>;

/// Shows the trust question over `parent`: what the file would do, in a
/// scrolling monospace view, and Cancel (the default, with the focus) and
/// Trust and Open. Escape, the window's close button and Enter anywhere
/// are Cancel. `answer` gets `true` only from the Trust and Open button.
fn trust_dialog(parent: &gtk4::Window, summary: &str, answer: TrustAnswer) -> gtk4::Window {
    let window = gtk4::Window::builder()
        .title(plan::TRUST_TITLE)
        .modal(true)
        .default_width(720)
        .default_height(480)
        .transient_for(parent)
        .destroy_with_parent(true)
        .build();
    window.set_widget_name("project-trust");
    super::window_style::adopt(None, &window);

    let col = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    col.set_margin_top(20);
    col.set_margin_bottom(18);
    col.set_margin_start(20);
    col.set_margin_end(20);
    let heading = gtk4::Label::new(Some(plan::TRUST_TITLE));
    heading.set_xalign(0.0);
    heading.add_css_class("title-3");
    col.append(&heading);
    let body = gtk4::Label::new(Some(plan::TRUST_BODY));
    body.set_xalign(0.0);
    body.set_wrap(true);
    col.append(&body);

    // Plain text in a buffer: nothing in it is read as markup.
    let view = gtk4::TextView::new();
    view.set_widget_name("project-trust-summary");
    view.set_editable(false);
    view.set_cursor_visible(false);
    view.set_monospace(true);
    view.set_wrap_mode(gtk4::WrapMode::None);
    view.buffer().set_text(summary);
    let scroll = gtk4::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_hexpand(true);
    scroll.set_child(Some(&view));
    col.append(&scroll);

    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    buttons.set_margin_top(8);
    let cancel = gtk4::Button::with_label(plan::TRUST_CANCEL);
    cancel.set_widget_name("project-trust-cancel");
    let trust = gtk4::Button::with_label(plan::TRUST_OPEN);
    trust.set_widget_name("project-trust-open");
    trust.add_css_class("destructive-action");
    buttons.append(&cancel);
    buttons.append(&trust);
    col.append(&buttons);
    window.set_child(Some(&col));
    window.set_default_widget(Some(&cancel));

    let slot: Rc<Cell<Option<TrustAnswer>>> = Rc::new(Cell::new(Some(answer)));
    let finish = {
        let (slot, window) = (slot.clone(), window.clone());
        move |trusted: bool| {
            if let Some(f) = slot.take() {
                // From a fresh turn: the dialog closes first.
                glib::idle_add_local_once(move || f(trusted));
            }
            window.close();
        }
    };
    {
        let f = finish.clone();
        cancel.connect_clicked(move |_| f(false));
    }
    {
        let f = finish.clone();
        trust.connect_clicked(move |_| f(true));
    }
    // Enter never trusts, whichever widget has the focus: it is caught
    // before any widget sees it.
    let keys = gtk4::EventControllerKey::new();
    keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let f = finish.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        if matches!(
            key,
            gdk::Key::Escape | gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter
        ) {
            f(false);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(keys);
    // A dialog that goes with its parent window gets no close request:
    // that is Cancel too, and the next "Open" is not held up by it.
    {
        let slot = slot.clone();
        window.connect_destroy(move |_| {
            if let Some(f) = slot.take() {
                glib::idle_add_local_once(move || f(false));
            }
        });
    }
    window.connect_close_request(move |_| {
        if let Some(f) = slot.take() {
            glib::idle_add_local_once(move || f(false));
        }
        glib::Propagation::Proceed
    });
    window.present();
    cancel.grab_focus();
    window
}
