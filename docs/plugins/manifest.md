# The manifest: `plugin.toml`

Every package has a `plugin.toml` at its root. It is TOML; **unknown keys are errors**; every
string and list is bounded; the file is at most 64 KiB and nested at most 16 levels. Displayed
strings (`name`, titles, descriptions) must be plain text: control and bidirectional-formatting
characters are refused. `crabitty-plugin check DIR` validates a manifest and prints what each
capability will need at install.

Everything the manifest declares exists before the plugin runs: actions are in the palette, key
bindings work, menu entries and status items are there, settings have a page. Using any of them
activates the plugin.

## Example

```toml
manifest = 1
id = "dev.example.hosts"
name = "Hosts"
version = "1.2.0"
api = "1.0.0-draft.1"
kind = "component"
description = "Lists hosts and connects to them."
publisher = "Example Ltd"
license = "Apache-2.0"
homepage = "https://example.com/hosts"
priority = "on-demand"
activation = ["onCommand:show", "onView:hosts"]
capabilities = ["ui.panel", "ui.status", "terminal.info", "pane.open:ssh"]

[entry]
component = "hosts.wasm"

[[actions]]
name = "show"
title = "Hosts: Show"
keys = ["ctrl+alt+h"]

[[actions]]
name = "connect"
title = "Hosts: Connect"
argument = "required"
palette = false

[[menus]]
location = "tab"
action = "show"
title = "Show Hosts"

[[status]]
id = "count"
title = "Host count"
side = "right"
priority = 10

[[panels]]
id = "hosts"
title = "Hosts"

[[settings]]
key = "group"
type = "choice"
default = "\"prod\""
title = "Group"
description = "Which group to list."
choices = ["prod", "stage", "lab"]

[limits]
memory_mb = 32
```

## Top-level fields

| Field | Type | Required | Rules |
|---|---|---|---|
| `manifest` | integer | yes | `1`. A larger number fails with "needs a newer version". |
| `id` | string | yes | Reverse DNS: at least 3 dot-separated parts of `[a-z0-9][a-z0-9-]*`, 5 to 64 bytes (`dev.example.hosts`). Use a domain you control. |
| `name` | string | yes | 1 to 128 characters, plain text. Shown everywhere the plugin is named. |
| `version` | string | yes | Semantic version (`1.2.0`, `0.1.0-beta.2`). |
| `api` | string | yes | The plugin API the plugin was built for: `"1.0.0-draft.1"` today (a pre-release matches only itself). After the freeze, `"1.N"` runs on any host `1.M` with `M >= N`. A plugin whose `api` the host does not support stays installed but unavailable ("needs ..."). |
| `kind` | string | yes | `component` or `service`. |
| `description` | string | no | Up to 1024 characters. |
| `publisher`, `license`, `homepage` | string | no | Informational; never fetched. |
| `priority` | string | no | `on-demand` (default), `idle`, `post-first-frame`. Only matters with `onStartupFinished`: `post-first-frame` activates right after the first frame, `idle` once the window has been idle for half a second. `critical` is reserved for bundled plugins. |
| `activation` | list of strings | no | When the plugin activates (below). Every declared action implies `onCommand:<name>`. |
| `capabilities` | list of strings | no | What the plugin may do ([capabilities](capabilities.md)). At most 64. A capability not listed can never be granted. |
| `depends` | table | no | `{ "dev.example.base" = "^1.2" }`: required plugins and semver ranges. A plugin whose dependency is missing, the wrong version or in a cycle does not load. Dependencies only order loading; plugins cannot call each other. |
| `load_after` | list of ids | no | Order only: load after these if they are installed. |
| `[entry]` | table | yes | `component = "x.wasm"` (component tier) or any of `linux = "bin/x"`, `windows = "bin/x.exe"` and `macos = "bin/x-macos"` (service tier; a host runs the one for its own system, and a plugin without it is unavailable there). Relative paths inside the package, without `.`, `..`, hidden, drive or backslash components. |
| `[limits]` | table | no | `memory_mb`, `call_timeout_ms`: can only lower the user's configured limits (64 MiB and 1000 ms by default). |
| `hosts` | list of strings | no | API 1.1. Where the plugin runs: `"gui"` (the default: the application window), `"daemon"` (the session daemon, headless: no user interface; hooks and served channels exist only there), or both. A plugin is unavailable in a host its `hosts` does not name. On one machine the daemon's instance has its own data directory and keychain namespace. |
| `part_of` | string | no | API 1.3. The id of the plugin this one is a part of (for example the daemon half of a plugin whose window half has another id). It must be a well-formed plugin id and not the plugin's own. The Plugins page shows a part inside the card of the plugin it names when that plugin is installed with the same trust and is not itself a part; otherwise the part gets a card of its own. |
| `sync` | list of strings | no | Files in the plugin's data directory that settings sync carries to the user's other devices (encrypted on the device), for example `["hosts.toml"]`. At most 8 relative paths of at most 128 bytes in at most 4 components; each component 1 to 64 of letters, digits, `.`, `_`, `-`, not starting or ending with `.`; no `..`, absolute, drive, backslash, hidden or Windows device names (`con`, `nul.toml`); no path listed twice (compared without case). Each file is at most 1 MiB. Never list a file that holds a secret: secrets belong in the keychain. |

