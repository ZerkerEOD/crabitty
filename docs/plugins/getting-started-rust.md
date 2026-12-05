# Getting started in Rust

## 1. Toolchain

- Rust 1.99 or newer (`rustup`), with the WebAssembly target:
  `rustup target add wasm32-wasip2`.
- Optional: [`wasm-tools`](https://github.com/bytecodealliance/wasm-tools) to inspect components
  (`cargo install wasm-tools`).
- A checkout of the repository. The SDK (`sdk/rust`, crate `crabitty-plugin-sdk`) is not published
  on crates.io yet, so plugins depend on it by path. It generates its bindings from the plugin API's
  WIT files in the same checkout at build time, so keep the checkout whole.
- The plugin tool, for checking and packaging. An installed Crabitty runs it as `crab plugin
  <command>` ([crab](../user/crab.md)); where `crab` is not installed, `crabitty +plugin <command>`
  does the same. Inside the checkout, `cargo build --release -p crabitty-plugin-tool` gives
  `target/release/crabitty-plugin`, which takes the same commands. Below, `crab plugin` means any
  of these. Building it outside the checkout is not supported yet; if
  you cannot build it, the test kit (section on testing) parses your manifest with the same
  parser, but `check` also prints what each capability will ask the user, so run it before you
  package.

## 2. Start from the template

Copy `sdk/rust/template` somewhere and change the path to the SDK:

```text
my-plugin/
  Cargo.toml     a cdylib crate, its own [workspace], size-optimised release profile
  plugin.toml    the manifest
  src/lib.rs     the plugin
```

`Cargo.toml`:

```toml
[package]
name = "my-plugin"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]          # a component is a cdylib

[dependencies]
crabitty-plugin-sdk = { path = "/path/to/checkout/sdk/rust" }

[profile.release]
opt-level = "s"
lto = true
strip = true
codegen-units = 1

[workspace]                      # keeps it out of any enclosing workspace
```

`src/lib.rs`:

```rust
use crabitty_plugin_sdk::{ActionContext, Activation, Plugin, log, ui};

struct Hello;

impl Plugin for Hello {
    fn activate(info: Activation) -> Result<(), String> {
        log::info(&format!("activated by {}", info.reason));
        Ok(())
    }

    fn run_action(id: String, argument: Option<String>, _context: ActionContext)
        -> Result<(), String>
    {
        match id.as_str() {
            "greet" => {
                let who = argument.unwrap_or_else(|| "world".into());
                ui::notify("Hello", &format!("Hello, {who}!")).map_err(|e| e.to_string())
            }
            other => Err(format!("unknown action {other}")),
        }
    }
}

crabitty_plugin_sdk::export!(Hello);
```

`plugin.toml` (see [the manifest](manifest.md)):

```toml
manifest = 1
id = "dev.example.hello"
name = "Hello"
version = "0.1.0"
api = "1.0.0-draft.1"
kind = "component"
activation = ["onCommand:greet"]
capabilities = ["ui.notify"]

[entry]
component = "hello_plugin.wasm"

[[actions]]
name = "greet"
title = "Say Hello"
argument = "optional"
```

### The `Plugin` trait

Implement only what you need; every function has a default:

| Function | Called when | Default |
|---|---|---|
| `activate(info) -> Result<(), String>` | first, once per instance; `info.reason` is the activation event, `info.granted` the granted capabilities (`info.has("ui.notify")`), `info.restored_state` what `save_state` returned before a developer-mode reload | `Ok(())` |
| `deactivate()` | before the instance is dropped (not guaranteed after a crash) | nothing |
| `run_action(id, argument, context) -> Result<(), String>` | one of the manifest's actions ran; `id` is the action's `name` (not the full id); `context.window`/`context.pane` say where | an error |
| `on_events(batch: Vec<Event>)` | subscribed events arrive, oldest first | nothing |
| `on_timer(id: u64)` | a timer fired | nothing |
| `on_ui(event: UiEvent)` | a prompt was answered or a panel used | nothing |
| `save_state() -> Option<Vec<u8>>` | developer mode, before a reload | `None` |
| `on_uri(uri: String) -> Result<(), String>` | a link with one of the manifest's `onUri:<scheme>` schemes was opened (untrusted text) | an error ("this plugin does not open links") |

An `Err(String)` from `activate` or `run_action` is shown to the user as a banner naming the plugin.

### Host functions

One module per WIT interface, each function documented with the capability it needs:
`ui`, `terminal`, `events`, `storage`, `settings`, `secrets`, `net`, `clipboard`, `timers`,
`log`, `files`, `palette`, `profiles`. They return `crabitty_plugin_sdk::Result<T>`, whose error
`crabitty_plugin_sdk::Error` has one case per WIT error (`Denied(capability)`, `Invalid(why)`,
`Gone`, `Limited`, `Quota`, `Cancelled`, `Unsupported(why)`, `Other(msg)`) and displays as
`denied: ui.notify`, `gone`, ... . UI elements are builders:

```rust
use crabitty_plugin_sdk::ui::{self, Button, ListPanel, Row, Status, Tone};

Status::new("3 hosts").tooltip("Show hosts").action("hosts").tone(Tone::Accent).set("hosts")?;
ListPanel::new("hosts", "Hosts")
    .row(Row::new("web1", "web1").detail("10.0.0.1").group("prod"))
    .row_action(Button::new("connect", "Connect"))
    .show()?;
```

The generated host interfaces remain available as `crabitty_plugin_sdk::host::*` (their shared
types as `crabitty_plugin_sdk::types`); the rest of the generated bindings is private. The
[API reference](api/README.md) lists every function.

Plugins keep state in `thread_local!`/`static` cells or in [storage](api/storage.md): the instance
lives between calls, but can be unloaded when idle, so anything that must survive goes to storage.
Never start threads (they cannot run between calls) and never sleep in a call; use
[timers](api/timers.md).

## 3. Build

```sh
cargo build --release --target wasm32-wasip2
```

The component is `target/wasm32-wasip2/release/<crate name with _>.wasm` (for `my-plugin`:
`my_plugin.wasm`). The manifest's `[entry] component` names the file inside the package, so copy
(or name) it accordingly. `wasm-tools component wit <file>` shows what it imports: only the
interfaces you use, plus WASI 0.2 basics the Rust standard library pulls in, which the host provides
with nothing granted (no files, no environment, no network).

## 4. Check, try and install

Make a package directory with exactly the manifest and the component (packing refuses hidden files
and packs everything in the directory):

```sh
mkdir -p pkg
cp plugin.toml pkg/
cp target/wasm32-wasip2/release/my_plugin.wasm pkg/hello_plugin.wasm   # the [entry] name
crab plugin check pkg                # validates the manifest, shows what each capability will need
```

To try it in a running terminal: set `plugins.developer_mode = true` in the config file (`[plugins]`
table), then `crab plugin dev pkg`. The plugin loads unpacked (badge "dev", unsigned) and is
reloaded when the directory changes. Its actions appear in the palette under its name; its log is in
the plugin's card in Settings → Plugins (open "Log").

To install it like a user: `crab plugin pack pkg hello.crabitty-plugin`, then
`crab plugin install hello.crabitty-plugin` (see [packaging and signing](packaging-and-signing.md)).

## 5. Test

Pure logic: ordinary `#[test]`s run on your machine (`cargo test`); the SDK compiles there, but host
functions panic outside WebAssembly. The whole plugin: run the built component against the real
host with fake panes and a recording UI from `cargo test` ([testing](testing.md)).

## Next

- [Cookbook](cookbook.md) for common shapes.
- [Capabilities](capabilities.md): ask for as little as you can; every capability is shown to the
  user before install.
- The second example in `sdk/rust/examples/notes` uses storage, status, list and form panels, the
  clipboard, timers, settings and palette entries.
- The third example in `sdk/rust/examples/windows` counts the open windows, follows window events
  and opens a window where the desktop allows it.
