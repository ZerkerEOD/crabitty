//! The plugin part against a host made here: panes, a clock that the test
//! moves, and the answers of the test. No repository, no git, no window.

use std::collections::HashMap;

use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::own::{RepositoryState, StatusIcon};
use crabitty_plugin_rpc::remote::PaneInfo;

use super::super::mark::Tone;
use super::*;

type State = Result<Option<RepositoryState>, WitError>;
/// Arguments, folder, place and window of a screen that was opened.
type Opened = (Vec<String>, Option<String>, Placement, Option<u64>);

struct Fake {
    now: u64,
    settings: Vec<(String, String)>,
    panes: Vec<PaneInfo>,
    states: HashMap<u64, State>,
    /// How long a question takes.
    took: u64,
    /// The questions: when and for which pane.
    asked: Vec<(u64, u64)>,
    /// Questions since the host's call began.
    in_call: usize,
    kinds: Vec<u8>,
    /// Running timers: id, when, and how often.
    timers: Vec<(u64, u64, Option<u64>)>,
    next: u64,
    shown: HashMap<u64, Shown>,
    draws: usize,
    opened: Vec<Opened>,
    answer: Result<u64, WitError>,
}

impl Host for Fake {
    fn now_ms(&mut self) -> u64 {
        self.now
    }
    fn log(&mut self, _: &str) {}
    fn subscribe(&mut self, kinds: u8) -> Result<(), WitError> {
        self.kinds.push(kinds);
        Ok(())
    }
    fn settings(&mut self) -> Option<Vec<(String, String)>> {
        Some(self.settings.clone())
    }
    fn panes(&mut self) -> Vec<PaneInfo> {
        self.panes.clone()
    }
    fn pane(&mut self, id: u64) -> Option<PaneInfo> {
        self.panes.iter().find(|p| p.id == id).cloned()
    }
    fn pane_state(&mut self, id: u64) -> State {
        self.asked.push((self.now, id));
        self.in_call += 1;
        self.now += self.took;
        self.states.get(&id).cloned().unwrap_or(Ok(None))
    }
    fn open(
        &mut self,
        args: &[String],
        folder: Option<&str>,
        placement: Placement,
        window: Option<u64>,
    ) -> Result<u64, WitError> {
        self.opened
            .push((args.to_vec(), folder.map(str::to_owned), placement, window));
        self.answer.clone()
    }
    fn show(&mut self, window: u64, item: Option<&Shown>) {
        self.draws += 1;
        match item {
            Some(s) => self.shown.insert(window, s.clone()),
            None => self.shown.remove(&window),
        };
    }
    fn timer(&mut self, ms: u32, repeat: bool) -> Option<u64> {
        assert!(ms >= 100, "the host refuses a shorter one");
        self.next += 1;
        let ms = u64::from(ms);
        self.timers
            .push((self.next, self.now + ms, repeat.then_some(ms)));
        Some(self.next)
    }
    fn cancel(&mut self, id: u64) {
        self.timers.retain(|t| t.0 != id);
    }
}

/// A folder of this system.
fn dir(name: &str) -> String {
    if cfg!(windows) {
        format!("C:/{name}")
    } else {
        format!("/{name}")
    }
}

/// The folder as a pane reports it.
fn reported(name: &str) -> String {
    if cfg!(windows) {
        format!("/C:/{name}")
    } else {
        format!("/{name}")
    }
}

fn repo(branch: &str) -> State {
    Ok(Some(RepositoryState {
        root: dir(branch),
        branch: Some(branch.to_owned()),
        state_read: true,
        ..RepositoryState::default()
    }))
}

struct World {
    h: Fake,
    app: App,
}

