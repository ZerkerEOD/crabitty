//! Background-task smoke scenario (`docs/specs/background-tasks.md`):
//! park a pane running a command that prints a line per second, watch the
//! tray preview follow it, work in the new shell, get the exit notice,
//! restore by the picker with two parked tasks, park a zoomed pane of a
//! tab of three (its slot closes and the zoom moves to the pane focused
//! before), restore it beside the focused pane, and the window's close
//! confirmation naming a running parked task. Screenshots of the band in a dark and a light
//! bundled theme.
//!
//! The panes run `/bin/sh` (no shell integration), so a parked task is
//! "running" until its program ends.

use std::rc::Rc;
use std::sync::Arc;

use crabitty_config::ActionRef;
use crabitty_core::input::{Key, Modifiers};
use crabitty_core::session::SessionLink;
use crabitty_core::session::handover::{HandoverChannel, HandoverConnector, HandoverError};
use gtk4::prelude::*;

use super::super::window::Shell;
use super::daily::{
    answer_dialog, clear_events, ctrl_shift, dialogs, enter, escape, has_event, keys, labels,
    panes, type_text,
};
use super::{
    Lines, Plan, check_frame, grid, patient, say, sleep, tool, type_line, wait, x11_window,
};

/// The config of the scenario: the default dark theme first.
const PARK_CONFIG: &str = "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n\n[parking]\npreview_rows = 3\n";

/// A way to the session daemon that leads nowhere: enough for a window
/// to offer Detach. Nothing here connects to anything.
struct NoDaemon;

impl HandoverConnector for NoDaemon {
    fn connect(&self) -> Result<Box<dyn HandoverChannel>, HandoverError> {
        Err(HandoverError::Unsupported("no daemon in this test".into()))
    }

    fn attach(
        &self,
        _name: &str,
        _waker: Arc<dyn crabitty_core::Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        Err("no daemon in this test".into())
    }
}

fn parked(shell: &Rc<Shell>) -> usize {
    shell.with_term(|t, _| t.parked_panes().len()).unwrap_or(0)
}

/// The preview lines of every parked task, joined.
fn previews(shell: &Rc<Shell>) -> Vec<String> {
    shell
        .with_term(|t, _| {
            t.tray()
                .tasks()
                .iter()
                .map(|task| task.preview.join("|"))
                .collect()
        })
        .unwrap_or_default()
}

fn banner(shell: &Rc<Shell>) -> String {
    shell
        .with_term(|t, _| t.banner().unwrap_or_default().to_owned())
        .unwrap_or_default()
}

fn perform(shell: &Rc<Shell>, action: &str) -> String {
    let a = ActionRef::parse(action).expect("valid action");
    shell
        .with_term(|t, h| match t.perform(h, &a) {
            Ok(()) => "ok".to_owned(),
            Err(e) => e.to_string(),
        })
        .unwrap_or_else(|| "no window".into())
}

