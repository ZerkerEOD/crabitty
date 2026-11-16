//! Notes: an example using several capabilities.
//!
//! - storage (no capability): the notes, one key per note;
//! - `ui.status`: the count in the status bar, clicking it shows the list;
//! - `ui.panel`: a list panel with row actions and a form panel to add;
//! - `clipboard.write`: the "Copy" row action;
//! - `ui.notify` and timers: an optional reminder;
//! - settings: the reminder interval and the maximum number of notes;
//! - palette: one dynamic entry per note that copies it.

use std::cell::Cell;

use hermitty_plugin_sdk::ui::{
    self, Button, Field, FormPanel, ListPanel, Notification, Row, Status, Tone, UiEvent,
};
use hermitty_plugin_sdk::{
    ActionContext, Activation, Plugin, Result, clipboard, log, palette, settings, storage, timers,
};

const PREFIX: &str = "note/";

thread_local! {
    static REMINDER: Cell<Option<u64>> = const { Cell::new(None) };
}

struct Notes;

fn notes() -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for key in storage::keys(PREFIX)? {
        if let Some(text) = storage::get_string(&key)? {
            out.push((key[PREFIX.len()..].to_owned(), text));
        }
    }
    Ok(out)
}

fn add(text: &str) -> Result<()> {
    let max = settings::get_all()?.integer("max_notes").unwrap_or(100);
    let existing = notes()?;
    if existing.len() as i64 >= max {
        return Err(hermitty_plugin_sdk::Error::Invalid(format!(
            "at most {max} notes"
        )));
    }
    // Keys sort by time of creation: a zero-padded counter.
    let next = existing
        .last()
        .and_then(|(id, _)| id.parse::<u64>().ok())
        .map_or(1, |n| n + 1);
    storage::set(&format!("{PREFIX}{next:08}"), text.trim())?;
    refresh()
}

/// Status, palette entries and (if open) the list follow the notes.
fn refresh() -> Result<()> {
    let all = notes()?;
    if all.is_empty() {
        ui::hide_status("count")?;
    } else {
        Status::new(format!("{} notes", all.len()))
            .tooltip("Show notes")
            .action("list")
            .tone(Tone::Accent)
            .set("count")?;
    }
    let entries: Vec<_> = all
        .iter()
        .map(|(id, text)| palette::entry("copy", Some(id), &format!("Copy note: {text}")))
        .collect();
    palette::set(&entries)
}

fn show_list() -> Result<()> {
    let rows = notes()?.into_iter().map(|(id, text)| {
        Row::new(id.clone(), text).detail(format!("#{}", id.trim_start_matches('0')))
    });
    ListPanel::new("notes", "Notes")
        .rows(rows)
        .row_action(Button::new("copy", "Copy"))
        .row_action(Button::new("delete", "Delete").tone(Tone::Warning))
        .button(Button::new("add", "Add…"))
        .show()
}

fn show_form() -> Result<()> {
    FormPanel::new("add", "Add a Note")
        .field(Field::multiline("text", "Note", "").help("Plain text."))
        .button(Button::new("save", "Save").tone(Tone::Accent))
        .show()
}

fn copy(id: &str) -> Result<()> {
    match storage::get_string(&format!("{PREFIX}{id}"))? {
        Some(text) => clipboard::write_text(&text),
        None => Err(hermitty_plugin_sdk::Error::Gone),
    }
}

fn schedule_reminder() -> Result<()> {
    if let Some(t) = REMINDER.with(Cell::take) {
        timers::cancel(t);
    }
    let minutes = settings::get_all()?
        .integer("reminder_minutes")
        .unwrap_or(0);
    if minutes > 0 {
        let ms = u32::try_from(minutes * 60_000).unwrap_or(u32::MAX);
        REMINDER.with(|r| r.set(timers::every(ms).ok()));
    }
    Ok(())
}

fn text(r: Result<()>) -> std::result::Result<(), String> {
    r.map_err(|e| e.to_string())
}

impl Plugin for Notes {
    fn activate(info: Activation) -> std::result::Result<(), String> {
        log::info(&format!("activated by {}", info.reason));
        text(refresh().and_then(|()| schedule_reminder()))
    }

    fn run_action(
        id: String,
        argument: Option<String>,
        _context: ActionContext,
    ) -> std::result::Result<(), String> {
        text(match (id.as_str(), argument) {
            ("add", Some(t)) if !t.trim().is_empty() => add(&t),
            ("add", _) => show_form(),
            ("list", _) => show_list(),
            ("copy", Some(note)) => copy(&note),
            ("clear", _) => {
                for key in storage::keys(PREFIX).map_err(|e| e.to_string())? {
                    storage::delete(&key).map_err(|e| e.to_string())?;
                }
                refresh()
            }
            (other, _) => return Err(format!("unknown action {other}")),
        })
    }

    fn on_ui(event: UiEvent) {
        let r = match event {
            UiEvent::Submitted(form) if form.panel == "add" => {
                let note = form.value("text").unwrap_or_default().to_owned();
                if note.trim().is_empty() {
                    Ok(())
                } else {
                    add(&note).and_then(|()| ui::close_panel("add"))
                }
            }
            UiEvent::Row(row) if row.panel == "notes" => match row.action.as_str() {
                "delete" => storage::delete(&format!("{PREFIX}{}", row.row))
                    .and_then(|()| refresh())
                    .and_then(|()| show_list()),
                _ => copy(&row.row),
            },
            UiEvent::Button((panel, button)) if panel == "notes" && button == "add" => show_form(),
            _ => Ok(()),
        };
        if let Err(e) = r {
            log::warn(&format!("ui event: {e}"));
        }
    }

    fn on_timer(_id: u64) {
        if let Ok(n) = notes()
            && !n.is_empty()
        {
            let _ = Notification::new("Notes")
                .body(format!("You have {} notes.", n.len()))
                .show();
        }
    }
}

hermitty_plugin_sdk::export!(Notes);