impl World {
    /// Panes 1 and 2 in window 1, 3 in window 2; 1 has the focus.
    fn new() -> Self {
        let pane = |id: u64, window: u64| PaneInfo {
            id,
            window,
            cwd: Some(reported("w")),
            focused: id == 1,
            ..PaneInfo::default()
        };
        Self {
            h: Fake {
                now: 1_000,
                settings: Vec::new(),
                panes: vec![pane(1, 1), pane(2, 1), pane(3, 2)],
                states: [(1, repo("one")), (2, repo("two")), (3, repo("three"))].into(),
                took: 0,
                asked: Vec::new(),
                in_call: 0,
                kinds: Vec::new(),
                timers: Vec::new(),
                next: 0,
                shown: HashMap::new(),
                draws: 0,
                opened: Vec::new(),
                answer: Ok(9),
            },
            app: App::default(),
        }
    }

    fn set(&mut self, key: &str, value: &str) {
        self.h.settings.retain(|(k, _)| k != key);
        self.h.settings.push((key.to_owned(), value.to_owned()));
    }

    /// Started, and the first question answered.
    fn started() -> Self {
        let mut w = Self::new();
        w.app.activate(&mut w.h);
        w.pass(200);
        w
    }

    /// Time goes on, and the timers run.
    fn pass(&mut self, ms: u64) {
        let end = self.h.now + ms;
        while let Some(i) = (0..self.h.timers.len())
            .filter(|i| self.h.timers[*i].1 <= end)
            .min_by_key(|i| self.h.timers[*i].1)
        {
            let (id, at, every) = self.h.timers[i];
            self.h.now = self.h.now.max(at);
            match every {
                Some(ms) => self.h.timers[i].1 = self.h.now + ms,
                None => {
                    self.h.timers.remove(i);
                }
            }
            self.h.in_call = 0;
            self.app.on_timer(&mut self.h, id);
            self.one_question();
        }
        self.h.now = self.h.now.max(end);
    }

    fn events(&mut self, batch: &[Event]) {
        self.h.in_call = 0;
        self.app.on_events(&mut self.h, batch);
        self.one_question();
    }

    /// The host waits 10 seconds for a call and git may take 5.
    fn one_question(&self) {
        assert!(self.h.in_call <= 1, "{} in one call", self.h.in_call);
    }

    fn focus(&mut self, pane: u64) {
        for p in &mut self.h.panes {
            p.focused = p.id == pane;
        }
        self.events(&[Event::Focused(pane)]);
    }

    fn text(&self, window: u64) -> Option<&str> {
        self.h.shown.get(&window).map(|s| s.text.as_str())
    }

    fn run(&mut self, id: &str, arg: Option<&str>) -> Result<(), String> {
        self.app.run_action(&mut self.h, id, arg, Some(1), Some(1))
    }
}

// Broken, the mark would come only after the person changed panes, or the
// start of the plugin would wait for git.
#[test]
fn the_focused_pane_has_its_mark_shortly_after_the_start() {
    let mut w = World::new();
    w.app.activate(&mut w.h);
    assert_eq!(w.h.asked, [], "not while the host waits for the start");
    assert_eq!(w.h.kinds, [PANES | PANE_STATE | SETTINGS]);
    w.pass(200);
    assert_eq!(w.text(1), Some("one"));
    assert_eq!(w.h.shown[&1].icon, StatusIcon::Branch);
    assert_eq!(w.text(2), None, "its pane is not known");
}

// Broken, a window would keep the branch of a pane that lost the focus, or
// lose its mark while another window is in use.
#[test]
fn each_window_follows_its_own_focused_pane() {
    let mut w = World::started();
    w.pass(1_000);
    w.focus(2);
    assert_eq!(w.text(1), Some("two"));
    w.pass(1_000);
    w.focus(3);
    assert_eq!((w.text(1), w.text(2)), (Some("two"), Some("three")));
    // A pane in no repository: no mark.
    w.h.states.insert(3, Ok(None));
    w.pass(6_000);
    assert_eq!((w.text(1), w.text(2)), (Some("two"), None));
    // Its folder changes to a repository.
    w.h.states.insert(3, repo("four"));
    w.events(&[Event::Folder(3)]);
    w.pass(1_000);
    assert_eq!(w.text(2), Some("four"));
    // The pane closes, and the window has another one without the focus.
    w.h.panes.retain(|p| p.id != 3);
    w.events(&[Event::Closed(3)]);
    assert_eq!(w.text(2), None);
}

