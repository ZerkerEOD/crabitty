# Testing

Two levels:

1. **Logic** without the host: ordinary unit tests (`cargo test`, `go test`) of code that does not
   call host functions.
2. **The whole plugin**: the built component, run from `cargo test` by the **test kit**
   (`crates/plugin-testkit` in the checkout, crate `crabitty-plugin-testkit`). The test kit runs
   the real plugin host (the same activation, capability checks, limits, storage and event queues
   as the terminal) with fakes around it: scriptable panes, a UI that records what the plugin asks
   for and lets the test answer, an in-memory keychain, a fixed clipboard, scripted network
   responses, fixed settings. Nothing touches your real terminal, files or network.

## Rust plugins

`Cargo.toml` of the plugin:

```toml
[dev-dependencies]
crabitty-plugin-testkit = { path = "/path/to/checkout/crates/plugin-testkit" }
```

(The test kit is a native crate with the WebAssembly runtime and a compiler inside; the first
`cargo test` builds it: measured on a 16-thread machine, about 80 s and 1.8 GB in the plugin's
`target/` for a debug build; the first test run then takes 10 to 20 s while the component is
compiled for the runtime, later runs about 2 s. Building offline (`CARGO_NET_OFFLINE=true`) works
when Cargo's cache already holds the test kit's dependencies, for example after one online
`cargo fetch`; copy the template's `Cargo.lock` to start from the versions it was tested with.
The dev-dependency also widens dependency resolution for the WebAssembly build, which is
harmless.)

`tests/plugin.rs`:

```rust
use crabitty_plugin_testkit::author::prelude::*;

fn kit() -> Testkit {
    // Builds the component (cargo build --release --target wasm32-wasip2,
    // into target/plugin-test) and returns its path.
    let wasm = build_rust_component(env!("CARGO_MANIFEST_DIR")).unwrap();
    Testkit::load(wasm)
        .manifest_file(concat!(env!("CARGO_MANIFEST_DIR"), "/plugin.toml"))
        .grant_all() // consent to every declared capability, as at install
        .start()
        .unwrap()
}

#[test]
fn greet_sends_a_notification() {
    let mut kit = kit();
    kit.run_action("greet", Some("tests")); // runs and waits until the plugin is idle
    assert!(kit.requests().iter().any(|r| matches!(
        r,
        PluginRequest::Notify { title, body, .. } if title == "Hello" && body == "Hello, tests!"
    )));
}

#[test]
fn without_consent_it_is_denied() {
    let wasm = build_rust_component(env!("CARGO_MANIFEST_DIR")).unwrap();
    let mut kit = Testkit::load(wasm)
        .manifest_file(concat!(env!("CARGO_MANIFEST_DIR"), "/plugin.toml"))
        .start()
        .unwrap();
    kit.run_action("greet", None);
    // The action's error reaches the user as a banner saying the action did
    // not run and why (a `Refused` request).
    assert!(kit.requests().iter().any(|r| matches!(
        r,
        PluginRequest::Refused { message, .. } if message.contains("denied: ui.notify")
    )));
}
```