### Activation events

| Event | Fires when |
|---|---|
| `onStartupFinished` | after start, in the plugin's `priority` band |
| `onCommand:<action>` | that action runs (palette, key binding, menu entry, status-item click); implied for every declared action |
| `onView:<id>` | the user opens that declared panel from a menu, or that declared view (API 1.3) |
| `onUri:<scheme>` | a link with that scheme is opened and nothing built in handles it; the link reaches the plugin's `on_uri` (Rust `Plugin::on_uri`, Go `Handlers.OnURI`; the default refuses it). `http`, `https`, `mailto`, `file` and `ftp` cannot be registered |
| `onEvent:commands`, `onEvent:panes`, `onEvent:bell` | the first event of that kind happens |
| `onEvent:<pattern>` (API 1.1) | a bus event whose type matches the pattern is raised (`command.*`, `plugin:dev.example.x/*`); needs an `events.read` grant covering the pattern |
| `onHook:<name>` (API 1.1, daemon) | a program runs that declared hook |
| `onChannel:<name>` (API 1.1, daemon) | a client opens that served channel |
| `onNotifyKind:<kind>` (API 1.1) | a notification is delivered to a channel of that declared kind |
| `onSession` (API 1.1, daemon) | a session is created or attached |

Prefer `onCommand` (on demand). `onStartupFinished` costs start-up work for every user, every
session; use it only for plugins whose status item or profiles must be there from the start, and
then with `priority = "idle"`.

## `[[actions]]` (at most 128)

| Field | Rules |
|---|---|
| `name` | `[a-z0-9_-]`, 1 to 32 bytes. The action id is `<plugin-id>.<name>` (`dev.example.hosts.show`); `run-action` receives the `name`. |
| `title` | Palette title, up to 128 characters. Prefix it with the plugin's name (`Hosts: Show`). |
| `argument` | `none` (default), `optional`, `required`. Arguments come from key bindings and menu entries (`<name>:<argument>`), status items' `action`, and dynamic palette entries. The host refuses (with a banner that says the action did not run because it needs an argument or takes none, before calling the plugin) a `required` action run without an argument, for example from its own palette entry, and any argument given to a `none` action. So give `required` actions `palette = false` and reach them through dynamic entries, menus or status items, and declare `optional` or `required` for every action a dynamic palette entry, menu or status item runs with an argument. |
| `keys` | Up to 4 default chords (`"ctrl+alt+h"`). A chord the user or a built-in already uses is skipped (and listed on the plugin page), never taken. |
| `palette` | `true` (default): listed in the palette. `false` for actions only reached from menus, status items, dynamic palette entries or key bindings. |

Users bind actions in their config: `[keybinds]` `"ctrl+shift+h" = "dev.example.hosts.show"`.