pub(crate) async fn park_scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, PARK_CONFIG);
    }
    let x11 = if plan.wayland {
        None
    } else {
        x11_window(&shell).await
    };
    let focus = |id: Option<String>| async move {
        if let Some(id) = id {
            let _ = tool("xdotool", &["windowfocus", "--sync", &id]).await;
        }
    };
    focus(x11.clone()).await;
    let prompt = wait(patient(10), || {
        grid(&shell)
            .iter()
            .any(|r| r.ends_with('$') || r.ends_with('#'))
    })
    .await;
    say(&lines, "prompt", prompt);

    // ---- a command printing one line per second, parked by chord
    type_line(
        &shell,
        &plan,
        "i=0; while [ $i -lt 9 ]; do i=$((i+1)); echo tick $i; sleep 1; done; exit 3",
    )
    .await;
    let ticking = wait(patient(5), || grid(&shell).iter().any(|r| r == "tick 1")).await;
    keys(&shell, &plan, "ctrl+shift+b", Key::Char('b'), ctrl_shift()).await;
    let one = wait(patient(5), || parked(&shell) == 1).await;
    say(&lines, "parked_by_chord", format!("{ticking} {one}"));

    // ---- the preview follows the parked pane's output
    let first = previews(&shell).first().cloned().unwrap_or_default();
    let moved = wait(patient(6), || {
        previews(&shell)
            .first()
            .is_some_and(|p| !p.is_empty() && *p != first)
    })
    .await;
    let later = previews(&shell).first().cloned().unwrap_or_default();
    say(
        &lines,
        "preview_updates",
        format!("{moved} first={first:?} later={later:?}"),
    );
    check_frame(&shell, &plan, &lines, "park_running_dark").await;

    // ---- work in the new shell meanwhile
    type_line(&shell, &plan, "echo working-here").await;
    let worked = wait(patient(5), || {
        grid(&shell).iter().any(|r| r == "working-here")
    })
    .await;
    say(&lines, "new_shell_works", worked);

    // ---- the exit notice
    let noticed = wait(patient(15), || banner(&shell).contains("ended (exit 3)")).await;
    say(
        &lines,
        "exit_notice",
        format!("{noticed} {:?}", banner(&shell)),
    );
    sleep(400).await;
    check_frame(&shell, &plan, &lines, "park_ended_dark").await;

    // ---- a second parked task, then the light theme
    type_line(
        &shell,
        &plan,
        "j=0; while true; do j=$((j+1)); echo two $j; sleep 1; done",
    )
    .await;
    wait(patient(5), || grid(&shell).iter().any(|r| r == "two 1")).await;
    keys(&shell, &plan, "ctrl+shift+b", Key::Char('b'), ctrl_shift()).await;
    let two = wait(patient(5), || parked(&shell) == 2).await;
    say(&lines, "two_parked", two);
    if let Some(p) = &plan.config {
        // A top-level key, before the first table.
        let _ = std::fs::write(p, format!("theme = \"coral-reef\"\n{PARK_CONFIG}"));
    }
    sleep(1500).await;
    check_frame(&shell, &plan, &lines, "park_two_light").await;
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, PARK_CONFIG);
    }
    sleep(800).await;

    // ---- restore by the picker: several tasks open it
    keys(&shell, &plan, "ctrl+shift+j", Key::Char('j'), ctrl_shift()).await;
    let picker = wait(patient(3), || {
        shell
            .with_term(|t, _| {
                t.palette()
                    .is_some_and(|p| p.mode == crabitty_core::palette::PaletteMode::Parked)
            })
            .unwrap_or(false)
    })
    .await;
    let rows = shell
        .with_term(|t, _| t.palette().map(|p| p.rows().len()).unwrap_or(0))
        .unwrap_or(0);
    check_frame(&shell, &plan, &lines, "park_picker").await;
    type_text(&shell, &plan, "here running").await;
    sleep(200).await;
    enter(&shell, &plan).await;
    let restored = wait(patient(3), || {
        grid(&shell).iter().any(|r| r.starts_with("two "))
    })
    .await;
    say(
        &lines,
        "picker_restore",
        format!(
            "open={picker} rows={rows} restored={restored} parked={}",
            parked(&shell)
        ),
    );

    // ---- park a zoomed pane of a tab of three, restore it beside
    focus(x11.clone()).await;
    keys(&shell, &plan, "ctrl+shift+d", Key::Char('d'), ctrl_shift()).await;
    wait(patient(5), || panes(&shell) == 2).await;
    keys(&shell, &plan, "ctrl+shift+d", Key::Char('d'), ctrl_shift()).await;
    wait(patient(5), || panes(&shell) == 3).await;
    keys(&shell, &plan, "ctrl+shift+z", Key::Char('z'), ctrl_shift()).await;
    let zoomed_before = shell
        .with_term(|t, _| t.tab_tree(t.active_tab()).and_then(|tr| tr.zoomed()))
        .flatten();
    let before = parked(&shell);
    keys(&shell, &plan, "ctrl+shift+b", Key::Char('b'), ctrl_shift()).await;
    wait(patient(5), || parked(&shell) == before + 1).await;
    let (zoomed_after, focused) = shell
        .with_term(|t, _| {
            (
                t.tab_tree(t.active_tab()).and_then(|tr| tr.zoomed()),
                Some(t.focused_pane()),
            )
        })
        .unwrap_or_default();
    let zoomed_after = zoomed_after.filter(|z| Some(*z) == focused);
    // The slot closed: two panes are left, and the zoom is on the pane
    // that had the focus before.
    say(
        &lines,
        "zoomed_park",
        format!(
            "zoomed_before={} stays_zoomed={} on_neighbour={} panes={}",
            zoomed_before.is_some(),
            zoomed_after.is_some(),
            zoomed_after.is_some() && zoomed_before != zoomed_after,
            // The tab's panes; a zoomed tab shows one.
            shell
                .with_term(|t, _| t.tab_panes(t.active_tab()).len())
                .unwrap_or(0)
        ),
    );
    // The old name of `restore_parked`, kept for key bindings: beside the
    // focused pane.
    let r = perform(&shell, "restore_parked_split:last");
    // The two panes of the tab plus the restored one, zoom ended.
    let split = wait(patient(3), || panes(&shell) == 3).await;
    let unzoomed = shell
        .with_term(|t, _| {
            t.tab_tree(t.active_tab())
                .and_then(|tr| tr.zoomed())
                .is_none()
        })
        .unwrap_or(false);
    say(
        &lines,
        "restore_split",
        format!("{r} panes={split} unzoomed={unzoomed}"),
    );
    // Let the frame of the new layout be drawn before reading it back.
    sleep(400).await;
    check_frame(&shell, &plan, &lines, "park_split_dark").await;

    // ---- the overview: its chord opens it, it lists every pane of this
    // window (parked ones too) with a preview, Esc closes it
    focus(x11.clone()).await;
    let overview = |shell: &Rc<Shell>| shell.with_term(|t, _| t.overview_open()).unwrap_or(false);
    keys(
        &shell,
        &plan,
        "ctrl+shift+space",
        Key::Char(' '),
        ctrl_shift(),
    )
    .await;
    let opened = wait(patient(3), || overview(&shell)).await;
    let preview = wait(patient(5), || {
        shell
            .with_term(|t, _| t.overview_preview_cells().is_some())
            .unwrap_or(false)
    })
    .await;
    let listed = shell
        .with_term(|t, _| overview_lists_panes(t))
        .unwrap_or(false);
    sleep(400).await;
    check_overview_frame(&shell, &plan, &lines, "overview_dark").await;
    escape(&shell, &plan).await;
    let closed = wait(patient(3), || !overview(&shell)).await;
    say(
        &lines,
        "overview",
        format!("opened={opened} preview={preview} listed={listed} closed={closed}"),
    );

    // ---- the window's close confirmation names the running parked task
    perform(&shell, "focus_pane:left");
    sleep(200).await;
    perform(&shell, "park_pane");
    sleep(300).await;
    clear_events(&shell);
    shell.window.close();
    // The window's own question (Detach, Close, Close all), also where
    // nothing can be detached.
    let asked = wait(patient(3), || has_event(&shell, "ask_close")).await;
    wait(patient(3), || !dialogs(&shell).is_empty()).await;
    let mut texts = Vec::new();
    for d in dialogs(&shell) {
        labels(d.upcast_ref(), &mut texts);
    }
    let named = texts
        .iter()
        .any(|t| t.contains("parked task") && t.contains("still running"));
    let cancelled = answer_dialog(&shell, "Cancel").await;
    say(
        &lines,
        "close_confirmation",
        format!("asked={asked} named={named} cancel={cancelled} texts={texts:?}"),
    );

    // ---- with a way to keep the programs running, closing asks the
    // three-way question instead
    crabitty_core::instance::set_handover_connector(Some(Arc::new(NoDaemon)));
    clear_events(&shell);
    shell.window.close();
    let asked = wait(patient(3), || has_event(&shell, "ask_close")).await;
    wait(patient(3), || !dialogs(&shell).is_empty()).await;
    let mut texts = Vec::new();
    for d in dialogs(&shell) {
        labels(d.upcast_ref(), &mut texts);
    }
    let has = |want: &str| texts.iter().any(|t| t == want);
    let buttons = has("Detach") && has("Close") && has("Cancel");
    let tick = has("Do not ask again");
    let how = texts
        .iter()
        .any(|t| t.contains("attach -t") && t.contains("parked task"));
    let field = name_field(&shell).await;
    let cancelled = answer_dialog(&shell, "Cancel").await;
    let kept = wait(patient(3), || has_event(&shell, "answer_close Cancel")).await
        && shell.window.is_visible()
        && dialogs(&shell).is_empty();
    crabitty_core::instance::set_handover_connector(None);
    say(
        &lines,
        "close_question",
        format!(
            "asked={asked} buttons={buttons} tick={tick} how={how} {field} cancel={cancelled} kept={kept} texts={texts:?}"
        ),
    );

    // ---- done: close the window, confirming
    say(&lines, "exiting", "");
    focus(x11.clone()).await;
    shell.window.close();
    wait(patient(3), || !dialogs(&shell).is_empty()).await;
    answer_dialog(&shell, "Close").await;
    let _ = Modifiers::NONE;
}

