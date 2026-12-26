# Rust plugin SDK (`crabitty-plugin-sdk`)

Component plugins in Rust: `wit-bindgen` 0.63 bindings generated at build time from
`crates/plugin-api/wit` (no copy of the WIT; a change there is picked up by the next build), a
`Plugin` trait with a default for every export, `export!`, one module per host interface with the
SDK's `Error` type and builders for UI elements.

The bindings are for the WIT world `plugin-ext8`: the 1.0 world `plugin`, the API 1.1 interfaces
of remote sessions (modules `bus`, `hooks`, `channels`, `notify`, `sessions`, `terminal2`; `Plugin`
methods `on_bus_events`, `on_hook`, `on_channel`, `validate_channel`, `deliver`,
`on_terminal_events` with defaults), the API 1.2 interfaces of windows (module `windows`,
`sessions::create`; `Plugin` method `on_window_event` with a default) and the API 1.3 interfaces
of views, capture of command output and channels to a host (`host::views`, `host::capture`,
`host::channels3`; types in `view_answers` and `captured`; `Plugin` methods `search`, `timeline`,
`details`, `on_view_action`, `on_view_closed`, `on_capture_events` with defaults) and the API 1.4
interface that says where a pane runs (`sessions::place`: here, or the ids of its session and pane
in the session daemon that runs it), the API 1.6 interfaces (`host::shares`, `host::channels4`,
`host::terminal3`, `host::profiles2`; `Plugin` methods `on_pane_via`, `on_ssh_marks_failed`,
`selected_at_first` with defaults) and the API 1.7 interface that names an icon and a short text
for a status item (`ui::set_status_icon`, `ui::StatusIcon`; a component that calls it loads only
on a terminal that serves API 1.7) and that of API 1.8, the same with the icon `branch`
(`ui::set_status_icon3`, `ui::StatusIcon3`; only on a terminal that serves API 1.8). In the terminal
window, `channels3.open-host` opens a channel to the local session daemon or to a host by its ssh
alias (only for plugins that come with the terminal; its session daemon may be started for it and
ends again by its own idle rule), and
`channels3.close-detail` says why one closed; the session daemon answers them "unsupported". The
other 1.3 calls answer "unsupported" on hosts that do not have them yet. A component imports only what it calls and the 1.1,
1.2 and 1.3 exports carry their own types, so a plugin that uses no newer interface also runs on
hosts that serve only `plugin` (checked by `crates/plugin-api/tests/component_compat.rs`).

- Install the target: `rustup target add wasm32-wasip2`.
- Start from `template/` (manifest plus 25 lines). `just plugin-template` builds and checks it.
- Build: `cargo build --release --target wasm32-wasip2`.
- Try: `crabitty +plugin dev DIR` (with `plugins.developer_mode = true`).
- Test with the test kit (`crates/plugin-testkit`, `docs/plugins/testing.md`).
- Package and sign: `crabitty-plugin pack DIR OUT`, `crabitty-plugin sign OUT --key KEY`.

| Directory | What |
|---|---|
| `src/` | the SDK |
| `template/` | hello-world plugin (one action, one notification) |
| `examples/notes/` | storage, status item, list and form panels, clipboard, timers, settings, palette entries |
| `examples/windows/` | API 1.2: the number of open windows in a status item, window events, opening a window and reading what it got |
| `conformance/` | the Rust half of the WIT conformance plugins (`crates/plugin-testkit/fixtures/build-sdk.sh` rebuilds it) |

Author documentation: `docs/plugins/getting-started-rust.md` and the rest of `docs/plugins/`.
