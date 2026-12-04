# Cookbook

Short, complete shapes. Each lists the manifest lines it needs. Rust uses
`crabitty_plugin_sdk::*`, Go `github.com/ZerkerEOD/crabitty/sdk/go/...`.

## A status item updated by a timer

A clock-like segment that refreshes every 5 s while the plugin is active. The plugin must be
active for the timer to run, so it activates at start (in the idle band).

```toml
priority = "idle"
activation = ["onStartupFinished"]
capabilities = ["ui.status"]

[[status]]
id = "uptime"
title = "Uptime"
```

```rust
use std::cell::Cell;
use crabitty_plugin_sdk::{Activation, Plugin, timers, ui};

thread_local! { static TICKS: Cell<u64> = const { Cell::new(0) }; }

struct Uptime;
impl Plugin for Uptime {
    fn activate(_: Activation) -> Result<(), String> {
        timers::every(5_000).map_err(|e| e.to_string())?;
        ui::Status::new("up 0 s").set("uptime").map_err(|e| e.to_string())
    }
    fn on_timer(_id: u64) {
        let n = TICKS.with(|t| { t.set(t.get() + 1); t.get() });
        let _ = ui::Status::new(format!("up {} s", n * 5)).set("uptime");
    }
}
crabitty_plugin_sdk::export!(Uptime);
```

```go
var ticks int

func init() {
	plugin.Register(plugin.Handlers{
		Activate: func(plugin.Activation) error {
			if _, err := timers.Every(5000); err != nil {
				return err
			}
			return ui.SetStatus("uptime", nil, ui.Status{Text: "up 0 s"})
		},
		OnTimer: func(uint64) {
			ticks++
			ui.SetStatus("uptime", nil, ui.Status{Text: fmt.Sprintf("up %d s", ticks*5)})
		},
	})
}
```

Timers fire at least 100 ms apart; at most 16 per plugin. A repeating timer keeps the plugin
loaded; cancel it (`timers::cancel` / `timers.Cancel`) when you no longer need it.

## A list panel with row actions

```toml
capabilities = ["ui.panel", "clipboard.write"]

[[actions]]
name = "show"
title = "Bookmarks: Show"

[[panels]]
id = "bookmarks"
title = "Bookmarks"
```

```rust
fn show() -> crabitty_plugin_sdk::Result<()> {
    ListPanel::new("bookmarks", "Bookmarks")
        .row(Row::new("1", "Repository").detail("https://example.com/repo").group("work"))
        .row(Row::new("2", "Notes").detail("https://example.com/notes").group("home"))
        .row_action(Button::new("copy", "Copy URL"))
        .row_action(Button::new("delete", "Delete").tone(Tone::Warning))
        .show()
}

fn on_ui(event: UiEvent) {
    if let UiEvent::Row(r) = event {
        match r.action.as_str() {
            "copy" | "" => { let _ = clipboard::write_text(&url_of(&r.row)); }
            "delete" => { remove(&r.row); let _ = show(); }   // show again = replace
            _ => {}
        }
    }
}
```

```go
OnUI: func(e ui.Event) {
	if r, ok := e.(ui.RowActivated); ok && r.Panel == "bookmarks" {
		switch r.Action {
		case "copy", "":
			clipboard.WriteText(urlOf(r.Row))
		case "delete":
			remove(r.Row)
			show()
		}
	}
},
```

## Behaviour driven by settings

```toml
[[settings]]
key = "threshold"
type = "integer"
default = "3"
min = 1
max = 100
title = "Warn after this many failures"

[[settings]]
key = "label"
type = "string"
default = "\"Failed\""
title = "Status label"
```

Read them when needed (they are cheap) and again when they change: subscribe to the `settings`
event kind (no capability needed) and re-read on `settings-changed`.

```rust
let s = settings::get_all()?;
let threshold = s.integer("threshold").unwrap_or(3);
let label = s.string("label").unwrap_or_else(|| "Failed".into());
events::subscribe(Kinds::SETTINGS)?;            // replaces the whole subscription:
                                                // combine kinds with `|`
// on_events: Event::SettingsChanged => re-read
```

```go
s, err := settings.GetAll()
threshold := s.Int("threshold", 3)
label := s.String("label", "Failed")
events.Subscribe(events.Settings, nil)
// OnEvents: case events.SettingsChanged: re-read
```

Values come as TOML text of the declared type; the typed getters parse them and return the default
you pass (Go) or `None` (Rust) when a value is missing or malformed.

## Reading command events

Needs shell integration (OSC 133) in the user's shell, which the terminal sets up for common shells.

```toml
priority = "idle"
activation = ["onStartupFinished"]
capabilities = ["terminal.commands", "ui.status"]
```

