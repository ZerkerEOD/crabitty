//! The bundled plugins in the GUI (`docs/specs/plugins.md` 12.3, 14.7):
//! the GUI's plugin host (the platform factory, as the GUI binary installs
//! it) finds the SSH manager and the audit log in a bundled directory laid
//! out as the install prefix is (`SMOKE_BUNDLED`: `<id>/plugin.toml`,
//! `<id>/bin/<executable>`, the workspace's binaries), starts them through
//! the plugin tool's sandbox launcher in their bands, and the scenario
//! checks: their palette entries and status segments appear; the SSH host
//! list panel opens from the action; a command run in a bash pane with
//! shell integration reaches the audit log's files; the audit log's history
//! tab opens from the palette, its search finds the command and Enter shows
//! the pane's timeline with it; the high-risk indicator
//! stays dark (the audit log receives command lines, `terminal.commands`,
//! which is a bundled plugin's declared work); a running task is parked;
//! the settings window shows the two halves of Agents in one card and the
//! Audit Log and Layouts cards running.
//! One read-back shows the tray band and the plugin status segments
//! together (the theme is the test's choice, so the test runs once dark
//! and once light). The test reads the
//! start-up trace for the plugin marks' order.
//!
//! Isolation: the test's HOME and XDG directories, no session bus (so no
//! keychain: the audit log runs unsigned), no agent socket, and the SSH
//! manager reads the fixture configuration named by its
//! `ssh_config_file` setting.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use crabitty_config::ActionRef;
use crabitty_core::input::{Key, Modifiers, NamedKey};
use gtk4::prelude::*;

use super::super::window::Shell;
use super::{
    Lines, Plan, check_frame, grid, key_event, patient, say, sleep, tool, type_line, wait,
    x11_window,
};

/// The SSH manager's id.
pub(crate) const SSH: &str = "io.zerkersec.ssh-manager";
/// The audit log's id.
pub(crate) const AUDIT: &str = "io.zerkersec.audit-log";
/// Every bundled plugin `scripts/stage-bundled-plugins.sh` lays out: the
/// settings page lists each, and each can be disabled (the agents service
/// runs only in session daemons; the GUI lists it as such).
pub(crate) const BUNDLED: [&str; 7] = [
    SSH,
    AUDIT,
    "io.zerkersec.notify-channels",
    "io.zerkersec.agents",
    "io.zerkersec.agents-ui",
    "io.zerkersec.layouts",
    "io.zerkersec.repositories",
];