// Broken, closing the focused tab would take the branch away until git has
// answered again for the pane that got the focus, although its branch is
// known: the mark would blink at every closed tab.
#[test]
fn a_closed_pane_leaves_the_mark_of_the_one_that_takes_over() {
    let mut w = World::started();
    w.pass(1_000);
    w.focus(2);
    assert_eq!(w.text(1), Some("two"));
    // No question can be asked now: the last one was this instant.
    let asked = w.h.asked.len();
    w.h.panes.retain(|p| p.id != 2);
    for p in &mut w.h.panes {
        p.focused = p.id == 1;
    }
    w.events(&[Event::Focused(1), Event::Closed(2)]);
    assert_eq!(w.h.asked.len(), asked, "too soon for another question");
    assert_eq!(
        w.text(1),
        Some("one"),
        "what is known of pane 1 shows at once"
    );
    // The other order of the same batch.
    let mut w = World::started();
    w.pass(1_000);
    w.focus(2);
    w.h.panes.retain(|p| p.id != 2);
    for p in &mut w.h.panes {
        p.focused = p.id == 1;
    }
    w.events(&[Event::Closed(2), Event::Focused(1)]);
    assert_eq!(w.text(1), Some("one"));
    // A closed pane with nothing taking over still takes its mark along.
    let mut w = World::started();
    w.pass(1_000);
    w.h.panes.retain(|p| p.id != 1);
    w.events(&[Event::Closed(1)]);
    assert_eq!(w.text(1), None);
}

// Broken, moving the pointer over many panes would start git for each of
// them, or a pane would show the branch of the one before it.
#[test]
fn at_most_two_questions_a_second() {
    let mut w = World::started();
    w.pass(1_000);
    let before = w.h.asked.len();
    for _ in 0..5 {
        w.focus(2);
        w.focus(1);
        w.pass(20);
    }
    w.focus(2);
    assert_eq!(w.h.asked.len(), before + 1);
    // Known already: the right branch while the question waits.
    assert_eq!(w.text(1), Some("two"));
    w.focus(3);
    assert_eq!(w.text(2), None, "not known yet");
    w.pass(3_000);
    assert_eq!((w.text(1), w.text(2)), (Some("two"), Some("three")));
    for two in w.h.asked.windows(2) {
        assert!(two[1].0 - two[0].0 >= SPACING, "{:?}", w.h.asked);
    }
}

// Broken, a change made in the repository would never show, or git would
// run every five seconds for windows nobody uses.
#[test]
fn the_tick_asks_for_the_window_in_use_only() {
    let mut w = World::started();
    w.h.states.insert(
        1,
        Ok(Some(RepositoryState {
            changed: 2,
            ..repo("one").unwrap().unwrap()
        })),
    );
    w.pass(5_000);
    assert_eq!(w.text(1), Some("one ~2"));
    assert_eq!(w.h.shown[&1].tone, Tone::Warning);
    // The same answer is not sent again.
    let draws = w.h.draws;
    w.pass(10_000);
    assert_eq!(w.h.draws, draws);
    // Another application has the keyboard.
    for p in &mut w.h.panes {
        p.focused = false;
    }
    let before = w.h.asked.len();
    w.pass(60_000);
    assert_eq!(w.h.asked.len(), before);
    assert_eq!(w.text(1), Some("one ~2"), "it stays");
}

// Broken, a refused question would be repeated at once, again and again, or
// never.
#[test]
fn one_too_many_waits_for_the_next_tick() {
    let mut w = World::started();
    w.pass(1_000);
    w.h.states.insert(2, Err(WitError::Limited));
    w.focus(2);
    let before = w.h.asked.len();
    assert_eq!(w.text(1), None, "not the other pane's branch");
    w.pass(3_000);
    assert_eq!(w.h.asked.len(), before);
    w.h.states.insert(2, repo("two"));
    w.pass(3_000);
    assert_eq!(w.text(1), Some("two"));
}

