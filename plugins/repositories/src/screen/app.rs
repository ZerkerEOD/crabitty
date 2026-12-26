//! The screen's state and what every key and press does to it. Nothing here
//! reads a repository, starts a program or draws: input goes in, effects
//! come out ([`App::take_effects`]) and the loop carries them out.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::shown_time::ShownZone;
use crabitty_tui::app::prompt::{EditOutcome, LineEdit};
use crabitty_tui::{CellRect, OuterInput};
use crabitty_vt_core::input::{
    Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, MouseButton, MouseEvent, MouseEventKind,
    NamedKey,
};

use super::draw::{self, Areas};
use super::open::{Place, Places, What};
use super::request::Back;
use super::rows::{self, Filter, Row};
use super::spelling::Wanted;
use super::text;
use super::view_state::{Sort, ViewState};
use crate::model::{Activity, Details, Node, NodeId, NodeKind, ReadState, Shared, SourceState};
use crate::settings::{EditError, Settings};

/// How long a message stays in the foot line.
pub const MESSAGE_TIME: Duration = Duration::from_secs(4);
/// How long the cursor rests on a row before its details are asked for
/// (each may ask git, the audit log and `gh`).
pub const REST: Duration = Duration::from_millis(120);
/// Most repositories whose settings are looked at for the person's address.
const ADDRESS_FROM: usize = 200;
/// The least size the screen draws in.
pub const LEAST: (u16, u16) = (60, 16);

/// The page shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    /// The repositories.
    #[default]
    Repositories,
    /// The activity.
    Activity,
}

/// What lies over the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overlay {
    /// Every key.
    Keys {
        /// Lines scrolled.
        top: u16,
    },
    /// Where to open something.
    Where {
        /// What.
        what: What,
        /// The folder.
        dir: PathBuf,
        /// The entry under the cursor.
        sel: usize,
    },
    /// Which agent, or which program.
    Which {
        /// The heading.
        title: &'static str,
        /// The entries.
        items: Vec<What>,
        /// The folder.
        dir: PathBuf,
        /// Ask where afterwards.
        ask: bool,
        /// The entry under the cursor.
        sel: usize,
    },
    /// Remove a location?
    Remove {
        /// The location.
        folder: PathBuf,
    },
    /// Add a location (also the question of the first run).
    Add {
        /// The entry under the cursor.
        sel: usize,
        /// The path being typed.
        path: Option<LineEdit>,
        /// Why the last one was not taken.
        problem: Option<String>,
    },
    /// Something longer to read.
    Note {
        /// The heading.
        title: String,
        /// The text, one entry a paragraph.
        lines: Vec<String>,
    },
}

/// An entry of the question for a new location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddChoice {
    /// What it says.
    pub title: String,
    /// The folder; `None`: a path to type.
    pub folder: Option<PathBuf>,
    /// Why it cannot be chosen.
    pub why_not: Option<&'static str>,
}

/// A message in the foot line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// The sentence.
    pub text: String,
    /// Something went wrong.
    pub problem: bool,
    until: Instant,
}

/// What a press on a place of the screen does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// A page's name.
    Page(Page),
    /// A column's heading.
    Head(Sort),
    /// A row (its index).
    Row(usize),
    /// A row's opening sign.
    Fold(usize),
    /// The detail side.
    Detail,
    /// An entry of the list over the page.
    Item(usize),
    /// The list itself, beside its entries.
    Panel,
    /// A day of the activity page.
    Day(usize),
    /// A repository named on the activity page.
    Named(usize),
}

/// What the loop is to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Leave.
    Leave,
    /// These folders are on screen.
    Visible(Vec<PathBuf>),
    /// The pane gained or lost the keyboard.
    Focus(bool),
    /// Read everything again.
    ReadAgain,
    /// Read a repository with settings of its own.
    ReadNotPlain(PathBuf, bool),
    /// Fill the detail side of the row in this folder.
    Details(PathBuf),
    /// Find out whether git knows the person's address, from their own
    /// settings or those of these repositories.
    Address(Vec<PathBuf>),
    /// Fill the activity page.
    Activity(Option<PathBuf>, bool),
    /// Open something.
    Open {
        /// What.
        what: What,
        /// Where.
        place: Place,
        /// The folder.
        dir: PathBuf,
        /// What the person calls it.
        name: String,
    },
    /// Add a location.
    Add(PathBuf),
    /// Remove a location.
    Remove(PathBuf),
    /// Put a path on the clipboard.
    Copy(PathBuf),
}

/// How the screen starts.
#[derive(Clone, Debug, Default)]
pub struct Start {
    /// The folder to go to.
    pub at: Option<PathBuf>,
    /// The page.
    pub page: Page,
    /// Coming back from a program that ran here.
    pub back: Option<Back>,
    /// The folder the screen was started in.
    pub cwd: Option<PathBuf>,
    /// The person's home folder.
    pub home: Option<String>,
}

/// The screen.
pub struct App {
    pub(super) settings: Settings,
    pub(super) places: Places,
    pub(super) snap: Shared,
    pub(super) view: ViewState,
    pub(super) filter: Filter,
    /// The find field while it is typed in.
    pub(super) find: Option<LineEdit>,
    pub(super) show_hidden: bool,
    pub(super) page: Page,
    pub(super) rows: Vec<Row>,
    pub(super) cursor: usize,
    pub(super) top: usize,
    /// A folder to go to as soon as its row is there.
    at: Option<Wanted>,
    /// The person asked for that folder (it is not only remembered).
    at_asked: bool,
    /// The folder asked for is in no location: to be said.
    not_found: Option<PathBuf>,
    pub(super) details: Option<Arc<Details>>,
    pub(super) detail_page: bool,
    pub(super) detail_scroll: u16,
    details_due: Option<Instant>,
    pub(super) activity: Option<Arc<Activity>>,
    activity_asked: Option<(Option<PathBuf>, bool)>,
    pub(super) everybody: bool,
    /// Whether git knows the person's address; asked for when a finished
    /// page has no commit of theirs.
    pub(super) address_known: Option<bool>,
    address_asked: bool,
    /// The day under the cursor (29 is today).
    pub(super) day: usize,
    pub(super) named: usize,
    /// The one chosen when the page was drawn last.
    named_drawn: usize,
    pub(super) named_top: u16,
    pub(super) overlay: Option<Overlay>,
    pub(super) message: Option<Message>,
    pub(super) hits: Vec<(CellRect, Hit)>,
    pub(super) size: (u16, u16),
    pub(super) now_ms: u64,
    pub(super) zone: ShownZone,
    pub(super) home: Option<String>,
    cwd: Option<PathBuf>,
    /// Locations without rows below them that are not there at all.
    pub(super) missing: HashMap<PathBuf, bool>,
    notes_said: Vec<String>,
    visible: Vec<PathBuf>,
    view_changed: bool,
    effects: Vec<Effect>,
}

