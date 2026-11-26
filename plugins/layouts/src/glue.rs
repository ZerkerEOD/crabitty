//! The component: host calls around the rules of [`crate::names`],
//! [`crate::keep_last`] and [`crate::text`].
//!
//! - `save`: asks for a name, checks it, asks before an existing layout is
//!   replaced, and saves the open windows (never with a program).
//! - `apply`: the saved layouts to choose from (or the one named in the
//!   action's argument), then opens it.
//! - `restore`: brings back the windows from last time, or says there are
//!   none. The palette lists it only while there are some: the host tells
//!   the plugin once at its start, and the plugin looks again after windows
//!   open. The question at start is the core's, not the plugin's.
//! - The layout `last`, when the setting is on: window events lead to one
//!   save after a quiet time, at most one attempt per cooldown.
//!
//! Every result shows in the status bar for a few seconds (a component has
//! no other message inside the window); a failed save of `last` is also a
//! desktop notification, as nothing the user did led to it.

use std::cell::RefCell;

use crabitty_plugin_sdk::ui::{self, Confirm, Pick, PickItem, PromptId, Status, TextPrompt, Tone};
use crabitty_plugin_sdk::windows::{self, WindowEvent};
use crabitty_plugin_sdk::{
    ActionContext, Activation, Error, Event, Plugin, UiEvent, events, log, palette, settings,
    timers,
};

use crate::keep_last::{DEFAULT_WAIT_SECONDS, KeepLast, Outcome, Step};
use crate::names::{LAST, check_name};
use crate::text::{self, Op, Shown};

/// The status item of the manifest that shows results.
pub const STATUS_ITEM: &str = "result";
/// How long a result stays in the status bar.
pub const STATUS_MS: u32 = 8_000;
/// The setting that turns the layout `last` on.
pub const KEEP_LAST: &str = "keep_last";
/// The setting with the quiet time in seconds.
pub const LAST_WAIT: &str = "last_wait_seconds";

/// An open question.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ask {
    /// The name for a new layout.
    Name(PromptId),
    /// Whether to replace the layout of this name.
    Replace(PromptId, String),
    /// Which layout to open.
    Choose(PromptId),
}

