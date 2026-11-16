//! Phase 4 end to end (`docs/specs/plugins.md` 4.1, 4.8, 14.7): the real
//! plugin host, created by the GUI's factory after the first frame, over a
//! store the test filled with the `hermitty-plugin` tool (the SDK template
//! plugin). The scenario waits for the plugin's palette entry, runs the
//! action (activating the plugin), waits for its notification to pass the
//! core's policy, disables the plugin with `<launcher> +plugin disable`
//! (which edits the config file the window watches) and waits for the entry
//! to go, without a restart. The test reads the start-up trace this child
//! writes (`SMOKE_TRACE`) for the plugin marks' order.

use std::rc::Rc;

use gtk4::prelude::*;
use hermitty_config::ActionRef;

use super::super::window::Shell;
use super::{Lines, Plan, patient, say, wait};

/// The template plugin's id and action.
const ID: &str = "dev.example.hello";

/// Installs the GUI's plugin host factory (as the GUI binary's `main`
/// does), with the plugin tool the test names.
pub(crate) fn install_host() {
    let mut f = hermitty_plugin_host::platform::PlatformFactory::new();
    if let Some(t) = std::env::var_os("SMOKE_PLUGIN_TOOL") {
        f = f.with_tool(t.into());
    }
    hermitty_core::plugins::set_bridge_factory(std::sync::Arc::new(f));
}

fn listed(shell: &Rc<Shell>, action: &ActionRef) -> bool {
    shell
        .with_term(|t, _| {
            t.plugin_contributions()
                .palette
                .iter()
                .any(|e| &e.action == action)
        })
        .unwrap_or(false)
}

fn state(shell: &Rc<Shell>) -> String {
    shell
        .with_term(|t, _| {
            t.plugin_contributions()
                .plugins
                .iter()
                .find(|p| p.id == ID)
                .map(|p| format!("{:?}", p.state))
        })
        .flatten()
        .unwrap_or_else(|| "absent".into())
}

pub(crate) async fn scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    let Ok(greet) = ActionRef::parse(&format!("{ID}.greet")) else {
        return;
    };
    let entry = wait(patient(10), || listed(&shell, &greet)).await;
    say(&lines, "plugin_palette_entry", entry);
    say(&lines, "plugin_state_before", state(&shell));
    // Run it as the palette does (the action dispatcher).
    let ran = shell
        .with_term(|t, h| t.perform(h, &greet).map_err(|e| e.to_string()))
        .unwrap_or_else(|| Err("no window".into()));
    say(&lines, "plugin_action_ran", format!("{ran:?}"));
    let notified = wait(patient(10), || {
        lines
            .borrow()
            .iter()
            .any(|l| l.contains("notification_policy") && l.contains("Hello, world!"))
    })
    .await;
    say(&lines, "plugin_notified", notified);
    say(&lines, "plugin_state_after_run", state(&shell));
    // Disable through the command line: the tool edits `plugins.disabled`
    // in the user file; the config watcher brings it here.
    match &plan.launcher {
        Some(l) => {
            let out = std::process::Command::new(l)
                .args(["+plugin", "disable", ID])
                .output();
            let ok = out.as_ref().is_ok_and(|o| o.status.success());
            say(&lines, "plugin_disable_command", ok);
            if let Ok(o) = &out
                && !ok
            {
                eprintln!(
                    "disable: {}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
            }
        }
        None => say(&lines, "plugin_disable_command", "no launcher"),
    }
    let gone = wait(patient(10), || !listed(&shell, &greet)).await;
    say(&lines, "plugin_entry_removed", gone);
    say(&lines, "plugin_state_after_disable", state(&shell));
    say(&lines, "exiting", "");
    shell.window.close();
}
