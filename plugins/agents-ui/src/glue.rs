//! The component: host calls around the [`Model`] (remote-sessions spec
//! 17.1). One `agents` channel per attached session (at most 16, the
//! host's limit); the status segment, the list, transcript and install
//! panels, palette actions, and one confirm dialog at a time for held
//! permission requests (answering it is the only way anything is allowed;
//! closing it answers nothing).
//!
//! Selecting a row ([`Model::choose`]): an agent in a session pane is
//! focused (`sessions3.pane-place` finds this window's pane, then
//! `terminal.focus` raises its window and tab); a session not shown here
//! is opened in a window first (`windows.open-window` by the session's
//! name, this computer's daemon only) and its pane focused once it is
//! there; an agent in another terminal shows its transcript (an agent
//! without transcripts: a sentence); a stopped one is resumed with `terminal.open` (or `windows.open-window`) in the
//! window the person looks at, in its recorded folder. Starting and
//! resuming are the person's own acts in their own window: they never go
//! through the daemon, so its `workspaces` setting (the rule for a start
//! asked from another device) does not apply.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

use crabitty_plugin_sdk::channels::{self, ChannelEvent};
use crabitty_plugin_sdk::ui::{
    self, Button, Confirm, ListPanel, PromptId, Row, TextPanel, TextPrompt, Tone, UiEvent,
};
use crabitty_plugin_sdk::{
    ActionContext, Activation, Error, Plugin, log, sessions, settings, terminal, timers, windows,
};

use crate::model::{self, Choice, Effect, Launch, Model, OpenIn};
use crate::schema::{Agent, ClientMsg, SCHEMA};

/// The daemon plugin serving the channel.
pub const AGENTS: &str = "io.zerkersec.agents";
/// Channels opened at most (the host's limit for a GUI plugin).
const MAX_CHANNELS: usize = 16;
/// How often the pane of a session just opened in a window is looked for.
const PENDING_MS: u32 = 500;
/// How many times it is looked for (10 s in all).
const PENDING_TRIES: u32 = 20;

/// A pane to focus once the window of its session is there.
#[derive(Clone, Copy, Debug)]
struct Pending {
    session: u64,
    pane: u64,
    tries: u32,
}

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
    /// The sentence above the shown transcript.
    note: Option<String>,
    /// Channels opened, by session.
    opened: BTreeMap<u64, u64>,
    /// A pane to focus when its window appears.
    pending: Option<Pending>,
    /// The short text last sent beside the status item's icon: the icon
    /// choice is sent again only when it changes.
    icon_short: Option<String>,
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
    for s in &list {
        if ui.opened.contains_key(&s.id) || ui.opened.len() >= MAX_CHANNELS {
            continue;
        }
        if let Ok(chan) = channels::open(s.id, AGENTS, "agents") {
            ui.opened.insert(s.id, chan);
            ui.model.connect_on(chan, s.id, &s.host);
        }
    }
}

fn refresh(ui: &mut Ui) {
    match ui.model.status_pill() {
        Some(p) => {
            let mut st = ui::Status::new(p.text)
                .tone(if p.warn { Tone::Warning } else { Tone::Normal })
                .action("open");
            if let Some(t) = p.tooltip {
                st = st.tooltip(t);
            }
            // The robot and the number of running agents where the person
            // chose icons (API 1.7), before the status they belong to: the
            // item then shows in its icon form from its first moment. It
            // comes with the terminal, which serves the call; a refusal
            // only leaves the words.
            if ui.icon_short.as_deref() != Some(p.short.as_str()) {
                let sent = ui::set_status_icon(
                    "waiting",
                    Some(ui::StatusIcon::Robot),
                    Some(p.short.as_str()),
                );
                ui.icon_short = sent.is_ok().then_some(p.short);
            }
            let _ = st.set("waiting");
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
        let mut row = Row::new(r.id, r.title).group(r.group);
        if !r.detail.is_empty() {
            row = row.detail(r.detail);
        }
        for b in r.badges {
            row = row.badge(b);
        }
        if r.attention {
            row = row.tone(Tone::Warning);
        }
        row
    });
    if ListPanel::new("sessions", "Agents")
        .rows(rows)
        .row_action(Button::new("open", "Open"))
        .row_action(Button::new("transcript", "Show Transcript"))
        .button(Button::new("demo", "Demo"))
        .show()
        .is_ok()
    {
        ui.list_open = true;
    }
}