/// The plugins the settings page lists (the host's summaries) and their
/// states.
fn summaries(shell: &Rc<Shell>) -> Vec<(String, crabitty_core::plugins::PluginState)> {
    shell
        .app()
        .and_then(|app| {
            let process = app.instance.borrow().process_state().clone();
            process.with_plugin_bridge(|b| b.contributions())
        })
        .map(|c| {
            c.plugins
                .iter()
                .map(|p| (p.id.clone(), p.state.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn set_enabled(shell: &Rc<Shell>, id: &str, on: bool) {
    if let Some(app) = shell.app() {
        let process = app.instance.borrow().process_state().clone();
        process.with_plugin_bridge(|b| b.set_enabled(id, on));
    }
}

/// Installs the GUI's plugin host factory over the platform store, with
/// the bundled directory and the plugin tool the test names.
pub(crate) fn install_host() {
    let mut f = crabitty_plugin_host::platform::PlatformFactory::new();
    if let Some(t) = std::env::var_os("SMOKE_PLUGIN_TOOL") {
        f = f.with_tool(t.into());
    }
    if let Some(b) = std::env::var_os("SMOKE_BUNDLED")
        && let Some(mut layout) = crabitty_plugin_package::store::Layout::platform()
    {
        layout.bundled = Some(PathBuf::from(b));
        f = f.with_layout(layout);
    }
    crabitty_core::plugins::set_bridge_factory(std::sync::Arc::new(f));
}

pub(crate) fn listed(shell: &Rc<Shell>, action: &str) -> bool {
    shell
        .with_term(|t, _| {
            t.plugin_contributions()
                .palette
                .iter()
                .any(|e| e.action.to_string() == action)
        })
        .unwrap_or(false)
}

pub(crate) fn segment(shell: &Rc<Shell>, plugin: &str) -> Option<String> {
    shell
        .with_term(|t, _| {
            t.plugin_status()
                .into_iter()
                .find(|s| s.plugin == plugin)
                .map(|s| s.text)
        })
        .flatten()
}

/// Where a missing segment was lost: the plugin's state, the host's
/// published status items (the bridge's contributions) and the window's.
fn status_diagnosis(shell: &Rc<Shell>) -> String {
    shell
        .with_term(|t, _| {
            let state = t.plugin_summary(SSH).map(|s| format!("{:?}", s.state));
            let published: Vec<String> = t
                .plugin_contributions()
                .status
                .iter()
                .map(|s| format!("{}/{}={:?}", s.plugin, s.item, s.text))
                .collect();
            format!(" diag: ssh state {state:?}; published {published:?}")
        })
        .unwrap_or_default()
}

/// Whether the audit log in `folder` holds the `command` record (not only
/// the start record) of a command line containing `marker`: it is written
/// when the pane's next command starts or two seconds after the command
/// ended (its output waits for the next command line).
pub(crate) fn command_record(folder: &str, marker: &str) -> bool {
    audit_log_text_in(folder)
        .lines()
        .any(|l| l.contains("\"kind\":\"command\"") && l.contains(marker))
}

/// The records of the audit log's instance whose data folder is `folder`
/// (`data`: the window's; `data@sessiond`: the session daemon's).
pub(crate) fn audit_log_text_in(folder: &str) -> String {
    let Some(data) = std::env::var_os("XDG_DATA_HOME") else {
        return String::new();
    };
    let data = Path::new(&data)
        .join(crabitty_brand::DIR_NAME)
        .join("plugins")
        .join(AUDIT)
        .join(folder);
    // Every log folder of the plugin's data folder (the current log, an
    // older one, one of a second process).
    let mut out = String::new();
    let Ok(folders) = std::fs::read_dir(data) else {
        return out;
    };
    for f in folders.flatten() {
        if !f.file_name().to_string_lossy().starts_with("log") {
            continue;
        }
        if let Ok(rd) = std::fs::read_dir(f.path()) {
            for e in rd.flatten() {
                out.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
            }
        }
    }
    out
}

/// The recordings of the audit log's instance whose data folder is
/// `folder` (`data`, `data@sessiond`): each file's name and text, by name.
pub(crate) fn audit_recordings_in(folder: &str) -> Vec<(String, String)> {
    let Some(data) = std::env::var_os("XDG_DATA_HOME") else {
        return Vec::new();
    };
    let dir = Path::new(&data)
        .join(crabitty_brand::DIR_NAME)
        .join("plugins")
        .join(AUDIT)
        .join(folder)
        .join("recordings");
    let mut out: Vec<(String, String)> = std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .map(|e| {
                    (
                        e.file_name().to_string_lossy().into_owned(),
                        std::fs::read_to_string(e.path()).unwrap_or_default(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// The Agents ids of the window and of the session daemon.
const AGENTS: [&str; 2] = ["io.zerkersec.agents-ui", "io.zerkersec.agents"];
/// The plugins whose cards must read "Running".
const RUNNING: [&str; 2] = [AUDIT, "io.zerkersec.layouts"];

/// Opens the settings window's Plugins page and reads the cards: whether
/// one card holds both Agents ids (the window half's card, its About
/// naming the other, and no card of the other's own), and whether the
/// Audit Log and Layouts cards read "Running" within the patient wait
/// (with what they read when not). Closes the window again.
async fn settings_cards(shell: &Rc<Shell>) -> (bool, String) {
    use super::super::settings_ui::find_named;
    let Some(app) = shell.app() else {
        return (false, "no app".into());
    };
    app.open_settings(shell);
    let opened = wait(patient(5), || app.settings.borrow().is_some()).await;
    let Some(w) = app.settings.borrow().as_ref().map(|s| s.window.clone()) else {
        return (false, format!("settings did not open ({opened})"));
    };
    wait(patient(3), || w.is_mapped()).await;
    if let Some(s) = app.settings.borrow().as_ref() {
        s.select_page("plugins");
    }
    let state = |id: &str| {
        find_named(w.upcast_ref(), &format!("plugin:{id}"))
            .and_then(|c| find_named(&c, "plugin-state"))
            .and_then(|l| l.downcast::<gtk4::Label>().ok())
            .map(|l| l.text().to_string())
            .unwrap_or_default()
    };
    let running = wait(patient(10), || {
        RUNNING.iter().all(|id| state(id) == "Running")
    })
    .await;
    let read: Vec<String> = RUNNING
        .iter()
        .map(|id| format!("{id}={:?}", state(id)))
        .collect();
    let card = find_named(w.upcast_ref(), &format!("plugin:{}", AGENTS[0]));
    if let Some(x) = card
        .as_ref()
        .and_then(|c| find_named(c, &format!("about:{}", AGENTS[0])))
        .and_then(|x| x.downcast::<gtk4::Expander>().ok())
    {
        x.set_expanded(true);
    }
    sleep(200).await;
    let one_card = card.as_ref().is_some_and(|c| {
        AGENTS
            .iter()
            .all(|id| find_named(c, &format!("plugin-id:{id}")).is_some())
    }) && find_named(w.upcast_ref(), &format!("plugin:{}", AGENTS[1])).is_none();
    w.close();
    sleep(300).await;
    let running = if running {
        "true".to_owned()
    } else {
        format!("false {}", read.join(" "))
    };
    (one_card, running)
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

/// The rows of the pane shown (the view tab's while it is selected).
fn shown(shell: &Rc<Shell>) -> String {
    shell
        .with_term(|t, _| {
            let Some((id, _)) = t.layout().panes.first().copied() else {
                return String::new();
            };
            let Some(p) = t.pane_by_id(id) else {
                return String::new();
            };
            let p = p.lock();
            let g = p.grid();
            (0..p.size().rows)
                .filter_map(|r| g.active_row(r).map(|row| row.text().trim_end().to_owned()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// The audit log's history tab: opened from the palette's entry, a search
/// for `marker` finds its command, Enter shows that pane's timeline with the
/// command as a block, and that block selected (`block`); back at the
/// search the first result is selected
/// below the line about what is searched (`selected`), and Up then Enter
/// open the page of what is searched at its first line (`page`); three
/// Esc close the tab again. The block's body is
/// the command's stored output (`body=output`), or `not-stored` when the
/// sentence for output that was not stored shows in its place.
pub(crate) async fn history(shell: &Rc<Shell>, marker: &str) -> String {
    let open = format!("plugin_view.open:{AUDIT}/history");
    let entry = wait(patient(20), || listed(shell, &open)).await;
    let ran = perform(shell, &open);
    let opened = wait(patient(20), || view_tab(shell) == (true, true)).await;
    for c in marker.chars() {
        key_event(shell, Key::Char(c), Modifiers::NONE, &c.to_string());
    }
    let command = format!("echo {marker}");
    let found = wait(patient(20), || shown(shell).contains(&command)).await;
    let at_enter = shown(shell);
    let facts = |shell: &Rc<Shell>| shell.with_term(|t, _| t.view_facts()).flatten();
    // The block the selected result names: the timeline must open with it
    // selected, also the first time, while its rows are still being read.
    let chosen = facts(shell).and_then(|f| {
        let hit = f.hits.get(f.selected_hit?)?;
        hit.2.contains(&command).then(|| hit.1.clone()).flatten()
    });
    key_event(shell, Key::Named(NamedKey::Enter), Modifiers::NONE, "");
    // Enter on a hit leaves the search at once (its timeline is asked).
    let left_search = shell
        .with_term(|t, _| t.view_query().is_none())
        .unwrap_or(false);
    let timeline = wait(patient(20), || {
        let t = shown(shell);
        t.contains(&command) && (t.contains("Not stored") || t.matches(marker).count() > 1)
    })
    .await;
    let body = if shown(shell).contains("Not stored") {
        "not-stored"
    } else {
        "output"
    };
    // What the tab showed instead, for a timeline that did not come.
    let seen = if timeline {
        String::new()
    } else {
        let query = shell
            .with_term(|t, _| t.view_query().map(str::to_owned))
            .flatten();
        let rows = |text: &str| {
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .take(20)
                .collect::<Vec<_>>()
                .join("|")
        };
        format!(
            " left_search={left_search} query={query:?} rows={} at_enter={}",
            rows(&shown(shell)),
            rows(&at_enter)
        )
    };
    // Back at the search: its first result is selected, below the line
    // that says what is searched; Up and Enter open the page of what is
    // searched with its first line selected, and Esc comes back.
    let (mut selected, mut page) = (false, false);
    let mut block = String::from("false");
    if timeline {
        let at = wait(patient(10), || {
            chosen.is_some() && facts(shell).is_some_and(|f| f.selected_block == chosen)
        })
        .await;
        block = if at {
            "true".to_owned()
        } else {
            format!(
                "false(chosen={chosen:?},selected={:?})",
                facts(shell).and_then(|f| f.selected_block)
            )
        };
        key_event(shell, Key::Named(NamedKey::Escape), Modifiers::NONE, "");
        selected = wait(patient(20), || {
            facts(shell).is_some_and(|f| {
                f.query.is_some()
                    && f.hits.first().is_some_and(|h| h.0 == "scope")
                    && f.selected_hit == Some(1)
                    && f.hits.get(1).is_some_and(|h| h.2.contains(&command))
            })
        })
        .await;
        key_event(shell, Key::Named(NamedKey::Up), Modifiers::NONE, "");
        key_event(shell, Key::Named(NamedKey::Enter), Modifiers::NONE, "");
        page = wait(patient(20), || {
            facts(shell).is_some_and(|f| {
                f.page_title.as_deref() == Some("What is searched")
                    && f.selected_block.as_deref() == Some("local")
                    && f.rows
                        .iter()
                        .any(|r| r.contains("Search this computer: On"))
            })
        })
        .await;
        key_event(shell, Key::Named(NamedKey::Escape), Modifiers::NONE, "");
        let _ = wait(patient(10), || {
            facts(shell).is_some_and(|f| f.query.is_some())
        })
        .await;
    }
    // Esc until the tab is closed, and not once more: a key after that
    // would go to the pane's shell.
    for _ in 0..3 {
        if view_tab(shell) == (false, false) {
            break;
        }
        key_event(shell, Key::Named(NamedKey::Escape), Modifiers::NONE, "");
        sleep(300).await;
    }
    let closed = wait(patient(10), || view_tab(shell) == (false, false)).await;
    format!(
        "entry={entry} ran={ran} opened={opened} found={found} timeline={timeline} \
         body={body} closed={closed} selected={selected} page={page} block={block}{seen}"
    )
}

fn parked(shell: &Rc<Shell>) -> usize {
    shell.with_term(|t, _| t.parked_panes().len()).unwrap_or(0)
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
    let theme = std::env::var("SMOKE_THEME").unwrap_or_else(|_| "dark".into());
    let x11 = if plan.wayland {
        None
    } else {
        x11_window(&shell).await
    };
    if let Some(id) = &x11 {
        let _ = tool("xdotool", &["windowfocus", "--sync", id]).await;
    }
    let prompt = wait(patient(15), || {
        grid(&shell)
            .iter()
            .any(|r| r.trim_end().ends_with('$') || r.trim_end().ends_with('#'))
    })
    .await;
    say(&lines, "prompt", prompt);

    // Contributions of both bundled plugins, after the first frame.
    let entries = wait(patient(20), || {
        listed(&shell, &format!("{SSH}.hosts")) && listed(&shell, &format!("{AUDIT}.show"))
    })
    .await;
    say(&lines, "bundled_palette", entries);
    let segments = wait(patient(20), || {
        segment(&shell, SSH).is_some() && segment(&shell, AUDIT).is_some()
    })
    .await;
    say(
        &lines,
        "bundled_status",
        format!(
            "{segments} ssh={:?} audit={:?}{}",
            segment(&shell, SSH),
            segment(&shell, AUDIT),
            if segments {
                String::new()
            } else {
                status_diagnosis(&shell)
            }
        ),
    );

    // The SSH host list from the fixture configuration.
    let ran = perform(&shell, &format!("{SSH}.hosts"));
    let opened = match shell.app() {
        Some(app) => {
            wait(patient(15), || {
                app.panels.borrow().get(SSH, "hosts").is_some()
            })
            .await
        }
        None => false,
    };
    say(&lines, "ssh_hosts_panel", format!("{ran} {opened}"));
    // Taken out of the registry first: closing the window updates it.
    let panel = shell
        .app()
        .and_then(|app| app.panels.borrow().get(SSH, "hosts"));
    if let Some(p) = panel {
        say(&lines, "ssh_hosts_title", p.title());
        p.window.close();
    }
    if let Some(id) = &x11 {
        let _ = tool("xdotool", &["windowfocus", "--sync", id]).await;
    }

    // A command in the integrated bash pane reaches the audit log.
    let marker = format!("audit-marker-{}", std::process::id());
    type_line(&shell, &plan, &format!("echo {marker}")).await;
    let logged = wait(patient(20), || command_record("data", &marker)).await;
    // When it did not arrive: was the plugin running then?
    let diag = if logged {
        String::new()
    } else {
        let state = summaries(&shell)
            .into_iter()
            .find(|(id, _)| id == AUDIT)
            .map(|(_, s)| s);
        format!(" diag: audit state {state:?}")
    };
    say(&lines, "audit_logged", format!("{logged}{diag}"));
    say(&lines, "history", history(&shell, &marker).await);
    if let Some(id) = &x11 {
        let _ = tool("xdotool", &["windowfocus", "--sync", id]).await;
    }
    // The indicator stays dark: a bundled plugin reading commands is its
    // declared work. Long enough for the host's report to have arrived.
    sleep(1500).await;
    let lit = shell
        .with_term(|t, _| t.plugin_indicator().is_some())
        .unwrap_or(false);
    say(
        &lines,
        "indicator",
        format!(
            "{lit} {:?}",
            shell
                .with_term(|t, _| t.plugin_indicator().map(str::to_owned))
                .flatten()
        ),
    );

    // A parked running task beside the segments.
    type_line(
        &shell,
        &plan,
        "for i in 1 2 3 4 5 6 7 8; do echo tick $i; sleep 1; done",
    )
    .await;
    wait(patient(5), || grid(&shell).iter().any(|r| r == "tick 1")).await;
    let r = perform(&shell, "park_pane");
    let one = wait(patient(5), || parked(&shell) == 1).await;
    say(&lines, "parked", format!("{r} {one}"));
    sleep(600).await;
    let still_lit = shell
        .with_term(|t, _| t.plugin_indicator().is_some())
        .unwrap_or(false);
    say(&lines, "together", format!("indicator={still_lit}"));
    check_frame(&shell, &plan, &lines, &format!("bundled_{theme}")).await;

    // Every bundled plugin is listed on the settings page, and each can be
    // disabled and enabled again.
    let all = wait(patient(10), || {
        let have = summaries(&shell);
        BUNDLED.iter().all(|id| have.iter().any(|(h, _)| h == id))
    })
    .await;
    let have = summaries(&shell);
    let missing: Vec<&str> = BUNDLED
        .iter()
        .copied()
        .filter(|id| !have.iter().any(|(h, _)| h == id))
        .collect();
    // In the settings window: one card holds both halves of Agents, and
    // the Audit Log and Layouts cards say they are running (after a new
    // build these two once sat at "not running").
    let (one_card, running) = settings_cards(&shell).await;
    say(
        &lines,
        "bundled_listed",
        format!("{all} {missing:?} agents_one_card={one_card}"),
    );
    say(&lines, "bundled_running", running);
    let mut not_disabled = Vec::new();
    for id in BUNDLED {
        set_enabled(&shell, id, false);
        let off = wait(patient(10), || {
            summaries(&shell)
                .iter()
                .any(|(h, s)| h == id && *s == crabitty_core::plugins::PluginState::Disabled)
        })
        .await;
        if !off {
            not_disabled.push(id);
        }
        set_enabled(&shell, id, true);
    }
    say(
        &lines,
        "bundled_disabled",
        format!("{} {not_disabled:?}", not_disabled.is_empty()),
    );

    // Let the parked task end, so closing the window asks nothing.
    wait(patient(15), || {
        shell
            .with_term(|t, _| {
                t.tray()
                    .tasks()
                    .iter()
                    .all(|k| !matches!(k.state, crabitty_core::park::TaskState::Running))
            })
            .unwrap_or(true)
    })
    .await;
    say(&lines, "exiting", "");
    shell.window.close();
}
