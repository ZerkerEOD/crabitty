//! A plugin's view as a tab of the window (`docs/specs/plugins.md` 28),
//! through the GUI's real plugin host: the plugin test service, laid out
//! as a bundled plugin (`SMOKE_BUNDLED`: `<id>/plugin.toml`,
//! `<id>/bin/svc`) and started through the plugin tool's launcher,
//! declares a view. The scenario opens it from the palette, waits for the
//! hits of a search typed into the tab, opens the timeline with Enter (its
//! stored output in colour, replayed by the core), reads the frame back,
//! goes back with Esc, clears the query with Esc and closes the tab with a
//! last Esc.
//!
//! Isolation: the test's HOME and XDG directories, no session bus.

use std::rc::Rc;

use crabitty_config::ActionRef;
use crabitty_core::input::{Key, Modifiers, NamedKey};
use gtk4::prelude::*;

use super::super::window::Shell;
use super::{Lines, Plan, check_frame, key_event, patient, say, sleep, wait};

/// The test service's id, as the test's manifest names it.
const SVC: &str = "dev.example.svc";

/// The palette action that opens its view.
fn open_action() -> String {
    format!("plugin_view.open:{SVC}/history")
}

fn listed(shell: &Rc<Shell>, action: &str) -> bool {
    shell
        .with_term(|t, _| {
            t.plugin_contributions()
                .palette
                .iter()
                .any(|e| e.action.to_string() == action)
        })
        .unwrap_or(false)
}

/// Whether the strip shows a view tab, and whether it is the selected one.
fn view_tab(shell: &Rc<Shell>) -> (bool, bool) {
    shell
        .with_term(|t, _| {
            let m = t.chrome_model();
            let at = m.tabs.iter().position(|t| t.view);
            (at.is_some(), at == Some(m.active))
        })
        .unwrap_or((false, false))
}

/// Every row of the pane shown (the view tab's while it is selected), and
/// whether a cell reading `needle`'s first character is drawn in palette
/// colour 1 (red) on a row holding `needle`.
fn shown(shell: &Rc<Shell>, needle: &str) -> (String, bool) {
    shell
        .with_term(|t, _| {
            let Some((id, _)) = t.layout().panes.first().copied() else {
                return (String::new(), false);
            };
            let Some(p) = t.pane_by_id(id) else {
                return (String::new(), false);
            };
            let p = p.lock();
            let g = p.grid();
            let mut text = Vec::new();
            let mut red = false;
            let first = needle.chars().next().map(String::from).unwrap_or_default();
            for r in 0..p.size().rows {
                let Some(row) = g.active_row(r) else {
                    continue;
                };
                let line = row.text();
                if line.contains(needle) {
                    red |= row.cells().any(|c| {
                        c.text() == first && format!("{:?}", c.style().fg) == "Palette(1)"
                    });
                }
                text.push(line.trim_end().to_owned());
            }
            (text.join("\n"), red)
        })
        .unwrap_or_default()
}

fn perform(shell: &Rc<Shell>, action: &str) -> String {
    let Ok(a) = ActionRef::parse(action) else {
        return format!("bad action {action}");
    };
    shell
        .with_term(|t, h| match t.perform(h, &a) {
            Ok(()) => "ok".to_owned(),
            Err(e) => e.to_string(),
        })
        .unwrap_or_else(|| "no window".into())
}

pub(crate) async fn scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    let entry = wait(patient(20), || listed(&shell, &open_action())).await;
    let ran = perform(&shell, &open_action());
    let opened = wait(patient(20), || view_tab(&shell) == (true, true)).await;
    // The empty search lists the test service's one hit, whose detail
    // names the view and the request.
    let first = wait(patient(30), || {
        shown(&shell, "history").0.contains("history 200")
    })
    .await;
    // Typed into the tab's query: one search after the pause.
    for c in "make".chars() {
        key_event(&shell, Key::Char(c), Modifiers::NONE, &c.to_string());
    }
    let typed = wait(patient(20), || {
        shown(&shell, "make")
            .0
            .lines()
            .any(|l| l.trim_start().starts_with("make"))
    })
    .await;
    let query = shell
        .with_term(|t, _| t.view_query().map(str::to_owned))
        .flatten()
        .unwrap_or_default();
    // Enter: the hit's timeline, its stored output in red.
    key_event(&shell, Key::Named(NamedKey::Enter), Modifiers::NONE, "");
    let timeline = wait(patient(20), || shown(&shell, "red").1).await;
    sleep(200).await;
    check_frame(&shell, &plan, &lines, "view_timeline_dark").await;
    // Esc: back to the search; Esc clears its query; Esc again (on an
    // empty query) closes the tab.
    let query_now = || {
        shell
            .with_term(|t, _| t.view_query().map(str::to_owned))
            .flatten()
    };
    key_event(&shell, Key::Named(NamedKey::Escape), Modifiers::NONE, "");
    let back = wait(patient(10), || query_now().as_deref() == Some("make")).await;
    key_event(&shell, Key::Named(NamedKey::Escape), Modifiers::NONE, "");
    let cleared = wait(patient(10), || query_now().as_deref() == Some("")).await;
    key_event(&shell, Key::Named(NamedKey::Escape), Modifiers::NONE, "");
    let closed = wait(patient(10), || view_tab(&shell) == (false, false)).await;
    say(
        &lines,
        "view_tab",
        format!(
            "entry={entry} ran={ran} opened={opened} hits={first} typed={typed} \
             query={query:?} timeline={timeline} back={back} cleared={cleared} closed={closed}"
        ),
    );
    say(&lines, "exiting", "");
    shell.window.close();
}