fn show_transcript(ui: &mut Ui, chan: u64, key: &str) {
    let (title, mut text) = ui.model.transcript(chan, key);
    if let Some(n) = &ui.note {
        text = format!("{n}\n\n{text}");
    }
    let mut p = TextPanel::new("transcript", title).text(text);
    if ui.note.is_none() && ui.model.session(chan, key).is_some_and(|s| !s.read_only) {
        p = p.button(Button::new("prompt", "Send Prompt\u{2026}"));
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
                        TextPanel::new("install", format!("Agents: {what} Hooks")).text(text);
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
/// pane's session.
fn target(ui: &Ui) -> Option<(u64, u64)> {
    if let Ok(Some(p)) = terminal::focused_pane()
        && let Ok(d) = sessions::pane_details(p.id)
        && let Some(s) = d.session
        && let Some(chan) = ui.model.chan_of(s)
    {
        return Some((chan, s));
    }
    let (chan, r) = ui.model.remotes.iter().find(|(c, _)| **c != 0)?;
    Some((*chan, r.session))
}

/// Where a started or resumed agent opens (the `open_in` setting, read
/// each time so a change applies at once).
fn open_in() -> OpenIn {
    settings::get_all()
        .ok()
        .and_then(|s| s.string("open_in"))
        .map_or(OpenIn::Tab, |v| OpenIn::parse(&v))
}

/// Starts `l` in the window the person looks at. A folder that no longer
/// exists is refused by the host (`invalid`): nothing starts, and the
/// person is told which folder is gone.
fn open_launch(l: &Launch) -> Result<(), String> {
    let res = match open_in() {
        OpenIn::Window => windows::open(&windows::OpenWindowRequest {
            session: None,
            launch: Some(windows::Launch::Argv(l.argv.clone())),
            cwd: Some(l.cwd.clone()),
            want: None,
        })
        .map(|_| ()),
        how => terminal::Open::argv(l.argv.clone())
            .cwd(l.cwd.clone())
            .placement(if how == OpenIn::Split {
                terminal::Placement::SplitRight
            } else {
                terminal::Placement::NewTab
            })
            .open()
            .map(|_| ()),
    };
    match res {
        Ok(()) => Ok(()),
        Err(Error::Invalid(_)) => Err(model::folder_gone(&l.cwd)),
        Err(e) => Err(format!("The agent could not be started: {e}.")),
    }
}

/// This window's pane that shows the daemon's `pane` of `session`: among
/// the panes of `here` (this window's sessions that reach that daemon),
/// or with `None`, among the panes of this computer's own daemon.
fn find_pane(here: Option<&[u64]>, session: u64, pane: u64) -> Option<u64> {
    for p in terminal::list_panes().ok()? {
        let Ok(sessions::Place::Session(sp)) = sessions::place(p.id) else {
            continue;
        };
        if sp.session != session || sp.pane != pane {
            continue;
        }
        match here {
            Some(h) => {
                if sessions::pane_details(p.id)
                    .ok()
                    .and_then(|d| d.session)
                    .is_some_and(|s| h.contains(&s))
                {
                    return Some(p.id);
                }
            }
            None => {
                if matches!(sp.link, sessions::ServiceLink::ThisService) {
                    return Some(p.id);
                }
            }
        }
    }
    None
}

/// Whether one of this window's sessions `here` is on this computer's own
/// daemon.
fn local(here: &[u64]) -> bool {
    let Ok(panes) = terminal::list_panes() else {
        return false;
    };
    panes.iter().any(|p| {
        sessions::pane_details(p.id)
            .ok()
            .and_then(|d| d.session)
            .is_some_and(|s| here.contains(&s))
            && matches!(
                sessions::place(p.id),
                Ok(sessions::Place::Session(sp))
                    if matches!(sp.link, sessions::ServiceLink::ThisService)
            )
    })
}

/// Goes to an agent's pane: in a window of this app when its session is
/// shown here, else after opening the session in a window.
fn focus_agent(
    ui: &mut Ui,
    here: &[u64],
    session: u64,
    pane: u64,
    name: Option<String>,
) -> Result<(), String> {
    if let Some(p) = find_pane(Some(here), session, pane) {
        return terminal::focus(p).map_err(|e| format!("The pane could not be focused: {e}."));
    }
    if !local(here) {
        return Err(
            "This agent runs in a session of another computer or account that no window here shows. Attach to that session to go to it."
                .into(),
        );
    }
    let name = name
        .ok_or("The session this agent runs in has no name, so it cannot be opened in a window.")?;
    windows::open_session(&name, None)
        .map_err(|e| format!("The session {name} could not be opened in a window: {e}."))?;
    ui.pending = Some(Pending {
        session,
        pane,
        tries: 0,
    });
    let _ = timers::after(PENDING_MS);
    Ok(())
}

/// The pane of a session just opened in a window, once it is there.
fn retry_pending(ui: &mut Ui) {
    let Some(mut p) = ui.pending.take() else {
        return;
    };
    if let Some(found) = find_pane(None, p.session, p.pane) {
        let _ = terminal::focus(found);
        return;
    }
    if p.tries < PENDING_TRIES {
        p.tries += 1;
        ui.pending = Some(p);
        let _ = timers::after(PENDING_MS);
    }
}

/// Shows a transcript, subscribing to it (and letting the previous one
/// go).
fn open_transcript(ui: &mut Ui, chan: u64, key: String, note: Option<String>) {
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
    ui.note = note;
    ui.model.shown = Some((chan, key.clone()));
    show_transcript(ui, chan, &key);
}

fn run_choice(ui: &mut Ui, c: Choice) {
    let outcome = match c {
        Choice::Nothing => Ok(()),
        Choice::ToggleRecent => {
            ui.model.recent_open = !ui.model.recent_open;
            show_list(ui);
            Ok(())
        }
        Choice::Transcript { chan, key, note } => {
            open_transcript(ui, chan, key, note);
            Ok(())
        }
        Choice::Focus {
            sessions: here,
            session,
            pane,
            name,
            ..
        } => focus_agent(ui, &here, session, pane, name),
        Choice::Resume(l) => open_launch(&l),
        Choice::Refuse(why) => Err(why),
    };
    if let Err(why) = outcome {
        let _ = ui::notify("Agents", &why);
    }
}

fn action(ui: &mut Ui, id: &str) -> Result<(), String> {
    if let Some(agent) = model::start_agent(id) {
        let cwd = terminal::focused_pane().ok().flatten().and_then(|p| p.cwd);
        let l = model::start(agent, cwd.as_deref())?;
        return open_launch(&l);
    }
    match id {
        "open" => {
            show_list(ui);
            Ok(())
        }
        "prompt" => {
            if ui.model.shown.is_none() {
                return Err("Open an agent in the list first.".into());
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
            let (agent, remove) = match a {
                "install-claude" => (Agent::Claude, false),
                "install-codex" => (Agent::Codex, false),
                "remove-claude" => (Agent::Claude, true),
                "remove-codex" => (Agent::Codex, true),
                _ => {
                    // Only an action the manifest names and this build does
                    // not know gets here: never another agent's.
                    log::warn(&format!("the action {a} is not known: nothing was done"));
                    return Ok(());
                }
            };
            let (chan, _) = target(ui).ok_or("This window is not attached to a session daemon.")?;
            send(chan, &ClientMsg::InstallPreview { agent, remove });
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
            let c = if r.action == "transcript" {
                ui.model.transcript_of(&r.row).unwrap_or(Choice::Nothing)
            } else {
                ui.model.choose(&r.row)
            };
            run_choice(ui, c);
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
                ui.note = None;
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
        UI.with(|u| {
            let mut ui = u.borrow_mut();
            retry_pending(&mut ui);
            sync_sessions(&mut ui);
        });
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
