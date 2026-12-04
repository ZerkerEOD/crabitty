//! A project's layout file offered in a bar: the `project` scenario.
//!
//! The parent test makes a project folder below the child's private home
//! folder, with a layout file in it, and starts the child several times
//! against one scratch folder; the child starts as the product does (the
//! configuration in the private config folder, no `--config`). The
//! configuration's `shell.working_directory` is the project folder, so the
//! first pane starts there.
//!
//! `SMOKE_STEP` names what this run does:
//!
//! - `offer`: waits for the bar, reports it and that nothing opened, and
//!   answers with `SMOKE_ANSWER`: `later`, `never`, `cancel` (Open, then
//!   Cancel in the dialog), `trust` (Open, then Trust and Open) or
//!   `trusted` (Open, and no dialog is expected);
//! - `none`: waits until the look is over (or would be), and reports that
//!   there is no bar;
//! - `crash`: waits for this process's record of its window and ends as a
//!   crash does, so the next start restores the window;
//! - `restored`: waits for the window to come back, then reports that no
//!   bar showed;
//! - `moved`: the window opened outside any project; its shell changes
//!   into the project (`SMOKE_PROJECT`) and reports the folder as a shell
//!   with the integration does, the bar shows and "Not now" closes it;
//!   then the shell changes into a folder below (`SMOKE_BELOW`) and
//!   reports that, and no bar shows.
//!
//! With `[sessiond] default_persistent = true` and a private service (the
//! parent starts it), the window is a session of that service: `ready`
//! then waits for its first layout and reports the folder the service tells
//! for its first pane (`window` says what the window is).
//!
//! A run ends by closing its windows one by one.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crabitty_core::LaunchOptions;
use crabitty_core::layout::PaneId;
use crabitty_core::project_layout::{
    LOOK_LIMIT, OFFER_LATER, OFFER_NEVER, OFFER_OPEN, TRUST_CANCEL, TRUST_OPEN,
};
use gtk4::prelude::*;

use super::super::app::App;
use super::super::window::Shell;
use super::super::{bridge, restore, waker};
use super::daily::labels;
use super::{Lines, Plan, patient, say, sleep, wait};

