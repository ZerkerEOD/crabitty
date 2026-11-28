//! The bundled plugins in the GUI (`docs/specs/plugins.md` 12.3, 14.7):
//! the GUI's plugin host (the platform factory, as the GUI binary installs
//! it) finds the SSH manager and the audit log in a bundled directory laid
//! out as the install prefix is (`SMOKE_BUNDLED`: `<id>/plugin.toml`,
//! `<id>/bin/<executable>`, the workspace's binaries), starts them through
//! the plugin tool's sandbox launcher in their bands, and the scenario
//! checks: their palette entries and status segments appear; the SSH host
//! list panel opens from the action; a command run in a bash pane with
//! shell integration reaches the audit log's files; the high-risk indicator
//! stays dark (the audit log receives command lines, `terminal.commands`,
//! which is a bundled plugin's declared work); a running task is parked.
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
use gtk4::prelude::*;

use super::super::window::Shell;
use super::{
    Lines, Plan, check_frame, grid, patient, say, sleep, tool, type_line, wait, x11_window,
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
    "io.zerkersec.notify-email",
    "io.zerkersec.agents",
    "io.zerkersec.agents-ui",
    "io.zerkersec.layouts",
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

fn segment(shell: &Rc<Shell>, plugin: &str) -> Option<String> {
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

fn audit_log_text() -> String {
    let Some(data) = std::env::var_os("XDG_DATA_HOME") else {
        return String::new();
    };
    let data = Path::new(&data)
        .join(crabitty_brand::DIR_NAME)
        .join("plugins")
        .join(AUDIT)
        .join("data");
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
    let logged = wait(patient(20), || audit_log_text().contains(&marker)).await;
    say(&lines, "audit_logged", logged);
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
    say(&lines, "bundled_listed", format!("{all} {missing:?}"));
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