## `[[menus]]` (at most 64)

| Field | Rules |
|---|---|
| `location` | `context` (terminal context menu), `tab` (tab menu), `new_tab` (new-tab menu) |
| `action` | One of this plugin's action names, optionally `name:argument`. |
| `title` | The label; shown as `<plugin name>: <title>`. |

## `[[status]]` (at most 64)

Declares a status item the plugin fills with `ui.set-status` (empty until it does); from API 1.7
`ui2.set-status-icon` names its icon (UI guide, "Icons").

| Field | Rules |
|---|---|
| `id` | Used by `set-status`. |
| `title` | Shown in the settings screen's list of status items. |
| `side` | `right` (default) or `left`. |
| `priority` | Integer; lower first within the side. Segments give way by priority when space runs out. |

## `[[panels]]` (at most 64)

| Field | Rules |
|---|---|
| `id` | Used by `ui.show-*-panel` and `onView:`. |
| `title` | Window title and menu label. |

## `[[views]]` (at most 64)

API 1.3. A view is a tab of a terminal window that the terminal draws from the plugin's answers:
search, then one source's timeline of commands, then one command's details
(`views.open-view`; the plugin answers through `views-guest`). A manifest with a view must list
the capability `ui.view`. Each declared view is listed in the command palette under its title;
choosing it starts the plugin (`onView:<id>`) and opens the view. In this version no window shows
a view in a tab yet: opening one shows a banner saying the view is not available on this platform
yet. In the daemon the view calls answer `unsupported`.

| Field | Rules |
|---|---|
| `id` | `[a-z0-9_-]`, 1 to 32 bytes. Used by `views.open-view` and `onView:`. Unique across `[[status]]`, `[[panels]]` and `[[views]]`. |
| `title` | The tab's title, 1 to 128 characters, plain text. |

## `[[settings]]` (at most 64)

Each setting gets a row in the plugin's card on the Plugins page of the settings window, under
"Settings"; a search of the settings finds it by its title or by the plugin's name. Values live in
the user's config file under `[plugin."<id>"]` and reach the plugin through `settings.get-all` as
TOML text.

| Field | Rules |
|---|---|
| `key` | `[a-z0-9_]`, up to 32 bytes. |
| `type` | `bool`, `integer`, `string`, `choice`, `string_list`. |
| `default` | **A string holding TOML text of the type**: `"true"`, `"5"`, `"\"text\""`, `"\"prod\""`, `"[\"a\", \"b\"]"`. |
| `title` | Row title. |
| `description` | Help text (optional). |
| `min`, `max` | Integer bounds (optional, `integer` only). |
| `choices` | The allowed values (`choice` only); `default` must be one of them. |