/// The start of the scenario: the product's own, in the project folder.
/// `None` for every other scenario.
pub(crate) fn start(
    plan: &Plan,
    waker: &Arc<waker::GlibWaker>,
) -> Option<(LaunchOptions, bridge::Prepared, restore::Start)> {
    if plan.scenario != "project" {
        return None;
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

/// The bar of a project's layout file, if one is on screen.
fn bar(app: &App) -> Option<gtk4::Widget> {
    for s in app.shells() {
        let mut child = s.area.first_child();
        while let Some(w) = child {
            if w.is_visible() && w.is_mapped() && find_button(&w, OFFER_OPEN).is_some() {
                return Some(w);
            }
            child = w.next_sibling();
        }
    }
    None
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

fn find_text(w: &gtk4::Widget) -> Option<gtk4::TextView> {
    if let Some(t) = w.downcast_ref::<gtk4::TextView>() {
        return Some(t.clone());
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        if let Some(t) = find_text(&ch) {
            return Some(t);
        }
        c = ch.next_sibling();
    }
    None
}

fn pane_count(app: &App) -> usize {
    app.shells()
        .iter()
        .map(|s| {
            s.with_term(|t, _| {
                t.tabs()
                    .into_iter()
                    .map(|tab| t.tab_panes(tab).len())
                    .sum::<usize>()
            })
            .unwrap_or(0)
        })
        .sum()
}

fn counts(app: &App) -> String {
    format!("windows={} panes={}", app.shells().len(), pane_count(app))
}

/// The first pane of the first tab of `shell`.
fn first_pane(shell: &Rc<Shell>) -> Option<PaneId> {
    shell
        .with_term(|t, _| {
            let tab = t.tabs().into_iter().next()?;
            t.tab_panes(tab).into_iter().next()
        })
        .flatten()
}

/// Whether the pane shows the shell's prompt, which ends in `$` (`#` for
/// root).
fn at_prompt(shell: &Rc<Shell>, id: PaneId) -> bool {
    shell
        .with_term(|t, _| {
            let Some(pane) = t.pane_by_id(id) else {
                return false;
            };
            let p = pane.lock();
            (0..p.size().rows).any(|r| {
                p.grid().active_row(r).is_some_and(|x| {
                    let text = x.text();
                    let text = text.trim_end();
                    text.ends_with('$') || text.ends_with('#')
                })
            })
        })
        .unwrap_or(false)
}

/// The shell of pane `id` changes into `folder` and reports it with
/// OSC 7, as the shell integrations do at every prompt.
fn report_folder(shell: &Rc<Shell>, id: PaneId, folder: &str) {
    let line = format!("cd '{folder}'; printf '\\033]7;file://%s\\033\\\\' \"$PWD\"\n");
    shell.with_term(|t, _| {
        if let Some(p) = t.pane_by_id(id) {
            p.write(line.into_bytes());
        }
    });
}

/// The folders the run looks at.
struct Places {
    state: PathBuf,
}

impl Places {
    fn from_env() -> Self {
        let state = crabitty_config::dirs::AppDirs::from_env()
            .map(|d| d.state)
            .unwrap_or_default();
        Self { state }
    }

    fn trusted(&self) -> bool {
        self.state
            .join(crabitty_config::layout_trust::STORE_FILE)
            .exists()
    }

    fn declined(&self) -> bool {
        self.state
            .join(crabitty_core::project_layout::DECLINED_FILE)
            .exists()
    }
}

struct Run {
    app: Rc<App>,
    lines: Lines,
    places: Places,
}

/// The scenario of a `project` run.
pub(crate) fn scenario(shell: Rc<Shell>, _plan: Plan, lines: Lines) -> impl Future<Output = ()> {
    let app = shell.app();
    async move {
        let step = std::env::var("SMOKE_STEP").unwrap_or_default();
        say(&lines, "step", &step);
        let Some(app) = app else {
            say(&lines, "no_app", "");
            return;
        };
        let run = Run {
            app,
            lines,
            places: Places::from_env(),
        };
        match step.as_str() {
            "offer" => run.offer().await,
            "crash" => run.crash().await,
            "restored" => run.restored().await,
            "moved" => run.moved().await,
            _ => run.none().await,
        }
    }
}

impl Run {
    fn say(&self, key: &str, value: impl std::fmt::Display) {
        say(&self.lines, key, value);
    }

    fn looks(&self) -> String {
        let (started, ended) = self.app.project.looks();
        format!("started={started} ended={ended}")
    }

    /// Closes every window as a person closing them one by one does.
    fn leave(&self) {
        self.say("exiting", "");
        for s in self.app.shells() {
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

    /// The first pane is at its prompt (the shell started where it was
    /// asked to). A window that is a session reports what it is, and the
    /// folder the service tells for its first pane (read off the main
    /// loop, as the look reads it).
    async fn ready(&self) {
        let session = self
            .app
            .shells()
            .first()
            .and_then(|s| s.with_term(|t, _| t.is_session()))
            .unwrap_or(false);
        if session {
            return self.ready_session().await;
        }
        if let Some(banner) = self
            .app
            .shells()
            .first()
            .and_then(|s| s.with_term(|t, _| t.banner().map(str::to_owned)))
            .flatten()
        {
            let why = self
                .app
                .shells()
                .first()
                .and_then(|s| s.with_term(|t, _| t.fell_back_why().map(str::to_owned)))
                .flatten()
                .unwrap_or_default();
            self.say("window", format!("session=false banner={banner} why={why}"));
        }
        let folder = self
            .app
            .shells()
            .first()
            .and_then(|s| {
                s.with_term(|t, _| {
                    let tab = t.tabs().into_iter().next()?;
                    let pane = t.tab_panes(tab).into_iter().next()?;
                    t.pane_by_id(pane)?.process_cwd()
                })
            })
            .flatten();
        self.say(
            "first_folder",
            folder.map_or_else(|| "none".to_owned(), |f| f.display().to_string()),
        );
    }

    async fn ready_session(&self) {
        let Some(shell) = self.app.shells().first().cloned() else {
            return;
        };
        let laid_out = wait(patient(20), || {
            shell
                .with_term(|t, _| t.session_size().is_some())
                .unwrap_or(false)
        })
        .await;
        self.say(
            "window",
            format!(
                "session=true auto={} laid_out={laid_out}",
                shell.with_term(|t, _| t.session_auto()).unwrap_or(false)
            ),
        );
        let probe =
            first_pane(&shell).and_then(|id| shell.with_term(|t, _| t.pane_folder_reader(id)));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(probe.and_then(|p| p.read()));
        });
        let folder = loop {
            match rx.try_recv() {
                Ok(f) => break f,
                Err(std::sync::mpsc::TryRecvError::Empty) => sleep(20).await,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break None,
            }
        };
        self.say(
            "first_folder",
            folder.map_or_else(|| "none".to_owned(), |f| f.display().to_string()),
        );
    }

    async fn offer(&self) {
        self.ready().await;
        let shown = wait(patient(10), || bar(&self.app).is_some()).await;
        self.say("bar_shown", shown);
        self.say("looks", self.looks());
        let Some(b) = bar(&self.app) else {
            self.leave();
            return;
        };
        let mut texts = Vec::new();
        labels(&b, &mut texts);
        self.say("bar_text", texts.join(" | "));
        // Nothing opened and nothing trusted before an answer.
        self.say(
            "at_bar",
            format!("{} trusted={}", counts(&self.app), self.places.trusted()),
        );
        let answer = std::env::var("SMOKE_ANSWER").unwrap_or_default();
        let label = match answer.as_str() {
            "later" => OFFER_LATER,
            "never" => OFFER_NEVER,
            _ => OFFER_OPEN,
        };
        let button = find_button(&b, label);
        self.say("answer", format!("{label:?} found={}", button.is_some()));
        if let Some(button) = button {
            button.emit_clicked();
        }
        match answer.as_str() {
            "later" => {
                let gone = wait(patient(5), || bar(&self.app).is_none()).await;
                self.say("bar_gone", gone);
            }
            "never" => {
                let gone = wait(patient(5), || bar(&self.app).is_none()).await;
                self.say("bar_gone", gone);
                let kept = wait(patient(5), || self.places.declined()).await;
                self.say("declined", kept);
            }
            "cancel" => self.dialog(false).await,
            "trust" => {
                self.dialog(true).await;
                self.opened().await;
            }
            _ => {
                // Trusted before: the windows open without a dialog.
                let opened = wait(patient(10), || self.app.shells().len() >= 2).await;
                self.say(
                    "dialog_seen",
                    format!("{} opened={opened}", self.app.project.dialog().is_some()),
                );
                self.opened().await;
            }
        }
        self.say(
            "after",
            format!(
                "{} trusted={} bar={}",
                counts(&self.app),
                self.places.trusted(),
                bar(&self.app).is_some()
            ),
        );
        self.leave();
    }

    /// The dialog: what it shows, where the focus is, and the answer.
    async fn dialog(&self, trust: bool) {
        let shown = wait(patient(10), || self.app.project.dialog().is_some()).await;
        self.say("dialog_shown", shown);
        let Some(dialog) = self.app.project.dialog() else {
            return;
        };
        let text = find_text(dialog.upcast_ref())
            .map(|t| {
                let b = t.buffer();
                b.text(&b.start_iter(), &b.end_iter(), false).to_string()
            })
            .unwrap_or_default();
        for line in text.lines() {
            self.say("dialog_line", line);
        }
        let default = dialog
            .default_widget()
            .and_then(|w| w.downcast::<gtk4::Button>().ok())
            .and_then(|b| b.label())
            .map(|l| l.to_string())
            .unwrap_or_default();
        let focus = gtk4::prelude::GtkWindowExt::focus(&dialog)
            .and_then(|w| w.downcast::<gtk4::Button>().ok())
            .and_then(|b| b.label())
            .map(|l| l.to_string())
            .unwrap_or_default();
        self.say("dialog_default", format!("{default:?} focus={focus:?}"));
        // Before an answer nothing opened and nothing is trusted.
        self.say(
            "at_dialog",
            format!("{} trusted={}", counts(&self.app), self.places.trusted()),
        );
        let label = if trust { TRUST_OPEN } else { TRUST_CANCEL };
        let button = find_button(dialog.upcast_ref(), label);
        self.say(
            "dialog_answer",
            format!("{label:?} found={}", button.is_some()),
        );
        if let Some(b) = button {
            b.emit_clicked();
        }
        let gone = wait(patient(5), || self.app.project.dialog().is_none()).await;
        self.say("dialog_gone", gone);
        if !trust {
            // Long enough for a window that would open to be there.
            sleep(1500).await;
        }
    }

    /// The layout's window is open with its two panes.
    async fn opened(&self) {
        let opened = wait(patient(10), || {
            self.app.shells().len() == 2 && pane_count(&self.app) == 3
        })
        .await;
        self.say("opened", opened);
        let banners: Vec<String> = self
            .app
            .shells()
            .iter()
            .filter_map(|s| s.with_term(|t, _| t.banner().map(str::to_owned)).flatten())
            .collect();
        self.say("banners", banners.join(" | "));
    }

    async fn none(&self) {
        self.ready().await;
        // The look ends within its limit; a look that never started never
        // ends, so the wait is bounded by the limit and a margin.
        let limit = LOOK_LIMIT + Duration::from_secs(3);
        wait(limit, || {
            let (started, ended) = self.app.project.looks();
            started > 0 && started == ended
        })
        .await;
        sleep(500).await;
        self.say(
            "none",
            format!(
                "{} bar={} {}",
                counts(&self.app),
                bar(&self.app).is_some(),
                self.looks()
            ),
        );
        self.leave();
    }

    async fn crash(&self) {
        self.ready().await;
        let recorded = wait(patient(20), || {
            let instance = self.app.instance.borrow();
            let registry = instance.process_state().window_registry();
            registry.is_on()
                && registry.instance_id().is_some_and(|id| {
                    let file = self
                        .places
                        .state
                        .join(crabitty_core::window_registry::store::FOLDER)
                        .join(format!("{}.reg", id.to_hex()));
                    file.exists()
                })
        })
        .await;
        self.say("recorded", recorded);
        // Long enough for the record to hold the window's folder.
        sleep(2500).await;
        self.say("crash", "now");
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        let _ = Command::new("kill")
            .args(["-KILL", &std::process::id().to_string()])
            .status();
    }

    async fn restored(&self) {
        let back = wait(patient(20), || {
            self.app.restore.on() && !self.app.restore.busy() && self.app.shells().len() == 1
        })
        .await;
        self.say("restored", back);
        self.ready().await;
        sleep((LOOK_LIMIT + Duration::from_secs(2)).as_millis() as u64).await;
        self.say(
            "none",
            format!(
                "{} bar={} {}",
                counts(&self.app),
                bar(&self.app).is_some(),
                self.looks()
            ),
        );
        self.leave();
    }

    async fn moved(&self) {
        self.ready().await;
        let limit = LOOK_LIMIT + Duration::from_secs(3);
        let settled = |least: u32| {
            let (started, ended) = self.app.project.looks();
            started >= least && started == ended
        };
        // The look of the window that opened finds nothing.
        wait(limit, || settled(1)).await;
        self.say(
            "before",
            format!(
                "{} bar={} {}",
                counts(&self.app),
                bar(&self.app).is_some(),
                self.looks()
            ),
        );
        let shell = self.app.shells().first().cloned();
        let Some((shell, id)) = shell.and_then(|s| first_pane(&s).map(|id| (s, id))) else {
            self.leave();
            return;
        };
        let prompt = wait(patient(10), || at_prompt(&shell, id)).await;
        self.say("prompt", prompt);
        let project = std::env::var("SMOKE_PROJECT").unwrap_or_default();
        report_folder(&shell, id, &project);
        let shown = wait(patient(10), || bar(&self.app).is_some()).await;
        self.say("first_report", format!("bar={shown} {}", self.looks()));
        if let Some(b) = bar(&self.app) {
            let mut texts = Vec::new();
            labels(&b, &mut texts);
            self.say("bar_text", texts.join(" | "));
            if let Some(button) = find_button(&b, OFFER_LATER) {
                button.emit_clicked();
            }
        }
        let gone = wait(patient(5), || bar(&self.app).is_none()).await;
        self.say("bar_gone", gone);
        // From inside the same project again: a look, and no bar.
        let below = std::env::var("SMOKE_BELOW").unwrap_or_default();
        report_folder(&shell, id, &below);
        // A look ends only once its answer was handled: the bar, had there
        // been one, shows in the same turn of the main loop.
        let looked = wait(limit, || settled(3)).await;
        self.say("looked", looked);
        self.say(
            "second_report",
            format!(
                "{} bar={} {}",
                counts(&self.app),
                bar(&self.app).is_some(),
                self.looks()
            ),
        );
        self.leave();
    }
}
