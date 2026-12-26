# Go plugin SDK

Module `github.com/ZerkerEOD/crabitty/sdk/go`, Apache-2.0 (`LICENSE`). Two tiers in one module:

| Package | Tier | What |
|---|---|---|
| `plugin` | component | `plugin.Register(plugin.Handlers{...})`: the exports |
| `host/...` | component | one package per host interface: `ui`, `terminal`, `events`, `storage`, `settings`, `secrets`, `net`, `clipboard`, `timers`, `log`, `files`, `palette`, `profiles`, `types`; API 1.1 (remote sessions): `bus`, `hooks`, `channels`, `sessions`, `terminal2`, `notify` |
| `service` | service | the service-plugin wire protocol (`crates/plugin-rpc/WIRE.md`): `service.Run(service.Handlers{...})`, brokered `FS` and `Process`; API 1.1: `Net().Connect` (brokered TCP), the bus, hooks, channels, sessions and `terminal2` calls, and handlers for the 1.1 exports; API 1.4: `PanePlace`; API 1.7: `SetStatusIcon` (an icon and a short text for a status item); API 1.8: `PaneState` (the repository a pane's folder is in), `OpenOwnProgram`, `SetStatusIcon3` (with the icon `branch`) |

Components are built for the WIT world `plugin-ext` (the 1.0 world `plugin` plus the API 1.1
interfaces). Every 1.1 export has a default, and a plugin imports only the interfaces it calls, so a
plugin that uses no 1.1 interface also runs on hosts that serve only `plugin`.

The API 1.2 interfaces (`windows`, `windows-guest`, `sessions2`) and the later ones up to API 1.8
(`ui2` and `ui3`, the icon of a status item) are not in the component bindings yet: `wit/` carries them, the
bindings and the `host` packages do not (regenerating them needs `generate.sh` with
componentize-go). A Go plugin runs unchanged on a host that serves a newer API.

Templates: `templates/component`, `templates/service`. Examples: `examples/conformance` (the Go half
of the WIT conformance plugins), `examples/testservice` (the service the host's tests start in the
sandbox).

## Toolchain (component plugins)

- Go 1.27.1 or newer.
- [componentize-go](https://github.com/bytecodealliance/componentize-go) **0.5.3**, from its
  GitHub release page (check the archive against the release's `checksums.txt`). It builds a
  standard-Go `wasip1` program and turns it into a WASI 0.2 component for the `plugin-ext` world, which
  it finds through this module's `componentize-go.toml`.
- Build a plugin: `componentize-go build -o plugin.wasm` in its directory.

TinyGo is not supported. Service plugins need only Go.

## Generated code

`wit/` is a copy of `crates/plugin-api/wit` (a Go module cannot reach outside its directory once it
is fetched through the module proxy) and `internal/bindings/` is generated from it by componentize-go
(except the hand-written export dispatchers in `internal/bindings/exports/export_crabitty_plugin_*`:
`guest`, `links` and the API 1.1 `events2_guest`, `hooks_guest`, `channels_guest`, `notify_channel`,
`terminal2_guest`, which `generate.sh` keeps).
After any change to the WIT run, from this directory:

```sh
./generate.sh
```

A test in `crates/plugin-api/tests/wit_stability.rs` fails when `wit/` differs from the source.

Inside this module (the conformance example), componentize-go resolves `componentize-go.toml`'s
relative WIT path against the working directory, so builds here name the world explicitly:
`componentize-go --ignore-toml-files -d ../../wit -w plugin-ext build -o x.wasm` (with `-w plugin`
the component lacks the 1.1 exports but is otherwise the same). Plugins in their own
modules need no flags.

## Dependencies and notices

- `go.bytecodealliance.org/pkg` v0.4.1 (Apache-2.0 WITH LLVM-exception): runtime support of the
  generated bindings (component plugins only; the `service` package uses the standard library only).
- A Go component contains the Go runtime and standard library: BSD-3-Clause, "Copyright 2009 The Go
  Authors". Plugin authors ship that notice and the Apache-2.0 notices of this SDK and of
  `go.bytecodealliance.org/pkg` with their plugin.

Author documentation: `docs/plugins/getting-started-go.md`, `docs/plugins/service-plugins.md`.
