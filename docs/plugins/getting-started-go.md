# Getting started in Go

Go plugins are built with the standard Go toolchain and
[componentize-go](https://github.com/bytecodealliance/componentize-go), which turns a Go
`wasip1` program into a WebAssembly component. TinyGo is not supported.

## 1. Toolchain

- Go 1.27.1 or newer.
- componentize-go **0.5.3** (the version the SDK's bindings were generated with). Download the
  archive for your platform from the project's GitHub release page
  (`componentize-go-linux-amd64.tar.gz` and so on), check it against the release's
  `checksums.txt` (`sha256sum`), unpack the single `componentize-go` binary and put it on your
  `PATH`. `componentize-go --version` prints `componentize-go 0.5.3`. It needs no network when
  building plugins for this API (it downloads a patched Go only for async WIT worlds, which this API
  does not use).
- A checkout of the repository: the Go SDK is the Go module `github.com/ZerkerEOD/crabitty/sdk/go`
  in `sdk/go` (Apache-2.0). It is not published yet; plugins use a `replace` directive to the
  checkout.
- The plugin tool for checking and packaging, as in [Getting started in Rust](getting-started-rust.md#1-toolchain).

## 2. Start from the template

Copy `sdk/go/templates/component`:

```text
my-plugin/
  go.mod        requires the SDK; replace points at the checkout
  main.go       registers the handlers
  plugin.toml   the manifest
  build.sh      componentize-go build -o plugin.wasm
```

`go.mod`:

```go
module example.com/my-plugin

go 1.27.1

require github.com/ZerkerEOD/crabitty/sdk/go v0.0.0

replace github.com/ZerkerEOD/crabitty/sdk/go => /path/to/checkout/sdk/go
```

Run `go mod tidy` once (it adds `go.bytecodealliance.org/pkg`, the runtime support of the
generated bindings, Apache-2.0).

`main.go`:

```go
package main

import (
	"github.com/ZerkerEOD/crabitty/sdk/go/host/log"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/ui"
	"github.com/ZerkerEOD/crabitty/sdk/go/plugin"
)

func init() {
	plugin.Register(plugin.Handlers{
		Activate: func(info plugin.Activation) error {
			log.Info("activated by " + info.Reason)
			return nil
		},
		Actions: map[string]plugin.ActionFunc{
			"greet": func(arg *string, _ plugin.ActionContext) error {
				who := "world"
				if arg != nil {
					who = *arg
				}
				return ui.Notify("Hello", "Hello, "+who+"!", ui.NormalUrgency)
			},
		},
	})
}

// main is never called for a plugin; Go requires it.
func main() {}
```

The manifest is the same as for Rust ([the manifest](manifest.md)); the template's `[entry]
component` is `plugin.wasm`.

### `plugin.Handlers`

| Field | Called when | Default |
|---|---|---|
| `Activate func(plugin.Activation) error` | first, once per instance (`info.Reason`, `info.Granted`, `info.Has("ui.notify")`, `info.RestoredState`) | nothing |
| `Deactivate func()` | before the instance is dropped (not guaranteed) | nothing |
| `Actions map[string]plugin.ActionFunc` | the action with that `name` ran; `arg` is nil without an argument; `ctx.Window`, `ctx.Pane` say where (nil when unknown) | - |
| `RunAction func(name string, arg *string, ctx plugin.ActionContext) error` | an action not in `Actions` ran | an error |
| `OnEvents func([]events.Event)` | subscribed events arrive (switch on the concrete type: `events.CommandFinished`, `events.CwdChanged`, ...) | nothing |
| `OnTimer func(id uint64)` | a timer fired | nothing |
| `OnUI func(ui.Event)` | a prompt was answered or a panel used (`ui.Confirmed`, `ui.TextEntered`, `ui.Picked`, `ui.Cancelled`, `ui.ButtonPressed`, `ui.RowActivated`, `ui.FormSubmitted`, `ui.PanelClosed`, `ui.FileChosen`) | nothing |
| `SaveState func() []byte` | developer mode, before a reload | nothing kept |
| `OnURI func(uri string) error` | a link with one of the manifest's `onUri:<scheme>` schemes was opened (untrusted text) | the link is refused with an error |

A returned `error` from `Activate` or an action is shown to the user as a banner naming the plugin.
Call `plugin.Register` once, from `init`.

### Host functions

One package per WIT interface under `github.com/ZerkerEOD/crabitty/sdk/go/host/`: `ui`, `terminal`,
`events`, `storage`, `settings`, `secrets`, `net`, `clipboard`, `timers`, `log`, `files`, `palette`,
`profiles`, and `types` for the shared types. Each function's documentation names the capability it
needs. Failures are `*types.Error` values (`Kind` is `types.Denied`, `types.Invalid`, `types.Gone`,
...; `Error()` gives `denied: ui.notify`, `gone`, ...); test with `types.IsDenied(err)` or
`types.KindOf(err)`. Optional values are pointers (`*string`, `*uint64`), nil when absent. The
`host/log` and `host/net` packages share names with the standard library; alias them if you import
both (`hlog "github.com/ZerkerEOD/crabitty/sdk/go/host/log"`).

UI elements are struct values with a method:

```go
ui.SetStatus("hosts", nil, ui.Status{Text: "3 hosts", Action: "hosts", Tone: ui.Accent})
ui.ListPanel{
	ID: "hosts", Title: "Hosts",
	Rows:       []ui.Row{{ID: "web1", Title: "web1", Detail: "10.0.0.1", Group: "prod"}},
	RowActions: []ui.Button{{ID: "connect", Label: "Connect"}},
}.Show()
```

### Go inside a plugin

- Package-level variables keep state between calls; the instance can be unloaded when idle, so
  anything that must survive goes to `host/storage`.
- Goroutines run only while a call is running: they are frozen between calls. Do not start
  background goroutines, do not `time.Sleep` to wait; use `host/timers` and the `OnTimer` handler.
- `init` functions run when the component is instantiated, before `Activate`.
- The standard library is there, but there are no files, sockets, environment or arguments: use
  `host/storage`, `host/net` and `host/settings`.
- Components are large (about 2.6 MB for the template; a Rust plugin is about 0.07 MB) and take a
  few milliseconds to activate (about 6 ms against 0.5 ms for Rust, measured on wasmtime 48). Fine
  for on-demand plugins; prefer Rust for plugins that start with every session.

## 3. Build

```sh
componentize-go build -o plugin.wasm
```

in the plugin's directory. componentize-go finds the WIT world through the SDK module's
`componentize-go.toml`, so no WIT path is needed. `wasm-tools component wit plugin.wasm` shows the
imports: the interfaces you use plus WASI 0.2 basics, which the host provides with nothing granted.

## 4. Check, try, install

As for Rust: a package directory with `plugin.toml` and `plugin.wasm` only,
`crabitty-plugin check pkg`, then `crabitty +plugin dev pkg` (with `plugins.developer_mode = true`)
or `crabitty-plugin pack pkg my.crabitty-plugin` and `crabitty +plugin install my.crabitty-plugin`.

## 5. Test

Keep logic that does not call the host in its own package and test it with `go test` (a package
that calls host functions does not link outside WebAssembly). Test the whole component against the
real host with the test kit, from a small Rust test ([testing](testing.md#go-plugins)).

## Notices you owe

A Go component contains the Go runtime and standard library (BSD-3-Clause, "Copyright 2009 The Go
Authors") and the bindings runtime `go.bytecodealliance.org/pkg` (Apache-2.0 with LLVM exception).
Ship their licence texts with your plugin (for example in a `NOTICE` file in the package).
