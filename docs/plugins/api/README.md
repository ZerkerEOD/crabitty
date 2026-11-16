# API reference

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

The plugin API is the WIT package `hermitty:plugin@1.0.0-draft.1`. One page per interface; every
function names the capability it needs in a `Capability:` line ("none": every plugin may call
it). A call without its capability returns `error::denied`. Version `1.0.0-draft.1` is a
pre-release: nothing is promised until 1.0.0 is frozen.

## World `plugin`

A component-tier plugin: a WebAssembly component run in the host process
(spec 4). It may also import WASI 0.2 interfaces; the host supplies them
with nothing granted (no preopened directories, no environment, no
sockets; clocks and random only; stdout and stderr go to the plugin log).

- Imports (the host provides): [`types`](types.md), [`log`](log.md), [`terminal`](terminal.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md)
- Exports (the plugin provides): [`guest`](guest.md), [`links`](links.md)

## World `service`

A service-tier plugin: a native process in an OS sandbox, speaking these
interfaces over the RPC channel of ADR 0114 (spec 8). It sees everything a
component sees plus brokered files and processes.

- Imports (the host provides): [`types`](types.md), [`fs`](fs.md), [`process`](process.md), [`log`](log.md), [`terminal`](terminal.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md)
- Exports (the plugin provides): [`guest`](guest.md), [`links`](links.md)

## Interfaces

| Interface | Summary |
|---|---|
| [`types`](types.md) | Shared types. |
| [`fs`](fs.md) | Brokered filesystem access for service-tier plugins (ADR 0114, spec 8.3). The host checks the path against the manifest's `fs.read:` / `fs.write:` globs and opens the file itself; the plugin receives an open descriptor (passed out of band over the RPC channel). |
| [`process`](process.md) | Brokered process spawning for service-tier plugins (ADR 0114: the host spawns, never the plugin). |
| [`storage`](storage.md) | Per-plugin storage under the plugin's own data directory (spec 6.7). |
| [`files`](files.md) | Files the user chose in a file dialog (`ui.choose-file`). |
| [`secrets`](secrets.md) | Secrets in the OS keychain (Secret Service on Linux, Credential Manager on Windows), scoped to this plugin: names are stored under the plugin's id and one plugin can never read another's (spec 6.8). |
| [`net`](net.md) | Host-mediated HTTPS (spec 6.9). |
| [`clipboard`](clipboard.md) | The clipboard (spec 6.8). |
| [`timers`](timers.md) | Host-driven timers: plugins never need threads of their own (ADR 0103). |
| [`settings`](settings.md) | This plugin's settings (declared in the manifest's `[settings]`; stored in the user's config file under `[plugin."<id>"]`; edited on the settings screen). |
| [`terminal`](terminal.md) | Panes, tabs and windows: what is open, reading and writing a pane, opening new tabs and splits (spec 6.4). |
| [`events`](events.md) | Events from the terminal (spec 6.5). |
| [`profiles`](profiles.md) | Profiles this plugin contributes (the SSH manager's hosts). |
| [`log`](log.md) | The plugin's own log, shown in the plugin details page and written to the plugin's log file (capped, rotated). |
| [`ui`](ui.md) | What a plugin can show without native UI code (spec 6.6): notifications, status items, prompts, panels (text, list, form) and file dialogs. |
| [`palette`](palette.md) | Dynamic palette entries (for example one per SSH host). |
| [`guest`](guest.md) | What every plugin exports. |
| [`links`](links.md) | Links with a scheme the plugin registered. |
