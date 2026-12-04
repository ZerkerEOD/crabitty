//! The component: host calls around the [`Model`] (remote-sessions spec
//! 17.1). One `agents` channel per attached daemon session (at most 16, the
//! host's limit); the status segment, the list, transcript and install
//! panels, palette actions, and one confirm dialog at a time for held
//! permission requests (answering it is the only way anything is allowed;
//! closing it answers nothing).

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

use crabitty_plugin_sdk::channels::{self, ChannelEvent};
use crabitty_plugin_sdk::ui::{
    self, Button, Confirm, ListPanel, PromptId, Row, TextPanel, TextPrompt, Tone, UiEvent,
};
use crabitty_plugin_sdk::{ActionContext, Activation, Plugin, sessions, terminal, timers};

use crate::model::{Effect, Model};
use crate::schema::{Agent, ClientMsg, SCHEMA};

/// The daemon plugin serving the channel.
pub const AGENTS: &str = "io.zerkersec.agents";
/// Channels opened at most (the host's limit for a GUI plugin).
const MAX_CHANNELS: usize = 16;

#[derive(Default)]
struct Ui {
    model: Model,
    /// Open confirm dialog: prompt id to (channel, request id).
    confirm: Option<(PromptId, u64, u64)>,
    /// Requests waiting for the dialog.
    asks: VecDeque<(u64, u64)>,
    /// The prompt-text question.
    text_prompt: Option<PromptId>,
    list_open: bool,
    transcript_open: bool,
    /// Channels opened, by daemon session.
    opened: BTreeMap<u64, u64>,
}

thread_local! {
    static UI: RefCell<Ui> = RefCell::new(Ui::default());
}

fn send(chan: u64, m: &ClientMsg) {
    let _ = channels::send(chan, m.encode());
}

fn sync_sessions(ui: &mut Ui) {
    let Ok(list) = sessions::list() else { return };
    let live: Vec<u64> = list.iter().map(|s| s.id).collect();
    // Channels of sessions that are gone.
    let gone: Vec<(u64, u64)> = ui
        .opened
        .iter()
        .filter(|(s, _)| !live.contains(s))
        .map(|(s, c)| (*s, *c))
        .collect();
    for (s, c) in gone {
        channels::close(c);
        ui.opened.remove(&s);
        let e = ui.model.disconnect(c);
        apply(ui, e);
    }
    for s in live {
        if ui.opened.contains_key(&s) || ui.opened.len() >= MAX_CHANNELS {
            continue;
        }
        if let Ok(chan) = channels::open(s, AGENTS, "agents") {
            ui.opened.insert(s, chan);
            ui.model.connect(chan, s);
        }
    }
}

fn refresh(ui: &mut Ui) {
    match ui.model.status() {
        Some((text, warn)) => {
            let _ = ui::Status::new(text)
                .tone(if warn { Tone::Warning } else { Tone::Normal })
                .action("open")
                .set("waiting");
        }
        None => {
            let _ = ui::hide_status("waiting");
        }
    }
    if ui.list_open {
        show_list(ui);
    }
    if ui.transcript_open
        && let Some((chan, key)) = ui.model.shown.clone()
    {
        show_transcript(ui, chan, &key);
    }
}

fn show_list(ui: &mut Ui) {
    let rows = ui.model.rows().into_iter().map(|r| {
        let mut row = Row::new(r.id, r.title).detail(r.detail).group(r.group);
        for b in r.badges {
            row = row.badge(b);
        }
        if r.attention {
            row = row.tone(Tone::Warning);
        }
        row
    });
    if ListPanel::new("sessions", "Agent sessions")
        .rows(rows)
        .button(Button::new("demo", "Demo"))
        .show()
        .is_ok()
    {
        ui.list_open = true;
    }
}

fn show_transcript(ui: &mut Ui, chan: u64, key: &str) {
    let (title, text) = ui.model.transcript(chan, key);
    let mut p = TextPanel::new("transcript", title).text(text);
    if ui.model.session(chan, key).is_some_and(|s| !s.read_only) {
        p = p.button(Button::new("prompt", "Send prompt\u{2026}"));
    }
    if p.show().is_ok() {
        ui.transcript_open = true;
    }
}