/// Whether the open overview lists every pane of `t`'s window, its
/// parked panes too.
fn overview_lists_panes(t: &crabitty_core::TerminalWindow) -> bool {
    use crabitty_core::overview_model::{NodeKind, PaneSource};
    let Some(o) = t.overview() else {
        return false;
    };
    let id = t.id();
    let mut want = t.pane_ids();
    want.extend(t.parked_panes());
    !want.is_empty()
        && want.iter().all(|p| {
            o.rows().iter().any(|r| {
                matches!(&r.kind, NodeKind::Pane { source: PaneSource::Local { window, pane }, .. }
                    if *window == id && pane == p)
            })
        })
}

/// The overview's frame, judged as the others are: the previewed pane's
/// cells where the preview draws them (ink where the pane has a
/// character, none where it has a blank). Nothing is stored to compare
/// with; the screenshot is saved with the others.
async fn check_overview_frame(shell: &Rc<Shell>, plan: &Plan, lines: &Lines, name: &str) {
    let mut last = None;
    let mut error = None;
    for attempt in 1..=8 {
        let cells = shell.with_term(|t, _| t.overview_preview_cells()).flatten();
        match (super::readback(&shell.area), cells) {
            (Ok(rb), Some((g, cells, cursor))) => {
                let pane = super::PaneCells { g, cells, cursor };
                let mut notes = Vec::new();
                let (judged, bad) = super::structural_pane(&pane, false, &rb, &mut notes);
                let good = judged > 0 && bad * 100 <= judged;
                last = Some((rb, judged, bad, notes.join(" "), attempt));
                if good {
                    break;
                }
            }
            (Ok(_), None) => error = Some("no preview is shown".to_owned()),
            (Err(e), _) => error = Some(e),
        }
        sleep(150).await;
    }
    let Some((rb, judged, bad, notes, attempts)) = last else {
        if let Some(e) = error {
            say(lines, &format!("frame_{name}_error"), e);
        }
        return;
    };
    say(
        lines,
        &format!("frame_{name}"),
        format!(
            "size={}x{} colours={} judged={judged} mismatched={bad} attempts={attempts} {notes}",
            rb.width,
            rb.height,
            super::colours(&rb)
        ),
    );
    if let Some(dir) = &plan.shots {
        let path = dir.join(format!("{name}.png"));
        match rb.texture.save_to_png(&path) {
            Ok(()) => say(lines, &format!("shot_{name}"), path.display()),
            Err(e) => say(lines, &format!("shot_{name}_error"), e),
        }
    }
}