```rust
fn activate(_: Activation) -> Result<(), String> {
    events::subscribe(Kinds::COMMANDS).map_err(|e| e.to_string())
}
fn on_events(batch: Vec<Event>) {
    for e in batch {
        match e {
            Event::CommandFinished(c) if c.failed() => { /* c.exit_code, c.command_line, c.cwd, c.pane */ }
            Event::Lost(l) => { /* l.count events were dropped: say so, do not guess */ }
            _ => {}
        }
    }
}
```

```go
Activate: func(plugin.Activation) error { return events.Subscribe(events.Commands, nil) },
OnEvents: func(batch []events.Event) {
	for _, e := range batch {
		switch e := e.(type) {
		case events.CommandFinished:
			if e.Command.ExitCode != nil && *e.Command.ExitCode != 0 { /* failed */ }
		case events.Lost:
			// e.Count events were dropped
		}
	}
},
```

`subscribe` replaces the whole subscription each time: pass every kind you want in one call. A kind
whose capability is missing fails the whole call with `denied`. `terminal.commands` is a high-risk
capability that untrusted plugins get only with its own checkbox: handle `denied` (for example show
"no access" in the status item). The command line is untrusted text, at most 4 KiB.

Event kinds and their capabilities: `panes` (opened, closed), `pane-state` (focus, title, working
directory) and `bell` need `terminal.info`; `commands` needs `terminal.commands`; `output` (completed
lines) needs `scrollback.read`; `recording` needs `terminal.record`; `settings` and `appearance` need
none. Pane ids in events match those of `terminal.list-panes`.

## Opening an SSH-like profile

Contribute profiles and open panes running a program directly, never through a shell.

```toml
capabilities = ["profiles", "pane.open:ssh"]

[[actions]]
name = "connect"
title = "Hosts: Connect"
argument = "required"
palette = false
```

```rust
fn activate(_: Activation) -> Result<(), String> {
    let hosts = ["web1", "db1"];
    let list: Vec<_> = hosts.iter().map(|h| profiles::profile(*h, ["ssh", "--", h])).collect();
    profiles::set(&list).map_err(|e| e.to_string())?;
    let entries: Vec<_> = hosts
        .iter()
        .map(|h| palette::entry("connect", Some(h), &format!("Connect to {h}")))
        .collect();
    palette::set(&entries).map_err(|e| e.to_string())
}

fn run_action(id: String, arg: Option<String>, _: ActionContext) -> Result<(), String> {
    let host = arg.ok_or("no host")?;
    // Validate untrusted input before it reaches argv: `--` ends ssh's options.
    if host.starts_with('-') || host.chars().any(char::is_whitespace) {
        return Err("bad host".into());
    }
    terminal::Open::argv(["ssh", "--", &host])
        .placement(terminal::Placement::NewTab)
        .open()
        .map(|_| ())
        .map_err(|e| e.to_string())
}
```

The profiles appear as `<plugin name>: web1` in the new-tab menu and are addressed
`dev.example.hosts/web1`. `terminal.open` returns the new pane's id once the window opened it.

## Opening a window where you want it

API 1.2. Ask what the desktop can do, open a window, and read what it really got. The answer
names only the parts that were confirmed, so a plugin never has to guess.

```toml
capabilities = ["windows.read", "windows.manage"]

[[actions]]
name = "logs"
title = "Logs: Open on workspace 3"
```

```rust
fn run_action(_: String, _: Option<String>, _: ActionContext) -> Result<(), String> {
    let can = windows::can_place().map_err(|e| e.to_string())?;
    let want = windows::Placement {
        // Only ask for what this desktop can give a new window.
        workspace: windows::has(can.set_before_show, windows::Parts::WORKSPACE)
            .then(|| "3".to_owned()),
        monitor: None,
        state: None,
        columns: Some(120),
        rows: Some(40),
        floating: None,
        position: None,
    };
    let opened = windows::open_profile(None, Some(want)).map_err(|e| e.to_string())?;
    if !windows::has(opened.placed, windows::Parts::WORKSPACE) {
        log::info("the window stayed on the current workspace");
    }
    Ok(())
}
```

`can-place` also carries one sentence for the user about what is missing on this desktop. On Linux
a window that is already on screen can be made maximized, full screen or normal with
`windows::place`; the other parts are given when a window opens. On macOS `windows::place` can also
give a window on screen a new size, screen and position; a position there is the window's lower left
corner in points, counted from the lower left corner of the main screen, a screen is named
`display-` and its number, and no window is ever put on a workspace (a Space). `can-place` tells
which parts each system allows, so a plugin that asks only for those never has to know which system
it runs on. No call closes or hides a window or gives it the focus.

Saved layouts are reached by name only: `windows::layouts()` lists them with their counts,
`windows::apply_layout("work")` opens one (the user is asked first when it starts programs), and
`windows::save_layout("work", false)` writes the open windows as a layout that starts no program.
Window events arrive in `on_window_event` with `windows.read`. Every call has its own rate limit and
answers `limited` over it; the limits are in the [API reference](api/windows.md).
