//! A minimal plugin: one action that shows a notification.

use hermitty_plugin_sdk::host::{log, ui};
use hermitty_plugin_sdk::types::LogLevel;
use hermitty_plugin_sdk::{ActionContext, Activation, Plugin};

struct Hello;

impl Plugin for Hello {
    fn activate(info: Activation) -> Result<(), String> {
        log::write(LogLevel::Info, &format!("activated by {}", info.reason));
        Ok(())
    }

    fn run_action(id: String, argument: Option<String>, _context: ActionContext) -> Result<(), String> {
        match id.as_str() {
            "greet" => {
                let who = argument.unwrap_or_else(|| "world".into());
                ui::notify("Hello", &format!("Hello, {who}!"), ui::Urgency::Normal)
                    .map_err(|e| format!("{e:?}"))
            }
            other => Err(format!("unknown action {other}")),
        }
    }
}

hermitty_plugin_sdk::export!(Hello);