/// The widget named `name` under `w`.
fn named(w: &gtk4::Widget, name: &str) -> Option<gtk4::Widget> {
    if w.widget_name() == name {
        return Some(w.clone());
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        if let Some(found) = named(&ch, name) {
            return Some(found);
        }
        c = ch.next_sibling();
    }
    None
}

/// The close question's name field: it holds a valid name, the focus
/// starts on Detach, a name that breaks the rule greys Detach out and
/// shows the rule, and a valid one undoes that.
async fn name_field(shell: &Rc<Shell>) -> String {
    let Some(d) = dialogs(shell).into_iter().next() else {
        return "field=false".into();
    };
    let w: &gtk4::Widget = d.upcast_ref();
    let entry = named(w, "close-session-name").and_then(|e| e.downcast::<gtk4::Entry>().ok());
    let detach = named(w, "close-detach");
    let rule = named(w, "close-name-rule");
    let (Some(entry), Some(detach), Some(rule)) = (entry, detach, rule) else {
        return "field=false".into();
    };
    let field = crabitty_core::ClosePrompt::name_ok(entry.text().as_str());
    let focus = gtk4::prelude::RootExt::focus(&d).is_some_and(|f| f == detach);
    entry.set_text("two words");
    sleep(100).await;
    let refused = !detach.is_sensitive() && rule.is_visible();
    entry.set_text("smoke-name");
    sleep(100).await;
    let valid_again = detach.is_sensitive() && !rule.is_visible();
    format!("field={field} focus={focus} refused={refused} valid_again={valid_again}")
}