Run with `cargo test` (on your machine's target, not `--target wasm32-wasip2`). The component is
copied into the fake install under the name in `[entry]`, so the file name of the build does not
matter.

### Builder (`Testkit::load(path)`)

| Method | Does |
|---|---|
| `.manifest_file(path)` / `.manifest(text)` | the manifest (default: `plugin.toml` next to the component) |
| `.grant(cap)` / `.grant_all()` | the user's consent to one or every declared capability; nothing is granted otherwise (the trust table still applies: "never" stays never) |
| `.trust(TrustLevel::Bundled)` | trust level (default `Unsigned`) |
| `.pane(snapshot, &[rows])` | a fake pane: `FakePanes::pane(id, title)` gives a `PaneSnapshot` (window 1, tab 1, cwd `/home/user`, foreground `bash`, 24x80, focused when `id == 1`); its public fields are `pane: PaneId`, `tab: TabId`, `window: WindowId`, `title: String`, `cwd: Option<String>`, `foreground: Option<String>`, `profile: Option<String>`, `rows: u16`, `cols: u16`, `focused: bool`, `integrated: bool`; change them before passing it if needed; `rows` are its text, last row at the bottom. Without any `.pane(...)` there are no panes |
| `.clipboard(text)` | what the clipboard holds |
| `.setting(key, toml)` | the user's value of a setting, as TOML text (`"5"`, `"\"x\""`) |
| `.respond(url, status, body, &[headers])` | a scripted HTTPS response; `url` as the host writes it: `https://host:443/path` |
| `.resolve(host, ip)` | name resolution for `net` (default: a public address) |
| `.config(\|c\| ...)` | the `[plugins]` settings (`developer_mode`, `memory_limit_mb`, `call_timeout_ms`, ...) |
| `.start()` | installs into fresh temporary directories and starts the host |

An `onStartupFinished` plugin is activated right after `start()` (the fake UI is idle at once);
others when an action runs.

### `Testkit`

| Method | Does |
|---|---|
| `run_action(name, arg)` | runs an action (by its name) and waits until no call is running |
| `run_action_in(name, arg, Invocation { window, pane })` | with a context |
| `start_action(name, arg, Invocation::default())` | without waiting (for actions that wait for an answer, such as `terminal.open`) |
| `requests()` / `take_requests()` | what the plugin asked the terminal to do, as `PluginRequest` values: `Notify { plugin, title, body, urgency }`, `ShowPanel(PanelModel)`, `ClosePanel { plugin, panel }`, `Confirm { plugin, prompt, window, request }`, `TextPrompt { plugin, prompt, window, label, initial, secret }`, `Pick { plugin, prompt, window, items }`, `ClosePrompt { plugin, prompt }`, `ChooseFile { plugin, prompt, save, title, suggested }`, `OpenPane { plugin, token, profile, argv, cwd, window, placement }`, `Focus(PaneId)`, `SendText { pane, text, paste }`, `SetClipboard(String)`, `Problem { plugin, message }` (a banner: the plugin stopped or could not start), `Refused { plugin, message }` (a banner: an action did not run, with the plugin's reason; the plugin keeps running), `ContributionsChanged` |
| `wait_request(what, \|r\| ...)` | waits for a request the closure picks (and returns what it returns) |
| `contributions()` | what the terminal shows, as a shared snapshot (`Arc<Contributions>`: bind it, then iterate by reference): `palette` entries, `status` segments (`StatusSegment { plugin, item, window, text, tooltip, action, tone, right, priority }`; `text` and `item` are `String`s, `action` is an `Option<ActionRef>` holding the full action id `<plugin id>.<name>`, compare with `a.to_string()`), `profiles`, `settings`, `plugins` |
| `ui_event(UiEvent::...)` | the user answers: `Confirmed(id, yes)`, `Text(id, s)`, `Picked(id, item)`, `Cancelled(id)`, `Button { panel, button }`, `Row { panel, row, action }`, `Submitted { panel, button, values }`, `PanelClosed(panel)`, `FileChosen(id, path)` |
| `core_event(CoreEvent::...)` | something happens in the terminal: `PaneOpened { window, tab, pane }`, `PaneClosed(id)`, `PaneFocused(id)`, `TitleChanged(id, s)`, `CwdChanged(id, s)`, `Bell(id)`, `ConfigReloaded` (settings changed), `Appearance(dark)`. This only delivers the event: the panes the plugin reads with `terminal.*` change only when the test edits `fake.panes.panes` too (do both, the edit first) |
| `fake.panes.output(pane, &[lines])` | completed output lines of a pane (delivered when the plugin subscribed to `output`) |
| `fake.commands.push(CommandRecord { .. })` | a finished command (delivered when subscribed to `commands`) |
| `fake.panes.panes.lock().unwrap()` | the pane list the plugin sees through `terminal.*` (edit it to change titles, directories, focus) |
| `fake.secrets`, `fake.net.requests` | the keychain contents, the network requests made |
| `wait_for(what, \|kit\| condition)` | waits (20 s at most) for something asynchronous: a timer, an event delivery (`run_action`, `wait_for` and the other waiting methods take `&mut self`: `let mut kit`) |
| `log()` | the plugin's log lines (`"[info] ..."`, `"[host] ..."`) |
| `state()` | `PluginState::{Idle, Active, ...}` |
| `capability_uses()` | `(capability, target)` pairs the host logged |
| `set_enabled(false/true)` | live disable and enable |

Everything is re-exported by `crabitty_plugin_testkit::author::prelude::*` (`PaneId(n)`,
`WindowId(n)` and friends wrap the numbers the plugin sees).

Pane ids: the ids the plugin sees are the numbers given to `FakePanes::pane(id, ...)` and
`PaneId(id)`.

Example: a status item that follows events.

```rust
let mut kit = kit();
kit.core_event(CoreEvent::Bell(PaneId(1)));
kit.wait_for("the status text", |k| {
    k.contributions().status.iter().any(|s| s.item == "bells" && s.text == "1 bell")
});
```

## Go plugins

Logic: keep it in packages that do not import `host/...` or `plugin` and use `go test`.

The whole component: the test kit is a Rust crate, so add a small Rust test project next to the Go
plugin (it needs Rust as above, plus Go and componentize-go on `PATH`):

```text
my-plugin/
  go.mod  main.go  plugin.toml
  kit-test/Cargo.toml          [package] ..., [dev-dependencies] crabitty-plugin-testkit = { path = ".../crates/plugin-testkit" }, [workspace]
  kit-test/src/lib.rs          (empty)
  kit-test/tests/plugin.rs
```

```rust
use crabitty_plugin_testkit::author::prelude::*;

#[test]
fn greet() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
    let wasm = build_go_component(dir).unwrap(); // componentize-go build -o plugin-test.wasm
    let mut kit = Testkit::load(wasm)
        .manifest_file(format!("{dir}/plugin.toml"))
        .grant_all()
        .start()
        .unwrap();
    kit.run_action("greet", Some("go"));
    assert!(kit.requests().iter().any(|r| matches!(r, PluginRequest::Notify { .. })));
}
```

The first activation of a Go component compiles it (about 1.5 s optimised, 20 s in a debug build
of the test kit); `cargo test --release` keeps test runs short.

`build_go_component` and `build_rust_component` build each project once per test process, one
build at a time, so calling them from every `#[test]` (which `cargo test` runs in parallel) is
fine. A minimal `kit-test/Cargo.toml`:

```toml
[package]
name = "my-plugin-kit-test"
version = "0.0.0"
edition = "2024"
publish = false

[dev-dependencies]
crabitty-plugin-testkit = { path = "/path/to/checkout/crates/plugin-testkit" }

[workspace]
```

## By hand

`crabitty +plugin dev DIR` with `plugins.developer_mode = true` loads the plugin into a running
terminal and reloads it when the directory changes (`save-state` hands state to the next instance).
The plugin's log is in its card in Settings → Plugins (open "Log").