// Broken, a repository that takes git seconds would keep it busy all the
// time the window is in use.
#[test]
fn a_slow_repository_is_asked_for_less_often() {
    let mut w = World::started();
    w.h.took = 3_000;
    let before = w.h.asked.len();
    w.pass(60_000);
    let n = w.h.asked.len() - before;
    assert!((1..=3).contains(&n), "{n} questions in a minute");
}

// Broken, a pane on another computer would show the branch of a folder
// here that has the same path, or give it to the screen.
#[test]
fn a_folder_elsewhere_has_no_mark_and_is_not_given_on() {
    let mut w = World::new();
    w.h.states
        .insert(1, Err(WitError::Unsupported("elsewhere".into())));
    w.app.activate(&mut w.h);
    w.pass(200);
    assert_eq!(w.text(1), None);
    w.run("open", None).unwrap();
    let (args, folder, ..) = &w.h.opened[0];
    assert_eq!((&args[..], folder), (&["screen".to_owned()][..], &None));
}

// Broken, switched off, the plugin would still have git run, or leave a
// mark that never changes; switched on again it would need a new start.
#[test]
fn the_setting_applies_at_once() {
    let mut w = World::started();
    w.set("branch_mark", "false");
    w.events(&[Event::Settings]);
    assert_eq!(w.text(1), None);
    assert_eq!(w.h.kinds.last(), Some(&SETTINGS));
    assert_eq!(w.h.timers, [], "no timer");
    let before = w.h.asked.len();
    w.focus(2);
    w.pass(20_000);
    assert_eq!(w.h.asked.len(), before, "no question");
    w.set("branch_mark", "true");
    w.events(&[Event::Settings]);
    w.pass(200);
    assert_eq!(w.text(1), Some("two"));
    // The event comes for every change of the config: nothing starts twice.
    w.events(&[Event::Settings]);
    assert_eq!(w.h.timers.iter().filter(|t| t.2.is_some()).count(), 1);
}

// Broken, the plugin would do something with the setting off from the
// start.
#[test]
fn off_from_the_start_nothing_runs() {
    let mut w = World::new();
    w.set("branch_mark", "false");
    w.app.activate(&mut w.h);
    w.pass(20_000);
    assert_eq!((w.h.asked.len(), w.h.draws), (0, 0));
    assert_eq!(w.h.timers, []);
}

// Broken, the screen would open at the wrong place, on the wrong page or
// without the folder.
#[test]
fn the_actions_open_the_screen() {
    let mut w = World::started();
    let asked = w.h.asked.len();
    w.run("open", None).unwrap();
    assert_eq!(w.h.asked.len(), asked, "the folder is known already");
    let words = |w: &[&str]| -> Vec<String> { w.iter().map(|s| (*s).to_owned()).collect() };
    let here = dir("w");
    assert_eq!(
        w.h.opened.pop().unwrap(),
        (
            words(&["screen", "--at", &here]),
            Some(here.clone()),
            Placement::NewTab,
            Some(1)
        )
    );
    w.run("activity", None).unwrap();
    assert_eq!(
        w.h.opened.pop().unwrap().0,
        words(&["screen", "--at", &here, "--page", "activity"])
    );
    // A press on the mark gives the repository's folder.
    let action = w.h.shown[&1].action.clone();
    let (id, arg) = action.split_once(':').unwrap();
    w.run(id, Some(arg)).unwrap();
    assert_eq!(w.h.opened.pop().unwrap().1, Some(dir("one")));
    for (value, want) in [
        ("\"split\"", Placement::SplitRight),
        ("\"window\"", Placement::NewWindow),
        ("\"here\"", Placement::NewTab),
        ("'tab'", Placement::NewTab),
        ("nonsense", Placement::NewTab),
    ] {
        w.set("open_in", value);
        w.events(&[Event::Settings]);
        w.run("open", None).unwrap();
        assert_eq!(w.h.opened.pop().unwrap().2, want, "{value}");
    }
    assert!(w.run("other", None).is_err());
    for bad in ["", "folder", "~/x", "/a\nb"] {
        assert!(w.run("open", Some(bad)).is_err(), "{bad:?}");
    }
    assert_eq!(w.h.opened, []);
}