#[derive(Default)]
struct State {
    ask: Option<Ask>,
    keep: KeepLast,
    quiet_timer: Option<u64>,
    cooldown_timer: Option<u64>,
    status_timer: Option<u64>,
    /// The palette lists the restore entry.
    restore_listed: bool,
    /// A failed save of `last` was told; told again only after a success.
    last_failed: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

// ------------------------------------------------------------ results

fn show(st: &mut State, shown: &Shown) {
    log::info(&shown.sentence);
    let tone = if shown.warning {
        Tone::Warning
    } else {
        Tone::Normal
    };
    if let Err(e) = Status::new(shown.line.clone())
        .tooltip(shown.sentence.clone())
        .tone(tone)
        .set(STATUS_ITEM)
    {
        log::warn(&format!("no status line: {e}"));
        return;
    }
    if let Some(t) = st.status_timer.take() {
        timers::cancel(t);
    }
    st.status_timer = timers::after(STATUS_MS).ok();
}

// ------------------------------------------------------------ restore

/// Lists or unlists the palette entry that brings back the windows from
/// last time.
fn list_restore(st: &mut State, on: bool) {
    let entries = if on {
        vec![palette::entry("restore", None, text::RESTORE_ENTRY)]
    } else {
        Vec::new()
    };
    match palette::set(&entries) {
        Ok(()) => st.restore_listed = on,
        Err(e) => log::warn(&format!("palette: {e}")),
    }
}

fn restore(st: &mut State) {
    let pending = match windows::restore_pending() {
        Ok(n) => n,
        Err(e) => return show(st, &text::failed(Op::Restore, None, &e)),
    };
    if pending == 0 {
        list_restore(st, false);
        return show(st, &text::nothing_to_restore());
    }
    match windows::restore() {
        Ok(0) => {
            list_restore(st, false);
            show(st, &text::nothing_to_restore());
        }
        Ok(n) => {
            list_restore(st, false);
            show(st, &text::restoring(n));
        }
        Err(e) => show(st, &text::failed(Op::Restore, None, &e)),
    }
}

// --------------------------------------------------------------- save

fn ask_name(st: &mut State, label: &str, initial: &str) {
    match TextPrompt::new(label).initial(initial).open() {
        Ok(pid) => st.ask = Some(Ask::Name(pid)),
        Err(e) => show(st, &text::failed(Op::Save, None, &e)),
    }
}

fn ask_replace(st: &mut State, name: String) {
    let (title, detail) = text::replace_question(&name);
    match Confirm::new(title)
        .detail(detail)
        .accept_label(text::REPLACE)
        .destructive()
        .open()
    {
        Ok(pid) => st.ask = Some(Ask::Replace(pid, name)),
        Err(e) => show(st, &text::failed(Op::Save, Some(&name), &e)),
    }
}

/// Saves the open windows as `name`, asking first when the name is taken.
fn save_named(st: &mut State, name: String) {
    // A layout that cannot be read is not listed; the host's own check
    // below still finds its file, and the question follows.
    let taken = windows::layouts().is_ok_and(|all| all.iter().any(|l| l.name == name));
    if taken {
        return ask_replace(st, name);
    }
    match windows::save_layout(&name, false) {
        Ok(()) => show(st, &text::saved(&name)),
        Err(e) if text::is_taken(&e) => ask_replace(st, name),
        Err(e) => show(st, &text::failed(Op::Save, Some(&name), &e)),
    }
}

fn replace(st: &mut State, name: &str) {
    match windows::save_layout(name, true) {
        Ok(()) => show(st, &text::saved(name)),
        Err(e) => show(st, &text::failed(Op::Save, Some(name), &e)),
    }
}

// -------------------------------------------------------------- apply

fn apply(st: &mut State, name: &str) {
    match windows::apply_layout(name) {
        Ok(n) => show(st, &text::applied(name, n)),
        Err(e) => show(st, &text::failed(Op::Apply, Some(name), &e)),
    }
}

fn choose(st: &mut State) {
    let all = match windows::layouts() {
        Ok(all) => all,
        Err(e) => return show(st, &text::failed(Op::List, None, &e)),
    };
    if all.is_empty() {
        return show(st, &text::no_layouts());
    }
    let items = all.iter().map(|l| {
        PickItem::new(l.name.clone(), l.name.clone())
            .detail(text::layout_detail(l.windows, l.panes, l.programs))
    });
    match Pick::new().items(items).open() {
        Ok(pid) => st.ask = Some(Ask::Choose(pid)),
        Err(e) => show(st, &text::failed(Op::Apply, None, &e)),
    }
}

// ---------------------------------------------------------- last

fn read_settings(st: &mut State) {
    let (on, wait) = match settings::get_all() {
        Ok(s) => (
            s.bool(KEEP_LAST).unwrap_or(false),
            s.integer(LAST_WAIT)
                .unwrap_or(i64::from(DEFAULT_WAIT_SECONDS)),
        ),
        Err(e) => {
            log::warn(&format!("settings: {e}"));
            (false, i64::from(DEFAULT_WAIT_SECONDS))
        }
    };
    let steps = st.keep.configure(on, wait);
    run(st, steps);
}

fn save_last(st: &mut State) -> Outcome {
    match windows::list() {
        Ok(open) if open.is_empty() => return Outcome::Skipped,
        Ok(_) => {}
        Err(Error::Limited) => return Outcome::Limited,
        Err(e) => {
            log::warn(&format!("the open windows were not listed: {e}"));
            return Outcome::Failed;
        }
    }
    match windows::save_layout(LAST, true) {
        Ok(()) => {
            st.last_failed = false;
            log::info("saved the layout last");
            Outcome::Saved
        }
        Err(Error::Limited) => {
            log::info("the layout last waits: too many saves");
            Outcome::Limited
        }
        Err(e) => {
            log::warn(&format!("the layout last was not saved: {e}"));
            if !st.last_failed {
                st.last_failed = true;
                let shown = text::failed(Op::Save, Some(LAST), &e);
                if let Err(e) = ui::notify(text::LAST_FAILED_TITLE, &shown.sentence) {
                    log::warn(&format!("no notification: {e}"));
                }
            }
            Outcome::Failed
        }
    }
}

fn restart(timer: &mut Option<u64>, ms: u32) {
    if let Some(t) = timer.take() {
        timers::cancel(t);
    }
    match timers::after(ms) {
        Ok(t) => *timer = Some(t),
        Err(e) => log::warn(&format!("no timer: {e}")),
    }
}

/// Carries out the rule's steps, and the steps that follow from them.
fn run(st: &mut State, steps: Vec<Step>) {
    let mut todo = steps;
    while !todo.is_empty() {
        let mut next = Vec::new();
        for step in todo {
            match step {
                Step::StartQuiet(ms) => restart(&mut st.quiet_timer, ms),
                Step::StopQuiet => {
                    if let Some(t) = st.quiet_timer.take() {
                        timers::cancel(t);
                    }
                }
                Step::StartCooldown(ms) => restart(&mut st.cooldown_timer, ms),
                Step::Save => {
                    let outcome = save_last(st);
                    next.extend(st.keep.saved(outcome));
                }
            }
        }
        todo = next;
    }
}

// ------------------------------------------------------------ the plugin

/// The plugin.
pub struct Layouts;

impl Plugin for Layouts {
    fn activate(_: Activation) -> Result<(), String> {
        if let Err(e) = events::subscribe(events::Kinds::SETTINGS) {
            log::warn(&format!("no settings events: {e}"));
        }
        with(|st| {
            // An entry kept from an earlier run is not to be trusted: the
            // host says at once when there is something to bring back.
            list_restore(st, false);
            read_settings(st);
        });
        Ok(())
    }