A user value that does not fit the type, range or choices is ignored (the default is used and the
mismatch is written to the plugin's log).

A choice is written as a string, which the card shows as it is, or as a table with the words the
card shows instead: `{ value = "keep", label = "Everything it drew" }`. The config file always
holds the value; a label is plain text of at most 128 characters (control and
bidirectional-formatting characters are removed, a longer label is cut).

```toml
[[settings]]
key = "fullscreen"
type = "choice"
default = "\"marker\""
choices = [
    { value = "marker", label = "Only how long it ran" },
    { value = "keep", label = "Everything it drew" },
]
title = "Full-screen programs"
```

## `[[themes]]`

`name` and `file` (a theme file in the terminal's theme format, inside the package). Themes appear in
the theme list without activating the plugin.

## API 1.1 declarations (remote sessions)

At most 16 entries of each. Names are `[a-z0-9_-]`, 1 to 32 bytes.

```toml
hosts = ["daemon"]

[[hook]]                 # `<launcher> hook <plugin-id> claude ...` reaches hooks-guest.on-hook
name = "claude"
timeout_s = 600          # 1 to 600, default 30; then the program gets no decision

[[channel]]              # served in the daemon to clients (channels-guest)
name = "agents"
schema = 1
readonly = "observe"     # "deny" (default): read-only clients cannot open it;
                         # "observe": they receive, and what they send is dropped
peers = ["local", "ssh"] # optional: which kinds of connection may open it

[[channel_kind]]         # a notification channel kind (notify-channel)
id = "ntfy"              # not desktop, log or test
title = "ntfy"
[[channel_kind.options]] # at most 32; your validate is the authority
key = "topic"
type = "string"
title = "Topic"
required = true
```

A GUI plugin that talks to a daemon plugin declares the channel with the serving plugin:
`[[channel]] name = "agents", plugin = "dev.example.agents"`; only such channels can be opened
with `channels.open`.

How channels behave: you may send on a channel from inside your `opened` handler. A channel
the daemon refuses (no such plugin or channel, a read-only client on a channel that is not
`observe`, a limit) reaches the plugin that opened it as `closed` with reason `refused`, also
when it was refused before `opened`. Closing a channel with `channels.close` tells the other
side. When the session window detaches or closes, its session ends, or the client's connection
to the daemon is lost, its open channels close on both sides with reason `detached`. A close
that comes from the daemon's side reaches a GUI plugin with reason `normal`.

Rules the host checks (a manifest that breaks one does not load):
- `hosts` names `"gui"`, `"daemon"` or both, none twice.
- `[[hook]]` needs `"daemon"` in `hosts`; `timeout_s` is 1 to 600.
- A served `[[channel]]` (no `plugin`) needs `"daemon"` in `hosts`; an opened one (with
  `plugin`) needs `"gui"` and may not set `readonly`. `schema` is 1 to 65535 (default 1): the
  version of your message format, for the other side's information.
- `peers` (served channels only) lists the kinds of connection that may open the channel:
  `"local"` (a client on this machine's own socket), `"ssh"` (a client over ssh), `"device"` (a
  paired device); without it every kind may. Any other kind is refused before your plugin hears
  of the channel, and the list may not be empty or name a kind twice.
- `[[channel_kind]]` may be declared by a component or a service plugin, in either host. An
  option with `choices` must have `type = "choice"`, and a `"choice"` option must list them.
  During each `deliver` call in the daemon, your plugin may also reach the channel's
  own endpoint, even when your `net:` capabilities do not list it: the origin of the first of
  the options `server`, `homeserver`, `url` that is a non-empty `http(s)` URL (every path).
  Nothing else is added; a
  private address or plain `http` needs the channel's `allow_private`.
- `onHook:`, `onChannel:` and `onNotifyKind:` must name a declared hook, served channel and
  channel kind; `onEvent:<pattern>` must be covered by one of your `events.read` capabilities. Hooks fail open on every error: a missing, late or failed answer is "no
decision" for the calling program; a call from a process the daemon could not place below the
named pane's shell arrives with `verified = false` and must never be held.

## `[[share]]` (API 1.6)

A file one plugin publishes for another. Both plugins must come with the terminal; for any other
plugin the declaration loads but every read is refused.

```toml
[[share]]                       # this plugin publishes shared/search-hosts in its data folder
name = "search-hosts"

[[share]]                       # this plugin reads that file of another plugin (shares.read)
name = "search-hosts"
plugin = "dev.example.ssh-manager"
```

Rules the host checks (a manifest that breaks one does not load):
- At most 4 entries. `name` is 1 to 32 bytes of `a-z`, `0-9` and `-`, not starting with `-`, and
  not a name Windows keeps for a device (`nul`, `com1` and the like).
- `plugin`, when given, is another plugin's id (not this plugin's own); the same `name` and
  `plugin` may not be declared twice.

The publisher writes the file itself, as `shared/<name>` under its own data folder (write it
whole and rename it into place, so a reader never sees half of it). A reader gets the bytes as
they are, at most 256 KiB, only while the publisher is installed and switched on; a link, a
folder or a larger file is refused. Treat what you read as hostile input.

## Profiles

Profiles are not declared: a plugin contributes them at run time with `profiles.set-profiles`; the
host remembers the last list for later sessions.
