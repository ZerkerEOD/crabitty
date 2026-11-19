//! The plugin of the 20-plugin start-up fixture (plugins spec 13.2): the
//! SDK template plus 200 dynamic palette entries set at activation, so the
//! host caches them in the manifest index (`perf/fixture20.sh`).

use crabitty_plugin_sdk::{ActionContext, Activation, Plugin, log, palette, ui};

struct Fixture;

impl Plugin for Fixture {
    fn activate(info: Activation) -> Result<(), String> {
        log::info(&format!("activated by {}", info.reason));
        let entries: Vec<_> = (1..=200)
            .map(|i| {
                palette::entry(
                    "a01",
                    Some(&format!("host-{i:03}")),
                    &format!("Connect to host-{i:03}.example.internal"),
                )
            })
            .collect();
        palette::set(&entries).map_err(|e| e.to_string())
    }

    fn run_action(
        id: String,
        argument: Option<String>,
        _context: ActionContext,
    ) -> Result<(), String> {
        let what = argument.unwrap_or_default();
        ui::notify("Fixture", &format!("{id} {what}")).map_err(|e| e.to_string())
    }
}

crabitty_plugin_sdk::export!(Fixture);
