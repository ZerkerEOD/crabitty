# Writing plugins

Plugins add actions, status items, panels, prompts, settings, profiles and event handling to the
terminal without changing it. This directory is the author documentation; it is enough to write,
test, package and publish a plugin. (The product is called Crabitty below; the command-line tool is
`crabitty +plugin ...`, also available as the stand-alone `crabitty-plugin`.)

| Page | What it covers |
|---|---|
| [Getting started in Rust](getting-started-rust.md) | Toolchain, the template, build, check, try it, test |
| [Getting started in Go](getting-started-go.md) | Toolchain (Go + componentize-go), the template, build, check |
| [The manifest](manifest.md) | Every field of `plugin.toml` |
| [Capabilities](capabilities.md) | Each capability, what the user is asked, the trust table |
| [API reference](api/README.md) | Every host function and export, generated from the WIT |
| [UI guide](ui-guide.md) | Notifications, status items, prompts, panels, file dialogs |
| [Cookbook](cookbook.md) | Status item with a timer, list panel with row actions, settings-driven behaviour, command events, profiles |
| [Testing](testing.md) | Unit tests, and running the built component against the real host with fake panes and UI |
| [Packaging and signing](packaging-and-signing.md) | `pack`, `sign`, trust levels, `+plugin dev` |
| [Publishing](publishing.md) | Publishing to a self-hosted registry |
| [Service plugins](service-plugins.md) | Native, sandboxed plugins (Go): the RPC SDK |
| [Security model](security.md) | What the sandbox gives you and what it does not, and the rules you must follow |

## Choose a tier

| | Component plugin | Service plugin |
|---|---|---|
| What it is | A WebAssembly component the terminal runs in its own process, in a sandbox with no files, no sockets, no environment | A native executable the terminal starts in an OS sandbox (Linux: Landlock + seccomp; macOS: the system sandbox; Windows: AppContainer) and talks to over a pipe |
| Languages | Rust, Go | Go (this SDK); any language that implements the wire protocol |
| Extra powers | none | brokered file access (`fs.read:`, `fs.write:`) and brokered program runs (`process.spawn:`) |
| Start-up cost | under a millisecond (Rust), a few milliseconds (Go) | a process start |
| Choose it when | almost always | you must read or write the user's files, run programs, or reuse existing native code |

Start with a component plugin unless you need what only a service plugin can do.

## How a plugin runs

1. The user installs it (`crabitty +plugin install FILE`). The installer shows the capabilities the
   manifest declares and asks for consent; the component is compiled ahead of time.
2. At start the terminal paints its first frame first. Only then it reads the list of installed
   plugins and shows their actions, menus, status items and settings, without running any plugin
   code.
3. A plugin runs (activates) when one of its activation events happens: one of its actions runs
   (palette, key binding, menu, status-item click), a declared panel is opened, or, for
   `onStartupFinished`, shortly after start in its priority band.
4. `activate` is called once per instance, then the call that activated it (for example
   `run-action`). Every call is synchronous and bounded (1 s by default); a plugin never runs on the
   UI thread, never starts threads of its own, and uses host timers instead.
5. After 10 minutes without calls, subscriptions, timers, prompts or panels (so an event
   subscription keeps it loaded, and a status item it set stays while it is loaded), the instance is
   unloaded; the next event loads it again. A plugin that traps or times out is stopped and shown
   with a banner; after 3 failures in 5 minutes it stays off for the session.

The API version is `1.0.0-draft.1`: a pre-release. Plugins built for it run on hosts with exactly
that version until 1.0.0 is frozen; after the freeze, a plugin for `1.N` runs on every `1.M` with
`M >= N`.
