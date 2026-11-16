//! A minimal plugin: one action that shows a notification.

use hermitty_plugin_sdk::{ActionContext, Activation, Plugin, log, ui};

struct Hello;

impl Plugin for Hello {
    fn activate(info: Activation) -> Result<(), String> {
        log::info(&format!("activated by {}", info.reason));
        Ok(())
    }

    fn run_action(
        id: String,
        argument: Option<String>,
        _context: ActionContext,
    ) -> Result<(), String> {
        match id.as_str() {
            "greet" => {
                let who = argument.unwrap_or_else(|| "world".into());
                ui::notify("Hello", &format!("Hello, {who}!")).map_err(|e| e.to_string())
            }
            other => Err(format!("unknown action {other}")),
        }
    }
}

hermitty_plugin_sdk::export!(Hello);