impl App {
    /// The screen over its first snapshot.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        settings: Settings,
        places: Places,
        snap: Shared,
        view: ViewState,
        start: Start,
        size: (u16, u16),
        zone: ShownZone,
        now_ms: u64,
        now: Instant,
    ) -> Self {
        let back = start.back.unwrap_or_default();
        let first = settings.folders.is_empty();
        let at_asked = start.at.is_some();
        let at = start
            .at
            .or_else(|| back.row.clone().map(PathBuf::from))
            .or_else(|| view.cursor.clone());
        let mut app = Self {
            settings,
            places,
            snap,
            view,
            filter: Filter {
                find: back.find,
                changes: back.changes,
                not_pushed: back.not_pushed,
                agents: back.agents,
            },
            find: None,
            show_hidden: back.show_hidden,
            page: start.page,
            rows: Vec::new(),
            cursor: 0,
            top: 0,
            at: at.map(Wanted::new),
            at_asked,
            not_found: None,
            details: None,
            detail_page: false,
            detail_scroll: 0,
            details_due: Some(now),
            activity: None,
            activity_asked: None,
            everybody: false,
            address_known: None,
            address_asked: false,
            day: 29,
            named: 0,
            named_drawn: 0,
            named_top: 0,
            overlay: None,
            message: None,
            hits: Vec::new(),
            size,
            now_ms,
            zone,
            home: start.home,
            cwd: start.cwd,
            missing: HashMap::new(),
            notes_said: Vec::new(),
            visible: Vec::new(),
            view_changed: false,
            effects: Vec::new(),
        };
        if first {
            app.ask_for_location();
        }
        app.snapshot_changed(now);
        if let Some(note) = back.note {
            app.say(note, true, now);
        }
        if app.page == Page::Activity {
            app.want_activity();
        }
        app
    }

    // -------------------------------------------------------- what comes in

    /// A new snapshot.
    pub fn set_snapshot(&mut self, snap: Shared, now: Instant) {
        if Arc::ptr_eq(&snap, &self.snap) {
            return;
        }
        self.snap = snap;
        self.snapshot_changed(now);
        // Ask again: the answer may have gone with the rows it was for, and
        // asking twice costs nothing within its keep time.
        self.details_due.get_or_insert(now + REST);
    }

    fn snapshot_changed(&mut self, now: Instant) {
        self.missing.clear();
        for r in &self.snap.roots {
            if let Some(n) = rows::get(&self.snap, *r)
                && n.children.is_empty()
            {
                self.missing.insert(n.path.clone(), n.missing);
            }
        }
        self.rebuild();
        if let Some(p) = self.not_found.take() {
            let p = self.shown_path(&p);
            self.say(
                format!("{p} is in none of your locations. Press + to add one."),
                false,
                now,
            );
        }
        if self.snap.notes != self.notes_said {
            self.notes_said.clone_from(&self.snap.notes);
            if let Some(n) = self.notes_said.first().cloned() {
                self.say(n, false, now);
            }
        }
    }

    /// The details asked for came.
    pub fn set_details(&mut self, details: Option<Arc<Details>>) {
        self.details = details;
    }

    /// The activity asked for came.
    pub fn set_activity(&mut self, activity: Option<Arc<Activity>>) {
        // An answer to an earlier question is about something else.
        self.activity = activity.filter(|a| {
            self.activity_asked
                .as_ref()
                .is_none_or(|(scope, all)| a.scope == *scope && a.everybody == *all)
        });
        let last = self.named_folders().len().saturating_sub(1);
        self.named = self.named.min(last);
        let nothing = self.activity.as_ref().is_some_and(|a| {
            a.complete && !a.everybody && a.commits_per_day.iter().all(|n| *n == 0)
        });
        if nothing && !self.address_asked {
            self.address_asked = true;
            let folders = self
                .snap
                .nodes
                .iter()
                .filter(|n| n.kind == NodeKind::Repository)
                .take(ADDRESS_FROM)
                .map(|n| n.path.clone())
                .collect();
            self.effects.push(Effect::Address(folders));
        }
    }

    /// Which places things can open in changed.
    pub fn set_places(&mut self, places: Places) {
        self.places = places;
    }

    /// Whether git knows the person's address.
    pub fn set_address_known(&mut self, known: bool) {
        self.address_known = Some(known);
    }

    /// The settings changed.
    pub fn set_settings(&mut self, settings: Settings) {
        self.settings = settings;
        let first = self.settings.folders.is_empty();
        match &self.overlay {
            None if first => self.ask_for_location(),
            Some(Overlay::Add { .. }) if !first => self.overlay = None,
            _ => {}
        }
        self.rebuild();
    }

    /// The terminal's size changed.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.size = (cols, rows);
        self.keep_in_view();
        self.tell_visible();
    }

    /// Time went on: messages end, details become due.
    pub fn tick(&mut self, now_ms: u64, now: Instant) {
        self.now_ms = now_ms;
        if self.message.as_ref().is_some_and(|m| m.until <= now) {
            self.message = None;
        }
        if self.details_due.is_some_and(|d| d <= now) {
            self.details_due = None;
            if self.detail_shown()
                && let Some(folder) = self.current().map(|n| n.path.clone())
            {
                self.effects.push(Effect::Details(folder));
            }
        }
    }

    /// Whether a message is in the foot line.
    #[must_use]
    pub fn has_message(&self) -> bool {
        self.message.is_some()
    }

    /// When [`App::tick`] has something to do next.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        [self.message.as_ref().map(|m| m.until), self.details_due]
            .into_iter()
            .flatten()
            .min()
    }

    /// Shows a message for a while.
    pub fn say(&mut self, text: impl Into<String>, problem: bool, now: Instant) {
        self.message = Some(Message {
            text: text.into(),
            problem,
            until: now + MESSAGE_TIME,
        });
    }

    /// A location could not be added because of what was typed: the question
    /// comes back with the reason.
    pub fn location_refused(&mut self, typed: &Path, why: String) {
        let sel = self.add_choices().len().saturating_sub(1);
        self.overlay = Some(Overlay::Add {
            sel,
            path: Some(LineEdit::new(&typed.to_string_lossy(), false)),
            problem: Some(why),
        });
    }

    /// The list of locations could not be edited: why, and the lines to
    /// write by hand.
    pub fn edit_failed(&mut self, e: &EditError, wanted: &[PathBuf]) {
        let (why, by_hand) = edit_reason(e);
        let mut lines = vec![why];
        if by_hand {
            let list = wanted
                .iter()
                // JSON's quoted form of a string is TOML's as well.
                .filter_map(|p| serde_json::to_string(&p.to_string_lossy()).ok())
                .collect::<Vec<_>>()
                .join(", ");
            lines.push("You can write it into the config file yourself:".to_owned());
            lines.push(format!("[plugin.\"{}\"]", crate::PLUGIN_ID));
            lines.push(format!("folders = [{list}]"));
        }
        self.overlay = Some(Overlay::Note {
            title: "The list of locations was not changed".to_owned(),
            lines,
        });
    }

    // ------------------------------------------------------- what goes out

    /// What the loop is to do now.
    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    /// The view state when it changed since the last call.
    pub fn take_changed_view(&mut self) -> Option<ViewState> {
        std::mem::take(&mut self.view_changed).then(|| self.view.clone())
    }

    /// Where to come back to after a program ran here.
    #[must_use]
    pub fn back(&self) -> Back {
        Back {
            row: self.current().map(|n| n.path.clone().into_os_string()),
            find: self.filter.find.clone(),
            changes: self.filter.changes,
            not_pushed: self.filter.not_pushed,
            agents: self.filter.agents,
            show_hidden: self.show_hidden,
            note: None,
        }
    }

    /// The settings in force.
    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The size drawn for.
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    // ----------------------------------------------------------- questions

    /// The node under the cursor.
    #[must_use]
    pub fn current(&self) -> Option<&Node> {
        rows::get(&self.snap, self.rows.get(self.cursor)?.node)
    }

    /// Whether the screen is too small to draw.
    #[must_use]
    pub fn too_small(&self) -> bool {
        self.size.0 < LEAST.0 || self.size.1 < LEAST.1
    }

    fn areas(&self) -> Areas {
        Areas::of(self.size, self.view.detail)
    }

    /// Whether the detail of the row under the cursor is on the screen.
    #[must_use]
    pub fn detail_shown(&self) -> bool {
        self.page == Page::Repositories
            && !self.too_small()
            && (self.detail_page || self.areas().detail.is_some())
    }

    /// Whether the agents plugin answers.
    #[must_use]
    pub fn agents_on(&self) -> bool {
        self.snap.agents == SourceState::On
    }

    fn agents_why_not(&self) -> Option<String> {
        Some(match &self.snap.agents {
            SourceState::On => return None,
            SourceState::Off => "The agents plugin is switched off.".to_owned(),
            SourceState::Waiting => "The agents plugin has not answered yet.".to_owned(),
            SourceState::NotReachable(why) => why.clone(),
        })
    }

    /// The newest run of the row under the cursor that can be resumed.
    #[must_use]
    pub fn resumable(&self) -> Option<What> {
        if !self.agents_on() {
            return None;
        }
        self.current()?.runs.iter().find_map(|r| {
            r.resume
                .as_ref()
                .filter(|a| !a.is_empty())
                .map(|argv| What::Resume {
                    title: r.title.clone(),
                    argv: argv.clone(),
                })
        })
    }

    /// The entries of the question for a location.
    #[must_use]
    pub fn add_choices(&self) -> Vec<AddChoice> {
        let mut v = Vec::new();
        let taken = |p: &Path| {
            self.settings
                .folders
                .iter()
                .any(|f| f == p)
                .then_some("It is a location already.")
        };
        if let Some(cwd) = &self.cwd {
            if let Some(up) = cwd.parent() {
                v.push(AddChoice {
                    title: "The folder above the current one".to_owned(),
                    folder: Some(up.to_owned()),
                    why_not: taken(up),
                });
            }
            v.push(AddChoice {
                title: "The current folder".to_owned(),
                folder: Some(cwd.clone()),
                why_not: taken(cwd),
            });
        }
        v.push(AddChoice {
            title: "Another folder".to_owned(),
            folder: None,
            why_not: None,
        });
        v
    }

    /// The repositories named on the activity page, in its order.
    #[must_use]
    pub fn named_folders(&self) -> Vec<PathBuf> {
        self.activity.as_ref().map_or_else(Vec::new, |a| {
            a.most_used
                .iter()
                .map(|(p, ..)| p.clone())
                .chain(a.left_with_changes.iter().map(|(p, _)| p.clone()))
                .collect()
        })
    }

    // ---------------------------------------------------------------- rows

    fn rebuild(&mut self) {
        let was = self.rows.get(self.cursor).map(|r| (r.node, self.cursor));
        let path = self.view.cursor.clone();
        self.rows = rows::build(&self.snap, &self.view, &self.filter, self.show_hidden);
        if self.at.is_some() {
            self.go_when_there();
        } else if let Some(p) = path {
            // The same folder, at the row nearest to where the cursor was
            // (a location and a repository can share one).
            let near = was.map_or(0, |(_, i)| i);
            let same = self
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| rows::get(&self.snap, r.node).is_some_and(|n| n.path == p))
                .map(|(i, _)| i)
                .min_by_key(|i| i.abs_diff(near));
            // Gone from the list: what took its place, or the row above it
            // that held it.
            let holder = || {
                self.rows.iter().rposition(|r| {
                    rows::get(&self.snap, r.node).is_some_and(|n| p.starts_with(&n.path))
                })
            };
            self.cursor = same.or_else(holder).unwrap_or(near);
        }
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        self.keep_in_view();
        self.tell_visible();
    }

    /// Goes to the folder asked for at the start, opening what holds it; the
    /// wish stays until its own row is there or the folders are read.
    fn go_when_there(&mut self) {
        let Some(wanted) = &mut self.at else { return };
        // As the rows are written; what is said to the person stays as it
        // was asked.
        let (asked, want) = (wanted.folder.clone(), wanted.in_rows(&self.snap));
        if self.snap.nodes.is_empty() {
            if !self.snap.reading && self.snap.read_at_ms.is_some() {
                self.at = None;
                self.not_found = self.at_asked.then_some(asked);
            }
            return;
        }
        let Some(id) = rows::nearest(&self.snap, &want) else {
            if !self.snap.reading {
                self.at = None;
                self.not_found = self.at_asked.then_some(asked);
            }
            return;
        };
        let exact = rows::get(&self.snap, id).is_some_and(|n| n.path == want);
        self.reveal(id);
        if exact || !self.snap.reading {
            self.at = None;
        }
    }

    /// Opens everything above a node and puts the cursor on it.
    fn reveal(&mut self, id: NodeId) {
        let mut up = rows::get(&self.snap, id).and_then(|n| n.parent);
        let mut steps = 0;
        while let Some(n) = up.and_then(|p| rows::get(&self.snap, p)) {
            if !rows::is_open(&self.view, n) {
                self.view.open.insert(n.path.clone(), true);
                self.view_changed = true;
            }
            up = n.parent;
            steps += 1;
            if steps > 64 {
                break;
            }
        }
        self.rows = rows::build(&self.snap, &self.view, &self.filter, self.show_hidden);
        // Its row, or that of the nearest folder above it (it is hidden, or
        // the flat list has no groups).
        let mut at = Some(id);
        for _ in 0..64 {
            let Some(want) = at else { break };
            if let Some(i) = self.rows.iter().position(|r| r.node == want) {
                self.cursor = i;
                self.view.cursor = self.current().map(|n| n.path.clone());
                break;
            }
            at = rows::get(&self.snap, want).and_then(|n| n.parent);
        }
    }

    fn list_height(&self) -> usize {
        usize::from(self.areas().rows.rows).max(1)
    }

    /// Moves the list so that the cursor is on the screen.
    fn keep_in_view(&mut self) {
        let h = self.list_height();
        if self.cursor < self.top {
            self.top = self.cursor;
        } else if self.cursor >= self.top + h {
            self.top = self.cursor + 1 - h;
        }
        self.top = self.top.min(self.rows.len().saturating_sub(h));
    }

    /// Tells the reading side which rows are on the screen, when others are.
    fn tell_visible(&mut self) {
        let now: Vec<PathBuf> = self
            .rows
            .iter()
            .skip(self.top)
            .take(self.list_height())
            .filter_map(|r| rows::get(&self.snap, r.node))
            .filter(|n| n.repo.is_some())
            .map(|n| n.path.clone())
            .collect();
        if now != self.visible {
            self.visible.clone_from(&now);
            self.effects.push(Effect::Visible(now));
        }
    }

    fn go(&mut self, to: usize, now: Instant) {
        let to = to.min(self.rows.len().saturating_sub(1));
        // The person moved: the start's wish is over.
        self.at = None;
        if to != self.cursor {
            self.cursor = to;
            self.detail_scroll = 0;
            self.details_due = Some(now + REST);
        }
        let path = self.current().map(|n| n.path.clone());
        if path != self.view.cursor {
            self.view.cursor = path;
            self.view_changed = true;
        }
        self.keep_in_view();
        self.tell_visible();
    }

    fn step(&mut self, by: isize, now: Instant) {
        self.go(self.cursor.saturating_add_signed(by), now);
    }

    fn view_edited(&mut self, now: Instant) {
        self.view_changed = true;
        self.view.cursor = self.current().map(|n| n.path.clone());
        self.rebuild();
        self.details_due = Some(now + REST);
    }

    fn set_open(&mut self, open: bool, now: Instant) {
        if let Some(p) = self.current().map(|n| n.path.clone()) {
            self.view.open.insert(p, open);
            self.view_edited(now);
        }
    }

    fn open_or_close(&mut self, now: Instant) {
        if let Some(open) = self.rows.get(self.cursor).and_then(|r| r.open) {
            if self.filter.active() {
                self.say(
                    "Everything that matches is open while the list is filtered.",
                    false,
                    now,
                );
            } else {
                self.set_open(!open, now);
            }
        }
    }

    fn left(&mut self, now: Instant) {
        let Some(row) = self.rows.get(self.cursor) else {
            return;
        };
        if row.open == Some(true) && !self.filter.active() {
            self.set_open(false, now);
            return;
        }
        let depth = row.depth;
        if let Some(up) = self.rows[..self.cursor]
            .iter()
            .rposition(|r| r.depth < depth)
        {
            self.go(up, now);
        }
    }

    // ------------------------------------------------------------- opening

    fn open(&mut self, what: What, ask: bool, now: Instant) {
        let Some(node) = self.current() else {
            self.say("There is no row to open.", false, now);
            return;
        };
        let (dir, name) = (node.path.clone(), node.name.clone());
        let place = Place::from(self.settings.open_in);
        let why = self.places.why_not(place).map(str::to_owned);
        if ask || why.is_some() {
            if let Some(why) = why.filter(|_| !ask) {
                self.say(why, false, now);
            }
            let sel = Place::ALL
                .iter()
                .position(|p| *p == place && self.places.why_not(*p).is_none())
                .or_else(|| {
                    Place::ALL
                        .iter()
                        .position(|p| self.places.why_not(*p).is_none())
                })
                .unwrap_or(0);
            self.overlay = Some(Overlay::Where { what, dir, sel });
            return;
        }
        self.effects.push(Effect::Open {
            what,
            place,
            dir,
            name,
        });
    }

    fn agent(&mut self, ask: bool, now: Instant) {
        if let Some(why) = self.agents_why_not() {
            self.say(why, false, now);
            return;
        }
        let mut items: Vec<What> = self
            .snap
            .agent_starts
            .iter()
            .filter(|a| !a.argv.is_empty())
            .map(|a| What::Agent {
                title: a.title.clone(),
                argv: a.argv.clone(),
            })
            .collect();
        match items.len() {
            0 => self.say("The agents plugin knows no agent to start.", false, now),
            1 => self.open(items.remove(0), ask, now),
            _ => self.which("Start which agent?", items, ask),
        }
    }

    fn which(&mut self, title: &'static str, items: Vec<What>, ask: bool) {
        if let Some(dir) = self.current().map(|n| n.path.clone()) {
            self.overlay = Some(Overlay::Which {
                title,
                items,
                dir,
                ask,
                sel: 0,
            });
        }
    }

    fn resume(&mut self, ask: bool, now: Instant) {
        if let Some(why) = self.agents_why_not() {
            self.say(why, false, now);
        } else if let Some(what) = self.resumable() {
            self.open(what, ask, now);
        } else {
            self.say("No run here can be resumed.", false, now);
        }
    }

    fn programs(&mut self, ask: bool, now: Instant) {
        let items: Vec<What> = self
            .settings
            .open_with
            .iter()
            .filter(|a| !a.is_empty())
            .cloned()
            .map(What::Program)
            .collect();
        if items.is_empty() {
            self.say(
                "Name programs in \"Open with\" in the plugin's settings to have them here.",
                false,
                now,
            );
        } else {
            self.which("Open with which program?", items, ask);
        }
    }

    // --------------------------------------------------------------- input

    /// One input event.
    pub fn input(&mut self, ev: OuterInput, now: Instant) {
        match ev {
            OuterInput::Key(k) if k.kind != KeyEventKind::Release => self.key(&k, now),
            OuterInput::Mouse(m) => self.mouse(m, now),
            OuterInput::Paste(p) => self.paste(&p, now),
            OuterInput::Focus(on) => self.effects.push(Effect::Focus(on)),
            _ => {}
        }
    }

    fn paste(&mut self, p: &str, now: Instant) {
        if let Some(Overlay::Add { path: Some(e), .. }) = &mut self.overlay {
            e.insert(p);
        } else if self.overlay.is_none()
            && let Some(f) = &mut self.find
        {
            f.insert(p);
            self.found(now);
        }
    }

    fn key(&mut self, ev: &KeyEvent, now: Instant) {
        let s = Stroke::of(ev);
        if s == Stroke::Ctrl('c') {
            self.effects.push(Effect::Leave);
            return;
        }
        if self.too_small() {
            if matches!(s, Stroke::Char('q') | Stroke::Named(NamedKey::Escape, _)) {
                self.effects.push(Effect::Leave);
            }
            return;
        }
        if self.overlay.is_some() {
            self.overlay_key(ev, &s, now);
            return;
        }
        if self.find.is_some() && self.find_key(ev, &s, now) {
            return;
        }
        match s {
            Stroke::Char('?') => {
                self.overlay = Some(Overlay::Keys { top: 0 });
                return;
            }
            Stroke::Char('q') => {
                self.effects.push(Effect::Leave);
                return;
            }
            Stroke::Named(NamedKey::Tab, _) => {
                self.show_page(match self.page {
                    Page::Repositories => Page::Activity,
                    Page::Activity => Page::Repositories,
                });
                return;
            }
            Stroke::Char('1') => return self.show_page(Page::Repositories),
            Stroke::Char('2') => return self.show_page(Page::Activity),
            Stroke::Char('R') => {
                self.effects.push(Effect::ReadAgain);
                if self.page == Page::Activity {
                    self.activity_asked = None;
                    self.want_activity();
                }
                self.say("Reading everything again.", false, now);
                return;
            }
            _ => {}
        }
        match self.page {
            Page::Repositories => self.repositories_key(&s, now),
            Page::Activity => self.activity_key(&s, now),
        }
    }

    fn repositories_key(&mut self, s: &Stroke, now: Instant) {
        let page = self.list_height().saturating_sub(1).max(1) as isize;
        if self.detail_page {
            // The page shows one row: the moving keys move its text.
            let by = match s {
                Stroke::Named(NamedKey::Down, _) | Stroke::Char('j') => Some(1),
                Stroke::Named(NamedKey::Up, _) | Stroke::Char('k') => Some(-1),
                Stroke::Named(NamedKey::PageDown, _) => Some(10),
                Stroke::Named(NamedKey::PageUp, _) => Some(-10),
                Stroke::Named(NamedKey::Home, _) => Some(i16::MIN),
                Stroke::Named(NamedKey::Escape, _) => {
                    self.detail_page = false;
                    return;
                }
                _ => None,
            };
            if let Some(by) = by {
                self.detail_scroll = self.detail_scroll.saturating_add_signed(by);
                return;
            }
            // What changes the list goes back to it, or nobody would see
            // what it did.
            if matches!(
                s,
                Stroke::Char('/' | 'c' | 'u' | 'g' | 's' | 'v' | 'x' | 'X' | ' ' | 'h' | 'l')
                    | Stroke::Named(NamedKey::Left | NamedKey::Right, _)
            ) {
                self.detail_page = false;
            }
        }
        match s {
            Stroke::Named(NamedKey::Down, _) | Stroke::Char('j') => self.step(1, now),
            Stroke::Named(NamedKey::Up, _) | Stroke::Char('k') => self.step(-1, now),
            Stroke::Named(NamedKey::PageDown, _) => self.step(page, now),
            Stroke::Named(NamedKey::PageUp, _) => self.step(-page, now),
            Stroke::Named(NamedKey::Home, _) => self.go(0, now),
            Stroke::Named(NamedKey::End, _) => self.go(usize::MAX, now),
            Stroke::Named(NamedKey::Right, _) | Stroke::Char('l') => {
                match self.rows.get(self.cursor).and_then(|r| r.open) {
                    Some(false) => self.set_open(true, now),
                    Some(true) => self.step(1, now),
                    None => {}
                }
            }
            Stroke::Char(' ') => self.open_or_close(now),
            Stroke::Named(NamedKey::Left, _) | Stroke::Char('h') => self.left(now),
            Stroke::Named(NamedKey::Enter, shift) => self.open(What::Shell, *shift, now),
            // For terminals that send the same for Enter with Shift.
            Stroke::Char('w') => self.open(What::Shell, true, now),
            Stroke::Char('e') => self.open(What::Editor, false, now),
            Stroke::Char('E') => self.open(What::Editor, true, now),
            Stroke::Char('a') => self.agent(false, now),
            Stroke::Char('A') => self.agent(true, now),
            Stroke::Char('r') => self.resume(false, now),
            // `R` reads again.
            Stroke::Ctrl('r') => self.resume(true, now),
            Stroke::Char('o') => self.programs(false, now),
            Stroke::Char('O') => self.programs(true, now),
            Stroke::Char('/') => {
                self.find = Some(LineEdit::new(&self.filter.find, false));
            }
            Stroke::Char('c') => {
                self.filter.changes ^= true;
                self.filtered(now);
            }
            Stroke::Char('u') => {
                self.filter.not_pushed ^= true;
                self.filtered(now);
            }
            Stroke::Char('g') => match self.agents_why_not() {
                Some(why) if !self.filter.agents => self.say(why, false, now),
                _ => {
                    self.filter.agents ^= true;
                    self.filtered(now);
                }
            },
            Stroke::Char('s') => self.sort_by(self.view.sort.next(), now),
            Stroke::Char('v') => {
                self.view.flat ^= true;
                self.view_edited(now);
            }
            Stroke::Char('d') => self.toggle_detail(now),
            Stroke::Char('y') => {
                if let Some(p) = self.current().map(|n| n.path.clone()) {
                    self.effects.push(Effect::Copy(p));
                }
            }
            Stroke::Char('p') => self.pin(now),
            Stroke::Char('x') => self.hide(now),
            Stroke::Char('X') => {
                self.show_hidden ^= true;
                let text = if self.show_hidden {
                    "Hidden rows are shown; x brings one back."
                } else {
                    "Hidden rows are not shown."
                };
                self.say(text, false, now);
                self.rebuild();
            }
            Stroke::Char(c @ ('t' | 'T')) => self.read_own_settings(*c == 'T', now),
            Stroke::Char('+') => self.ask_for_location(),
            Stroke::Char('-') => self.ask_to_remove(now),
            Stroke::Named(NamedKey::Escape, _) => {
                if self.filter.find.is_empty() {
                    self.effects.push(Effect::Leave);
                } else {
                    self.filter.find.clear();
                    self.filtered(now);
                }
            }
            _ => {}
        }
    }

    fn filtered(&mut self, now: Instant) {
        self.view.cursor = self
            .current()
            .map(|n| n.path.clone())
            .or_else(|| self.view.cursor.clone());
        self.rebuild();
        self.details_due = Some(now + REST);
    }

    fn sort_by(&mut self, sort: Sort, now: Instant) {
        self.view.sort = sort;
        self.view_edited(now);
        self.say(format!("Sorted by {}.", sort.word()), false, now);
    }

    fn toggle_detail(&mut self, now: Instant) {
        if self.detail_page {
            self.detail_page = false;
        } else if Areas::of(self.size, true).detail.is_some() {
            self.view.detail ^= true;
            self.view_changed = true;
            self.keep_in_view();
            self.tell_visible();
        } else {
            self.detail_page = true;
        }
        self.detail_scroll = 0;
        self.details_due = Some(now);
    }

    fn pin(&mut self, now: Instant) {
        let Some(p) = self.current().map(|n| n.path.clone()) else {
            return;
        };
        if let Some(i) = self.view.pins.iter().position(|x| *x == p) {
            self.view.pins.remove(i);
        } else {
            self.view.pins.push(p);
        }
        self.view_edited(now);
    }

    fn hide(&mut self, now: Instant) {
        let Some((p, name)) = self.current().map(|n| (n.path.clone(), n.name.clone())) else {
            return;
        };
        if let Some(i) = self.view.hidden.iter().position(|x| *x == p) {
            self.view.hidden.remove(i);
            self.say(format!("{name} is shown again."), false, now);
        } else {
            self.view.hidden.push(p);
            self.say(
                format!("{name} is hidden; X shows hidden rows."),
                false,
                now,
            );
        }
        // The cursor stays where it is: the next row comes to it.
        self.view_changed = true;
        let at = self.cursor;
        self.view.cursor = None;
        self.rebuild();
        self.go(at, now);
        self.details_due = Some(now + REST);
    }

    fn read_own_settings(&mut self, always: bool, now: Instant) {
        let asks = self
            .current()
            .filter(|n| {
                n.repo
                    .as_ref()
                    .is_some_and(|r| matches!(r.read, ReadState::NotPlain(_)))
            })
            .map(|n| n.path.clone());
        match asks {
            Some(p) => self.effects.push(Effect::ReadNotPlain(p, always)),
            None => self.say(
                "This is for a repository that has settings of its own.",
                false,
                now,
            ),
        }
    }

    fn ask_for_location(&mut self) {
        let choices = self.add_choices();
        let sel = choices
            .iter()
            .position(|c| c.why_not.is_none())
            .unwrap_or(0);
        self.overlay = Some(Overlay::Add {
            sel,
            path: None,
            problem: None,
        });
    }

    fn ask_to_remove(&mut self, now: Instant) {
        match self.current() {
            Some(n) if n.kind == NodeKind::Location => {
                self.overlay = Some(Overlay::Remove {
                    folder: n.path.clone(),
                });
            }
            _ => self.say(
                "Only a location can be removed; x hides any other row.",
                false,
                now,
            ),
        }
    }

    // ---------------------------------------------------------------- find

    /// A key while the find field is open; false when it is not for it.
    fn find_key(&mut self, ev: &KeyEvent, s: &Stroke, now: Instant) -> bool {
        match s {
            Stroke::Named(NamedKey::Down, _) => self.step(1, now),
            Stroke::Named(NamedKey::Up, _) => self.step(-1, now),
            Stroke::Named(NamedKey::PageDown | NamedKey::PageUp | NamedKey::Tab, _) => {
                return false;
            }
            _ => {
                let Some(edit) = &mut self.find else {
                    return false;
                };
                match edit.key(ev) {
                    EditOutcome::Editing => self.found(now),
                    EditOutcome::Submit(_) => self.find = None,
                    EditOutcome::Cancel => {
                        self.find = None;
                        self.filter.find.clear();
                        self.filtered(now);
                    }
                }
            }
        }
        true
    }

    fn found(&mut self, now: Instant) {
        let text = self
            .find
            .as_ref()
            .map(|f| f.text().to_owned())
            .unwrap_or_default();
        if text != self.filter.find {
            self.filter.find = text;
            self.filtered(now);
            // The first row that matches by itself, not a group that holds
            // it: what was typed is what Enter should open.
            let words: Vec<String> = self
                .filter
                .find
                .split_whitespace()
                .map(str::to_lowercase)
                .collect();
            let hit = self.rows.iter().position(|r| {
                let name = r.name.to_lowercase();
                !words.is_empty() && words.iter().all(|w| name.contains(w))
            });
            if let Some(i) = hit {
                self.go(i, now);
            }
        }
    }

    // ------------------------------------------------------------ activity

    fn show_page(&mut self, page: Page) {
        self.find = None;
        self.detail_page = false;
        self.page = page;
        if page == Page::Activity {
            self.want_activity();
        } else {
            self.tell_visible();
        }
    }

    /// The row the activity page is about; `None`: everything.
    #[must_use]
    pub fn activity_scope(&self) -> Option<&Node> {
        self.current()
            .filter(|n| matches!(n.kind, NodeKind::Location | NodeKind::Group))
    }

    fn want_activity(&mut self) {
        let want = (
            self.activity_scope().map(|n| n.path.clone()),
            self.everybody,
        );
        if self.activity_asked.as_ref() != Some(&want) {
            self.activity_asked = Some(want.clone());
            self.address_known = None;
            self.address_asked = false;
            self.activity = None;
            self.named = 0;
            self.named_top = 0;
            self.effects.push(Effect::Activity(want.0, want.1));
        }
    }

    fn activity_key(&mut self, s: &Stroke, now: Instant) {
        let last = self.named_folders().len().saturating_sub(1);
        match s {
            Stroke::Named(NamedKey::Left, _) | Stroke::Char('h') => {
                self.day = self.day.saturating_sub(1);
            }
            Stroke::Named(NamedKey::Right, _) | Stroke::Char('l') => {
                self.day = (self.day + 1).min(29);
            }
            Stroke::Named(NamedKey::Down, _) | Stroke::Char('j') => {
                self.named = (self.named + 1).min(last);
            }
            Stroke::Named(NamedKey::Up, _) | Stroke::Char('k') => {
                self.named = self.named.saturating_sub(1);
            }
            Stroke::Named(NamedKey::PageDown, _) => self.named = (self.named + 10).min(last),
            Stroke::Named(NamedKey::PageUp, _) => self.named = self.named.saturating_sub(10),
            Stroke::Named(NamedKey::Home, _) => self.named = 0,
            Stroke::Named(NamedKey::End, _) => self.named = last,
            Stroke::Named(NamedKey::Enter, _) => self.go_to_named(now),
            Stroke::Char('A') => {
                self.everybody ^= true;
                self.want_activity();
            }
            Stroke::Named(NamedKey::Escape, _) => self.show_page(Page::Repositories),
            _ => {}
        }
    }

    fn go_to_named(&mut self, now: Instant) {
        let Some(p) = self.named_folders().get(self.named).cloned() else {
            return;
        };
        self.show_page(Page::Repositories);
        // A filter that leaves the row out would send the person nowhere.
        self.filter = Filter::default();
        match rows::nearest(&self.snap, &p) {
            Some(id) => {
                self.at = None;
                self.reveal(id);
                self.view_changed = true;
                self.keep_in_view();
                self.tell_visible();
                self.details_due = Some(now);
            }
            None => self.say("This repository is not in the list any more.", false, now),
        }
    }

    // ------------------------------------------------- lists over the page

    /// How many entries the list over the page has.
    fn items(&self) -> usize {
        match &self.overlay {
            Some(Overlay::Where { .. }) => Place::ALL.len(),
            Some(Overlay::Which { items, .. }) => items.len(),
            Some(Overlay::Add { .. }) => self.add_choices().len(),
            _ => 0,
        }
    }

    fn overlay_key(&mut self, ev: &KeyEvent, s: &Stroke, now: Instant) {
        // The path being typed takes every key.
        if let Some(Overlay::Add {
            path: path @ Some(_),
            problem,
            ..
        }) = &mut self.overlay
        {
            let Some(edit) = path.as_mut() else { return };
            match edit.key(ev) {
                EditOutcome::Editing => *problem = None,
                EditOutcome::Cancel => {
                    *path = None;
                    *problem = None;
                }
                EditOutcome::Submit(text) => self.add_typed(&text),
            }
            return;
        }
        let up = matches!(s, Stroke::Named(NamedKey::Up, _) | Stroke::Char('k'));
        let down = matches!(s, Stroke::Named(NamedKey::Down, _) | Stroke::Char('j'));
        let close = matches!(s, Stroke::Named(NamedKey::Escape, _) | Stroke::Char('q'));
        let count = self.items();
        match &mut self.overlay {
            Some(Overlay::Keys { top }) => match s {
                _ if up => *top = top.saturating_sub(1),
                _ if down => *top = top.saturating_add(1),
                Stroke::Named(NamedKey::PageDown, _) => *top = top.saturating_add(10),
                Stroke::Named(NamedKey::PageUp, _) => *top = top.saturating_sub(10),
                Stroke::Named(NamedKey::Home, _) => *top = 0,
                _ if close || *s == Stroke::Char('?') => self.overlay = None,
                _ => {}
            },
            Some(Overlay::Note { .. }) => {
                if close || matches!(s, Stroke::Named(NamedKey::Enter, _)) {
                    self.close_overlay();
                }
            }
            Some(Overlay::Remove { folder }) => match s {
                Stroke::Char('y') => {
                    let f = folder.clone();
                    self.overlay = None;
                    self.effects.push(Effect::Remove(f));
                }
                Stroke::Char('n') => self.overlay = None,
                _ if close => self.overlay = None,
                _ => {}
            },
            Some(
                Overlay::Where { sel, .. } | Overlay::Which { sel, .. } | Overlay::Add { sel, .. },
            ) => match s {
                _ if up => *sel = sel.saturating_sub(1),
                _ if down => *sel = (*sel + 1).min(count.saturating_sub(1)),
                Stroke::Named(NamedKey::Enter, _) => {
                    let i = *sel;
                    self.choose(i, now);
                }
                Stroke::Char(c @ '1'..='9') => {
                    let i = (*c as usize) - ('1' as usize);
                    if i < count {
                        self.choose(i, now);
                    }
                }
                _ if close => self.close_overlay(),
                _ => {}
            },
            None => {}
        }
    }

    /// Closes what lies over the page. Without a location there is nothing
    /// under the first question: closing it leaves.
    fn close_overlay(&mut self) {
        let asked = matches!(self.overlay, Some(Overlay::Add { .. }));
        self.overlay = None;
        if self.settings.folders.is_empty() {
            if asked {
                self.effects.push(Effect::Leave);
            } else {
                self.ask_for_location();
            }
        }
    }

    fn choose(&mut self, i: usize, now: Instant) {
        match self.overlay.clone() {
            Some(Overlay::Where { what, dir, .. }) => {
                let Some(place) = Place::ALL.get(i).copied() else {
                    return;
                };
                if let Some(why) = self.places.why_not(place).map(str::to_owned) {
                    self.say(why, false, now);
                    return;
                }
                self.overlay = None;
                let name = self.name_of(&dir);
                self.effects.push(Effect::Open {
                    what,
                    place,
                    dir,
                    name,
                });
            }
            Some(Overlay::Which {
                items, dir, ask, ..
            }) => {
                let Some(what) = items.get(i).cloned() else {
                    return;
                };
                self.overlay = None;
                // The list may have changed under the question: it was asked
                // about this folder.
                if self.current().is_none_or(|n| n.path != dir) {
                    self.say("The row is not there any more.", false, now);
                    return;
                }
                self.open(what, ask, now);
            }
            Some(Overlay::Add { .. }) => {
                let Some(c) = self.add_choices().into_iter().nth(i) else {
                    return;
                };
                match (c.why_not, c.folder) {
                    (Some(why), _) => self.say(why, false, now),
                    (None, Some(f)) => {
                        self.overlay = None;
                        self.effects.push(Effect::Add(f));
                    }
                    (None, None) => {
                        self.overlay = Some(Overlay::Add {
                            sel: i,
                            path: Some(LineEdit::default()),
                            problem: None,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    fn name_of(&self, dir: &Path) -> String {
        self.snap
            .nodes
            .iter()
            .find(|n| n.path == *dir)
            .map_or_else(|| self.shown_path(dir), |n| n.name.clone())
    }

    /// A folder as a person reads it, with `~` for the home folder.
    #[must_use]
    pub fn shown_path(&self, p: &Path) -> String {
        let clean = crabitty_core::status_bar::clip(&p.to_string_lossy(), 4096);
        crabitty_tui::app::status::folder_text(&clean, self.home.as_deref())
    }

    fn add_typed(&mut self, typed: &str) {
        let typed = typed.trim();
        let refuse = |app: &mut Self, why: &str| {
            app.location_refused(Path::new(typed), why.to_owned());
        };
        if typed.is_empty() {
            refuse(self, "Type the path of a folder.");
            return;
        }
        let p = Path::new(typed);
        let full = match (p.strip_prefix("~"), &self.home, &self.cwd) {
            (Ok(rest), Some(home), _) if rest.as_os_str().is_empty() => PathBuf::from(home),
            (Ok(rest), Some(home), _) => Path::new(home).join(rest),
            _ if p.is_absolute() => p.to_owned(),
            (_, _, Some(cwd)) => cwd.join(p),
            _ => {
                refuse(self, "Type the whole path of the folder.");
                return;
            }
        };
        self.overlay = None;
        self.effects.push(Effect::Add(full));
    }

    // ------------------------------------------------------------- pointer

    fn mouse(&mut self, m: MouseEvent, now: Instant) {
        if m.kind != MouseEventKind::Press || self.too_small() {
            return;
        }
        let hit = self
            .hits
            .iter()
            .rev()
            .find(|(r, _)| {
                m.col >= r.x && m.col - r.x < r.cols && m.row >= r.y && m.row - r.y < r.rows
            })
            .map(|(_, h)| *h);
        match m.button {
            Some(MouseButton::WheelUp) => self.wheel(-3, hit),
            Some(MouseButton::WheelDown) => self.wheel(3, hit),
            Some(MouseButton::Left) => self.press(hit, now),
            _ => {}
        }
    }

    fn wheel(&mut self, by: i16, hit: Option<Hit>) {
        match &mut self.overlay {
            Some(Overlay::Keys { top }) => {
                *top = top.saturating_add_signed(by);
                return;
            }
            Some(_) => return,
            None => {}
        }
        if self.page == Page::Activity {
            self.named_top = self.named_top.saturating_add_signed(by);
        } else if self.detail_page || hit == Some(Hit::Detail) {
            self.detail_scroll = self.detail_scroll.saturating_add_signed(by);
        } else {
            let most = self.rows.len().saturating_sub(self.list_height());
            self.top = self.top.saturating_add_signed(isize::from(by)).min(most);
            self.tell_visible();
        }
    }

    fn press(&mut self, hit: Option<Hit>, now: Instant) {
        if self.overlay.is_some() {
            match hit {
                Some(Hit::Item(i)) => self.choose(i, now),
                Some(Hit::Panel) => {}
                // Beside it: as Escape, but never out of the program.
                _ if self.settings.folders.is_empty() => {}
                _ => self.overlay = None,
            }
            return;
        }
        match hit {
            Some(Hit::Page(p)) => self.show_page(p),
            Some(Hit::Head(s)) => self.sort_by(s, now),
            Some(Hit::Fold(i)) => {
                self.go(i, now);
                self.open_or_close(now);
            }
            Some(Hit::Row(i)) if i == self.cursor => self.open(What::Shell, false, now),
            Some(Hit::Row(i)) => self.go(i, now),
            Some(Hit::Day(d)) => self.day = d.min(29),
            Some(Hit::Named(i)) if i == self.named => self.go_to_named(now),
            Some(Hit::Named(i)) => self.named = i,
            _ => {}
        }
    }

    /// Whether another repository was chosen on the activity page since it
    /// was drawn (the wheel alone leaves the choice out of view).
    pub(super) fn named_moved(&self) -> bool {
        self.named != self.named_drawn
    }

    /// Draws the whole screen.
    pub fn draw(&mut self, canvas: &mut crabitty_tui::canvas::Canvas) {
        self.hits = draw::screen(self, canvas);
        self.named_drawn = self.named;
    }
}

/// A key as the screen reads it: the character typed, or the key itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stroke {
    Char(char),
    Ctrl(char),
    /// And whether Shift is held.
    Named(NamedKey, bool),
    Other,
}

impl Stroke {
    fn of(ev: &KeyEvent) -> Self {
        let held = |m| ev.mods.contains(m);
        if held(Modifiers::ALT) || held(Modifiers::SUPER) {
            return Self::Other;
        }
        match ev.key {
            Key::Char(c) if held(Modifiers::CTRL) => Self::Ctrl(c),
            Key::Char(c) => Self::Char(ev.text.chars().next().unwrap_or(c)),
            Key::Named(NamedKey::Keypad(k)) => match k {
                KeypadKey::Enter => Self::Named(NamedKey::Enter, held(Modifiers::SHIFT)),
                KeypadKey::Left => Self::Named(NamedKey::Left, false),
                KeypadKey::Right => Self::Named(NamedKey::Right, false),
                KeypadKey::Up => Self::Named(NamedKey::Up, false),
                KeypadKey::Down => Self::Named(NamedKey::Down, false),
                KeypadKey::PageUp => Self::Named(NamedKey::PageUp, false),
                KeypadKey::PageDown => Self::Named(NamedKey::PageDown, false),
                KeypadKey::Home => Self::Named(NamedKey::Home, false),
                KeypadKey::End => Self::Named(NamedKey::End, false),
                KeypadKey::Add => Self::Char('+'),
                KeypadKey::Subtract => Self::Char('-'),
                KeypadKey::Divide => Self::Char('/'),
                KeypadKey::Digit(d @ 0..=9) => Self::Char(char::from(b'0' + d)),
                _ => Self::Other,
            },
            Key::Named(k) => Self::Named(k, held(Modifiers::SHIFT)),
        }
    }
}

/// Why the settings were not edited, and whether writing the lines by hand
/// helps.
fn edit_reason(e: &EditError) -> (String, bool) {
    let p = |p: &Path| crabitty_core::status_bar::clip(&p.to_string_lossy(), 1024);
    match e {
        EditError::NotRegularFile(f) => (
            format!(
                "The config file {} is a link or not an ordinary file, so it is left alone.",
                p(f)
            ),
            true,
        ),
        EditError::LocalOverrides(f) => (
            format!(
                "The file {} sets the locations too and wins, so a change in the config file \
                 would do nothing.",
                p(f)
            ),
            true,
        ),
        EditError::DoesNotLoad(why) => (
            format!(
                "The config file has an error, which has to be put right first: {}",
                text::sentence(why)
            ),
            false,
        ),
        EditError::KeptChanging => (
            "The config file kept changing while it was edited. Try again.".to_owned(),
            false,
        ),
        EditError::Refused(why) => (text::sentence(why), false),
        EditError::Io(why) => (
            format!(
                "The config file could not be read or written: {}",
                text::sentence(why)
            ),
            true,
        ),
    }
}
