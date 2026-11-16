# Go plugin SDK

Module `github.com/ZerkerEOD/hermitty/sdk/go`, Apache-2.0 (`LICENSE`). Two tiers in one module:

| Package | Tier | What |
|---|---|---|
| `plugin` | component | `plugin.Register(plugin.Handlers{...})`: the exports |
| `host/...` | component | one package per host interface: `ui`, `terminal`, `events`, `storage`, `settings`, `secrets`, `net`, `clipboard`, `timers`, `log`, `files`, `palette`, `profiles`, `types` |
| `service` | service | the service-plugin wire protocol (`crates/plugin-rpc/WIRE.md`): `service.Run(service.Handlers{...})`, brokered `FS` and `Process` |

Templates: `templates/component`, `templates/service`. Examples: `examples/conformance` (the Go half
of the WIT conformance plugins), `examples/testservice` (the service the host's tests start in the
sandbox).

## Toolchain (component plugins)

- Go 1.27.1 or newer.
- [componentize-go](https://github.com/bytecodealliance/componentize-go) **0.5.3**, from its
  GitHub release page (check the archive against the release's `checksums.txt`). It builds a
  standard-Go `wasip1` program and turns it into a WASI 0.2 component for the `plugin` world, which
  it finds through this module's `componentize-go.toml`.
- Build a plugin: `componentize-go build -o plugin.wasm` in its directory.

TinyGo is not supported. Service plugins need only Go.

## Generated code

`wit/` is a copy of `crates/plugin-api/wit` (a Go module cannot reach outside its directory once it
is fetched through the module proxy) and `internal/bindings/` is generated from it by componentize-go
(except the hand-written guest dispatcher in `internal/bindings/exports/export_hermitty_plugin_guest`).
After any change to the WIT run, from this directory:

```sh
./generate.sh
```

A test in `crates/plugin-api/tests/wit_stability.rs` fails when `wit/` differs from the source.

Inside this module (the conformance example), componentize-go resolves `componentize-go.toml`'s
relative WIT path against the working directory, so builds here name the world explicitly:
`componentize-go --ignore-toml-files -d ../../wit -w plugin build -o x.wasm`. Plugins in their own
modules need no flags.

## Dependencies and notices

- `go.bytecodealliance.org/pkg` v0.4.1 (Apache-2.0 WITH LLVM-exception): runtime support of the
  generated bindings (component plugins only; the `service` package uses the standard library only).
- A Go component contains the Go runtime and standard library: BSD-3-Clause, "Copyright 2009 The Go
  Authors". Plugin authors ship that notice and the Apache-2.0 notices of this SDK and of
  `go.bytecodealliance.org/pkg` with their plugin.

Author documentation: `docs/plugins/getting-started-go.md`, `docs/plugins/service-plugins.md`.