fn ask_next(ui: &mut Ui) {
    if ui.confirm.is_some() {
        return;
    }
    while let Some((chan, id)) = ui.asks.pop_front() {
        let Some((title, detail)) = ui.model.permission_prompt(chan, id) else {
            continue;
        };
        if let Ok(pid) = Confirm::new(title)
            .detail(detail)
            .accept_label("Allow")
            .destructive()
            .open()
        {
            ui.confirm = Some((pid, chan, id));
            return;
        }
    }
}

fn apply(ui: &mut Ui, effects: Vec<Effect>) {
    let mut changed = false;
    for e in effects {
        match e {
            Effect::Changed => changed = true,
            Effect::Ask { chan, id } => ui.asks.push_back((chan, id)),
            Effect::Closed { chan, id, .. } => {
                ui.asks.retain(|a| *a != (chan, id));
                if let Some((pid, c, i)) = ui.confirm
                    && (c, i) == (chan, id)
                {
                    let _ = ui::close_prompt(pid);
                    ui.confirm = None;
                }
            }
            Effect::Diff { chan } => {
                if let Some(d) = ui.model.remotes.get(&chan).and_then(|r| r.diff.clone()) {
                    let what = if d.remove { "Remove" } else { "Install" };
                    let mut text = format!(
                        "{}\n\n{}",
                        d.note,
                        if d.diff.is_empty() {
                            "No change."
                        } else {
                            &d.diff
                        }
                    );
                    text.insert_str(
                        0,
                        &format!("{what} the {} hooks in {}\n\n", d.agent.title(), d.path),
                    );
                    let mut p =
                        TextPanel::new("install", format!("Agents: {what} hooks")).text(text);
                    if !d.token.is_empty() {
                        p = p.button(Button::new("apply", "Apply").tone(Tone::Accent));
                    }
                    let _ = p.button(Button::new("cancel", "Cancel")).show();
                    INSTALL.with(|x| *x.borrow_mut() = Some(chan));
                }
            }
            Effect::Notice(text) => {
                let _ = ui::notify("Agents", &text);
            }
        }
    }
    ask_next(ui);
    if changed {
        refresh(ui);
    }
}

thread_local! {
    /// The channel whose preview the install panel shows.
    static INSTALL: RefCell<Option<u64>> = const { RefCell::new(None) };
}

/// The daemon of the focused pane (else the first connected one), and the
/// pane's session and directory.
fn target(ui: &Ui) -> Option<(u64, u64, Option<String>)> {
    if let Ok(Some(p)) = terminal::focused_pane()
        && let Ok(d) = sessions::pane_details(p.id)
        && let Some(s) = d.session
        && let Some(chan) = ui.model.chan_of(s)
    {
        return Some((chan, s, d.info.cwd));
    }
    let (chan, r) = ui.model.remotes.iter().find(|(c, _)| **c != 0)?;
    Some((*chan, r.session, None))
}

fn action(ui: &mut Ui, id: &str) -> Result<(), String> {
    match id {
        "open" => {
            show_list(ui);
            Ok(())
        }
        "prompt" => {
            if ui.model.shown.is_none() {
                return Err("Open an agent session in the list first.".into());
            }
            ui.text_prompt = TextPrompt::new("Prompt for the agent").open().ok();
            Ok(())
        }
        "demo" => {
            let e = ui.model.demo(0);
            apply(ui, e);
            show_list(ui);
            Ok(())
        }
        a => {
            let (agent, kind) = match a {
                "start-claude" => (Agent::Claude, 0),
                "start-codex" => (Agent::Codex, 0),
                "install-claude" => (Agent::Claude, 1),
                "install-codex" => (Agent::Codex, 1),
                "remove-claude" => (Agent::Claude, 2),
                "remove-codex" => (Agent::Codex, 2),
                _ => return Err(format!("unknown action {a}")),
            };
            let (chan, session, cwd) =
                target(ui).ok_or("This window is not attached to a background session service.")?;
            match kind {
                0 => {
                    let cwd = cwd.ok_or("The focused pane does not report its folder.")?;
                    send(
                        chan,
                        &ClientMsg::Spawn {
                            agent,
                            session,
                            cwd,
                        },
                    );
                }
                k => send(
                    chan,
                    &ClientMsg::InstallPreview {
                        agent,
                        remove: k == 2,
                    },
                ),
            }
            Ok(())
        }
    }
}