// Broken, the screen would not get the folder with the mark switched off,
// or the plugin would remember folders it is no longer told about.
#[test]
fn the_folder_is_asked_for_when_the_mark_is_off() {
    let mut w = World::new();
    w.set("branch_mark", "false");
    w.app.activate(&mut w.h);
    for n in 1..=2 {
        w.run("open", None).unwrap();
        assert_eq!(w.h.opened.pop().unwrap().1, Some(dir("w")));
        assert_eq!(w.h.asked.len(), n);
    }
    assert!(w.app.known.is_empty());
    assert_eq!(w.h.draws, 0);
}

// Broken, a repository that takes git seconds would use up the time the
// host gives the action, and the plugin would be stopped for it.
#[test]
fn after_a_slow_answer_the_screen_opens_from_a_call_of_its_own() {
    let mut w = World::new();
    w.set("branch_mark", "false");
    w.app.activate(&mut w.h);
    w.h.took = 4_900;
    w.run("open", None).unwrap();
    assert_eq!(w.h.opened, []);
    w.pass(200);
    assert_eq!(w.h.opened.len(), 1);
    assert_eq!(w.h.opened[0].1, Some(dir("w")));
}

// Broken, the person would press the key and never learn why nothing
// happened, or the reason would stay in the place of the branch.
#[test]
fn a_refusal_is_told_for_eight_seconds() {
    let mut w = World::started();
    w.h.answer = Err(WitError::Other("there is no room for a split".into()));
    w.run("open", None).unwrap();
    let s = &w.h.shown[&1];
    assert_eq!((s.icon, s.tone), (StatusIcon::Alert, Tone::Warning));
    assert_eq!(
        s.tooltip,
        "Repositories did not open: there is no room for a split."
    );
    w.pass(7_500);
    assert_eq!(w.text(1), Some("Repositories did not open"));
    w.pass(1_000);
    assert_eq!(w.text(1), Some("one"));
    // A second refusal counts its own eight seconds.
    w.run("open", None).unwrap();
    w.pass(5_000);
    w.run("open", None).unwrap();
    w.pass(5_000);
    assert_eq!(w.text(1), Some("Repositories did not open"));
    w.pass(4_000);
    assert_eq!(w.text(1), Some("one"));
    // The host's word for a window that did open.
    w.h.answer = Err(WitError::Other(
        crabitty_core::plugins::OPENED_IN_NEW_WINDOW.into(),
    ));
    w.run("open", None).unwrap();
    assert_eq!(w.text(1), Some("one"));
}

// Broken, a pane moved to another window would leave its branch behind in
// the first.
#[test]
fn a_moved_pane_takes_its_mark_along() {
    let mut w = World::started();
    w.pass(1_000);
    w.h.panes[0].window = 2;
    w.events(&[Event::Focused(1)]);
    assert_eq!((w.text(1), w.text(2)), (None, Some("one")));
    // Moved without the focus: found out when it is asked for.
    w.pass(1_000);
    w.h.panes[0].window = 1;
    w.pass(5_000);
    assert_eq!(w.text(2), None);
}

// Broken, events lost in a flood would leave the mark on a pane that is
// gone.
#[test]
fn after_lost_events_the_panes_are_looked_at_again() {
    let mut w = World::started();
    w.pass(1_000);
    w.h.panes.remove(0);
    w.h.panes[0].focused = true;
    w.events(&[Event::Lost]);
    assert_eq!(w.text(1), Some("two"));
}