    fn run_action(id: String, argument: Option<String>, _: ActionContext) -> Result<(), String> {
        with(|st| match id.as_str() {
            "save" => {
                ask_name(st, text::NAME_PROMPT, "");
                Ok(())
            }
            "apply" => {
                match argument.as_deref().map(check_name) {
                    None => choose(st),
                    Some(Ok(name)) => apply(st, name),
                    Some(Err(p)) => {
                        let shown = text::failed(Op::Apply, None, &Error::Invalid(p.sentence()));
                        show(st, &shown);
                    }
                }
                Ok(())
            }
            "restore" => {
                restore(st);
                Ok(())
            }
            other => Err(format!("unknown action {other}")),
        })
    }

    fn on_ui(event: UiEvent) {
        with(|st| match (event, st.ask.take()) {
            (UiEvent::Text((pid, typed)), Some(Ask::Name(p))) if pid == p => {
                match check_name(&typed) {
                    Ok(name) => save_named(st, name.to_owned()),
                    Err(problem) => ask_name(st, &problem.sentence(), &typed),
                }
            }
            (UiEvent::Confirmed((pid, yes)), Some(Ask::Replace(p, name))) if pid == p => {
                if yes {
                    replace(st, &name);
                }
            }
            (UiEvent::Picked((pid, id)), Some(Ask::Choose(p))) if pid == p => {
                if let Ok(name) = check_name(&id) {
                    apply(st, name);
                }
            }
            (UiEvent::Cancelled(pid), Some(ask)) => {
                let p = match &ask {
                    Ask::Name(p) | Ask::Replace(p, _) | Ask::Choose(p) => *p,
                };
                if p != pid {
                    st.ask = Some(ask);
                }
            }
            // Not the open question's answer: the question stays open.
            (_, ask) => st.ask = ask,
        });
    }

    fn on_timer(id: u64) {
        with(|st| {
            if st.quiet_timer == Some(id) {
                st.quiet_timer = None;
                let steps = st.keep.quiet_over();
                run(st, steps);
            } else if st.cooldown_timer == Some(id) {
                st.cooldown_timer = None;
                let steps = st.keep.cooldown_over();
                run(st, steps);
            } else if st.status_timer == Some(id) {
                st.status_timer = None;
                if let Err(e) = ui::hide_status(STATUS_ITEM) {
                    log::warn(&format!("status line: {e}"));
                }
            }
        });
    }

    fn on_events(batch: Vec<Event>) {
        if batch.iter().any(|e| matches!(e, Event::SettingsChanged)) {
            with(read_settings);
        }
    }

    fn on_window_event(event: WindowEvent) {
        with(|st| match event {
            WindowEvent::Opened(_) | WindowEvent::Closed(_) | WindowEvent::Changed(_) => {
                // Windows that open may be the ones from last time.
                if st.restore_listed && matches!(event, WindowEvent::Opened(_)) {
                    match windows::restore_pending() {
                        Ok(n) => list_restore(st, n > 0),
                        Err(e) => log::info(&format!("windows from last time: {e}")),
                    }
                }
                let steps = st.keep.changed();
                run(st, steps);
            }
            WindowEvent::RestoreAvailable(n) => list_restore(st, n > 0),
            WindowEvent::Focused(_) => {}
        });
    }
}