fn on_ui(ui: &mut Ui, e: UiEvent) {
    match e {
        UiEvent::Confirmed((pid, yes)) => {
            if let Some((p, chan, id)) = ui.confirm
                && p == pid
            {
                ui.confirm = None;
                if chan == 0 {
                    // Demo: nothing to answer.
                    if let Some(r) = ui.model.remotes.get_mut(&0) {
                        r.permissions.remove(&id);
                    }
                } else if let Some(b) = ui.model.decide(chan, id, yes) {
                    let _ = channels::send(chan, b);
                }
                ask_next(ui);
            }
        }
        UiEvent::Cancelled(pid) => {
            if ui.confirm.is_some_and(|(p, ..)| p == pid) {
                // No answer: the request times out and the agent asks in
                // its own terminal (spec 17.4).
                ui.confirm = None;
                ask_next(ui);
            }
            if ui.text_prompt == Some(pid) {
                ui.text_prompt = None;
            }
        }
        UiEvent::Text((pid, text)) => {
            if ui.text_prompt == Some(pid) {
                ui.text_prompt = None;
                if let Some((chan, b)) = ui.model.prompt(&text) {
                    let _ = channels::send(chan, b);
                }
            }
        }
        UiEvent::Row(r) if r.panel == "sessions" => {
            if let Some((chan, key)) = Model::parse_row(&r.row) {
                if let Some((old_chan, old)) = ui.model.shown.take()
                    && old_chan != 0
                    && (old_chan, &old) != (chan, &key)
                {
                    send(old_chan, &ClientMsg::Unsubscribe { agent_session: old });
                }
                if chan != 0 {
                    send(
                        chan,
                        &ClientMsg::Subscribe {
                            agent_session: key.clone(),
                            from: None,
                        },
                    );
                }
                ui.model.shown = Some((chan, key.clone()));
                show_transcript(ui, chan, &key);
            }
        }
        UiEvent::Button((panel, button)) => match (panel.as_str(), button.as_str()) {
            ("sessions", "demo") => {
                let _ = action(ui, "demo");
            }
            ("transcript", "prompt") => {
                ui.text_prompt = TextPrompt::new("Prompt for the agent").open().ok();
            }
            ("install", "apply") => {
                if let Some(chan) = INSTALL.with(|x| x.borrow_mut().take())
                    && let Some(d) = ui.model.remotes.get(&chan).and_then(|r| r.diff.clone())
                {
                    send(
                        chan,
                        &ClientMsg::InstallApply {
                            agent: d.agent,
                            remove: d.remove,
                            token: d.token,
                        },
                    );
                }
                let _ = ui::close_panel("install");
            }
            ("install", "cancel") => {
                INSTALL.with(|x| *x.borrow_mut() = None);
                let _ = ui::close_panel("install");
            }
            _ => {}
        },
        UiEvent::PanelClosed(p) => match p.as_str() {
            "sessions" => ui.list_open = false,
            "transcript" => {
                ui.transcript_open = false;
                if let Some((chan, key)) = ui.model.shown.take()
                    && chan != 0
                {
                    send(chan, &ClientMsg::Unsubscribe { agent_session: key });
                }
            }
            _ => {}
        },
        _ => {}
    }
}

/// The plugin.
pub struct AgentsUi;

impl Plugin for AgentsUi {
    fn activate(_: Activation) -> Result<(), String> {
        UI.with(|u| {
            let mut ui = u.borrow_mut();
            sync_sessions(&mut ui);
            refresh(&mut ui);
        });
        let _ = timers::every(5_000);
        Ok(())
    }

    fn run_action(id: String, _: Option<String>, _: ActionContext) -> Result<(), String> {
        UI.with(|u| action(&mut u.borrow_mut(), &id))
    }

    fn on_timer(_: u64) {
        UI.with(|u| sync_sessions(&mut u.borrow_mut()));
    }

    fn on_ui(event: UiEvent) {
        UI.with(|u| on_ui(&mut u.borrow_mut(), event));
    }

    fn on_channel(event: ChannelEvent) {
        UI.with(|u| {
            let mut ui = u.borrow_mut();
            match event {
                ChannelEvent::Opened(o) => {
                    send(o.chan, &ClientMsg::Hello { schema: SCHEMA });
                    send(o.chan, &ClientMsg::List);
                }
                ChannelEvent::Data((chan, bytes)) => {
                    let e = ui.model.receive(chan, &bytes);
                    apply(&mut ui, e);
                }
                ChannelEvent::Closed((chan, _)) => {
                    ui.opened.retain(|_, c| *c != chan);
                    let e = ui.model.disconnect(chan);
                    apply(&mut ui, e);
                }
            }
        });
    }
}
