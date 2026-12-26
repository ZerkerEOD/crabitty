# API reference

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

The plugin API is the WIT package `crabitty:plugin@1.0.0-draft.1`. One page per interface; every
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

## World `plugin-ext`

API 1.1 (remote-sessions spec 16.2): the `plugin` world plus the
interfaces of remote sessions and the terminal additions of plugins spec
12.2.1. Every new import is gated by a capability or a manifest
declaration; every new export has an SDK default, and each new export
interface defines its own types (or uses those of `types` and `events`),
so a component built for this world still links on a host that serves
only `plugin`: it imports only what it calls. The SDKs build for this
world; `plugin` and `service` stay exactly the 1.0 worlds.

- Imports (the host provides): [`types`](types.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`terminal`](terminal.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`log`](log.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md)
- Exports (the plugin provides): [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`guest`](guest.md), [`links`](links.md)

## World `service-ext`

API 1.1 for service-tier plugins: `service` plus everything `plugin-ext`
adds, and brokered TCP (`net-connect`).

- Imports (the host provides): [`types`](types.md), [`net-connect`](net-connect.md), [`fs`](fs.md), [`process`](process.md), [`log`](log.md), [`terminal`](terminal.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md)
- Exports (the plugin provides): [`guest`](guest.md), [`links`](links.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md)

## World `plugin-ext2`

API 1.2: `plugin-ext` plus windows (`windows`, with its events) and
starting sessions (`sessions2`). Each new import is gated by a
capability; the new export has an SDK default and its own types, so a
component built for this world still links on a host that serves only
`plugin` or `plugin-ext`: it imports only what it calls. The SDKs build
for this world; the older worlds stay exactly as they were.

- Imports (the host provides): [`types`](types.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`terminal`](terminal.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`log`](log.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md)
- Exports (the plugin provides): [`windows-guest`](windows-guest.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`guest`](guest.md), [`links`](links.md)

## World `service-ext2`

API 1.2 for service-tier plugins: `service-ext` plus everything
`plugin-ext2` adds.

- Imports (the host provides): [`types`](types.md), [`net-connect`](net-connect.md), [`fs`](fs.md), [`process`](process.md), [`log`](log.md), [`terminal`](terminal.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`windows`](windows.md), [`sessions2`](sessions2.md)
- Exports (the plugin provides): [`guest`](guest.md), [`links`](links.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`windows-guest`](windows-guest.md)

## World `plugin-ext3`

API 1.3: `plugin-ext2` plus views in a tab (`views`, answered through
`views-guest`), capture of command output (`capture`, delivered through
`capture-guest`) and channels to a host without an attached session
(`channels3`). Each new import is gated by a capability or a manifest
declaration; each new export has an SDK default and its own types, so
a component built for this world still links on a host that serves an
older world: it imports only what it calls. The SDKs build for this
world; the older worlds stay exactly as they were.

- Imports (the host provides): [`types`](types.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`terminal`](terminal.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`log`](log.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md)
- Exports (the plugin provides): [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md), [`windows-guest`](windows-guest.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`guest`](guest.md), [`links`](links.md)

## World `service-ext3`

API 1.3 for service-tier plugins: `service-ext2` plus everything
`plugin-ext3` adds.

- Imports (the host provides): [`types`](types.md), [`net-connect`](net-connect.md), [`fs`](fs.md), [`process`](process.md), [`log`](log.md), [`terminal`](terminal.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md)
- Exports (the plugin provides): [`guest`](guest.md), [`links`](links.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`windows-guest`](windows-guest.md), [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md)

## World `plugin-ext4`

API 1.4: `plugin-ext3` plus where a pane runs (`sessions3`). The new
import is gated by a capability; there is no new export, so a component
built for this world still links on a host that serves an older world
when it does not call `sessions3`, and one built for an older world
links here. The SDKs build for this world; the older worlds stay
exactly as they were.

- Imports (the host provides): [`types`](types.md), [`sessions3`](sessions3.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`terminal`](terminal.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`log`](log.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md)
- Exports (the plugin provides): [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md), [`windows-guest`](windows-guest.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`guest`](guest.md), [`links`](links.md)

## World `service-ext4`

API 1.4 for service-tier plugins: `service-ext3` plus everything
`plugin-ext4` adds.

- Imports (the host provides): [`types`](types.md), [`net-connect`](net-connect.md), [`fs`](fs.md), [`process`](process.md), [`log`](log.md), [`terminal`](terminal.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md), [`sessions3`](sessions3.md)
- Exports (the plugin provides): [`guest`](guest.md), [`links`](links.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`windows-guest`](windows-guest.md), [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md)

## World `service-ext5`

API 1.5 for service-tier plugins: `service-ext4` plus folder listings
with times (`fs2`) and running programs by name (`processes`). Both
are gated by a capability. Components have no 1.5 world: neither
interface is open to them.

- Imports (the host provides): [`types`](types.md), [`fs2`](fs2.md), [`processes`](processes.md), [`net-connect`](net-connect.md), [`fs`](fs.md), [`process`](process.md), [`log`](log.md), [`terminal`](terminal.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md), [`sessions3`](sessions3.md)
- Exports (the plugin provides): [`guest`](guest.md), [`links`](links.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`windows-guest`](windows-guest.md), [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md)

## World `plugin-ext6`

API 1.6: `plugin-ext4` plus files one plugin publishes for another
(`shares`), channels to a host that never ask for anything and why a
channel to a host closed (`channels4`), panes that connect with ssh
(`terminal3`, with its event in `terminal3-guest`), profiles with ssh
facts (`profiles2`), what the terminal knows about the connection of
a pane (`capture2-guest`), and which hit of a view's search page is
selected first (`views2-guest`). Each new import is gated by a capability
or a manifest declaration; each new export has an SDK default and the
types of its own or of `types`, so a component built for this world
still links on a host that serves an older world: it imports only what
it calls. The SDKs build for this world; the older worlds stay exactly
as they were.

- Imports (the host provides): [`types`](types.md), [`shares`](shares.md), [`channels4`](channels4.md), [`terminal`](terminal.md), [`terminal3`](terminal3.md), [`profiles2`](profiles2.md), [`sessions3`](sessions3.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`log`](log.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md)
- Exports (the plugin provides): [`capture2-guest`](capture2-guest.md), [`terminal3-guest`](terminal3-guest.md), [`views2-guest`](views2-guest.md), [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md), [`windows-guest`](windows-guest.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`guest`](guest.md), [`links`](links.md)

## World `service-ext6`

API 1.6 for service-tier plugins: `service-ext5` plus everything
`plugin-ext6` adds.

- Imports (the host provides): [`types`](types.md), [`fs2`](fs2.md), [`processes`](processes.md), [`net-connect`](net-connect.md), [`fs`](fs.md), [`process`](process.md), [`log`](log.md), [`terminal`](terminal.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md), [`sessions3`](sessions3.md), [`shares`](shares.md), [`channels4`](channels4.md), [`terminal3`](terminal3.md), [`profiles2`](profiles2.md)
- Exports (the plugin provides): [`guest`](guest.md), [`links`](links.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`windows-guest`](windows-guest.md), [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md), [`capture2-guest`](capture2-guest.md), [`terminal3-guest`](terminal3-guest.md), [`views2-guest`](views2-guest.md)

## World `plugin-ext7`

API 1.7: `plugin-ext6` plus icons for status items (`ui2`). The new
import is gated by the capability `ui.status`; there is no new export,
so a component built for this world still links on a host that serves
an older world when it does not call `ui2`, and one built for an older
world links here. The SDKs build for this world; the older worlds stay
exactly as they were.

- Imports (the host provides): [`types`](types.md), [`ui2`](ui2.md), [`shares`](shares.md), [`channels4`](channels4.md), [`terminal`](terminal.md), [`terminal3`](terminal3.md), [`profiles2`](profiles2.md), [`sessions3`](sessions3.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`log`](log.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md)
- Exports (the plugin provides): [`capture2-guest`](capture2-guest.md), [`terminal3-guest`](terminal3-guest.md), [`views2-guest`](views2-guest.md), [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md), [`windows-guest`](windows-guest.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`guest`](guest.md), [`links`](links.md)

## World `service-ext7`

API 1.7 for service-tier plugins: `service-ext6` plus everything
`plugin-ext7` adds.

- Imports (the host provides): [`types`](types.md), [`fs2`](fs2.md), [`processes`](processes.md), [`net-connect`](net-connect.md), [`fs`](fs.md), [`process`](process.md), [`log`](log.md), [`terminal`](terminal.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md), [`sessions3`](sessions3.md), [`shares`](shares.md), [`channels4`](channels4.md), [`terminal3`](terminal3.md), [`profiles2`](profiles2.md), [`ui2`](ui2.md)
- Exports (the plugin provides): [`guest`](guest.md), [`links`](links.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`windows-guest`](windows-guest.md), [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md), [`capture2-guest`](capture2-guest.md), [`terminal3-guest`](terminal3-guest.md), [`views2-guest`](views2-guest.md)

## World `plugin-ext8`

API 1.8: `plugin-ext7` plus the icon `branch` for status items (`ui3`).
The new import is gated by the capability `ui.status`; there is no new
export, so a component built for this world still links on a host that
serves an older world when it does not call `ui3`, and one built for an
older world links here. The SDKs build for this world; the older worlds
stay exactly as they were.

- Imports (the host provides): [`types`](types.md), [`ui3`](ui3.md), [`ui2`](ui2.md), [`shares`](shares.md), [`channels4`](channels4.md), [`terminal`](terminal.md), [`terminal3`](terminal3.md), [`profiles2`](profiles2.md), [`sessions3`](sessions3.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`log`](log.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md)
- Exports (the plugin provides): [`capture2-guest`](capture2-guest.md), [`terminal3-guest`](terminal3-guest.md), [`views2-guest`](views2-guest.md), [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md), [`windows-guest`](windows-guest.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`guest`](guest.md), [`links`](links.md)

## World `service-ext8`

API 1.8 for service-tier plugins: `service-ext7` plus everything
`plugin-ext8` adds, the plugin's own program in a pane (`own-program`,
only for plugins that come with the terminal) and the state of the
repository of a pane's folder (`git`). Neither of the two is open to
components.

- Imports (the host provides): [`types`](types.md), [`terminal`](terminal.md), [`own-program`](own-program.md), [`git`](git.md), [`fs2`](fs2.md), [`processes`](processes.md), [`net-connect`](net-connect.md), [`fs`](fs.md), [`process`](process.md), [`log`](log.md), [`profiles`](profiles.md), [`events`](events.md), [`ui`](ui.md), [`palette`](palette.md), [`storage`](storage.md), [`files`](files.md), [`secrets`](secrets.md), [`net`](net.md), [`clipboard`](clipboard.md), [`timers`](timers.md), [`settings`](settings.md), [`events2`](events2.md), [`hooks`](hooks.md), [`channels`](channels.md), [`sessions`](sessions.md), [`terminal2`](terminal2.md), [`windows`](windows.md), [`sessions2`](sessions2.md), [`views`](views.md), [`capture`](capture.md), [`channels3`](channels3.md), [`sessions3`](sessions3.md), [`shares`](shares.md), [`channels4`](channels4.md), [`terminal3`](terminal3.md), [`profiles2`](profiles2.md), [`ui2`](ui2.md), [`ui3`](ui3.md)
- Exports (the plugin provides): [`guest`](guest.md), [`links`](links.md), [`events2-guest`](events2-guest.md), [`hooks-guest`](hooks-guest.md), [`channels-guest`](channels-guest.md), [`notify-channel`](notify-channel.md), [`terminal2-guest`](terminal2-guest.md), [`windows-guest`](windows-guest.md), [`views-guest`](views-guest.md), [`capture-guest`](capture-guest.md), [`capture2-guest`](capture2-guest.md), [`terminal3-guest`](terminal3-guest.md), [`views2-guest`](views2-guest.md)

## Interfaces

| Interface | Summary |
|---|---|
| [`views2-guest`](views2-guest.md) | Where the selection of a view's search page starts (API 1.6). |
| [`channels-guest`](channels-guest.md) | Channel events. |
| [`channels2-guest`](channels2-guest.md) | Who is on the other end of a channel (mobile spec 18.3). |
| [`notify-channel`](notify-channel.md) | Notification channel kinds a plugin provides (remote-sessions spec 14), such as `ntfy`, `slack` or `webhook`. |
| [`types`](types.md) | Shared types. |
| [`capture`](capture.md) | Capture of command output (API 1.3): the output of every command in every pane this host runs, cut and bounded by the host, delivered in order through `capture-guest.on-capture-events`. |
| [`capture-guest`](capture-guest.md) | Delivery of captured output. |
| [`channels3`](channels3.md) | Plugin channels to a host without an attached session (API 1.3): to the local session daemon or to a host by its ssh alias, on a connection that attaches no session. |
| [`shares`](shares.md) | Files one plugin publishes for another (API 1.6). |
| [`channels4`](channels4.md) | Channels to a host that never ask for anything (API 1.6): a contact that either works without a password, a passphrase or a question about the host's key, or fails at once, and why a channel to a host closed as a kind. |
| [`terminal3-guest`](terminal3-guest.md) | Delivery of what happens to the ssh panes this plugin opened (API 1.6). |
| [`capture2-guest`](capture2-guest.md) | What the terminal knows about the connection of a pane (API 1.6), for plugins that capture command output. |
| [`events2`](events2.md) | The event bus of the session daemon and the GUI (remote-sessions spec 12 and 16.2): the same events that notification rules see, as the stable JSON envelope of spec 12.1. |
| [`events2-guest`](events2-guest.md) | Delivery of bus events. |
| [`hooks`](hooks.md) | Replies to hook calls (remote-sessions spec 16.3). |
| [`hooks-guest`](hooks-guest.md) | Hook calls. |
| [`channels`](channels.md) | Plugin channels (remote-sessions spec 6.12, ADR 0121): message pipes between a plugin in a session daemon and clients of that daemon (the GUI part of the same feature, later mobile apps). |
| [`sessions3`](sessions3.md) | API 1.4: where a pane really runs. |
| [`fs`](fs.md) | Brokered filesystem access for service-tier plugins (ADR 0114, spec 8.3). The host checks the path against the manifest's `fs.read:` / `fs.write:` globs and opens the file itself; the plugin receives an open descriptor (passed out of band over the RPC channel). |
| [`process`](process.md) | Brokered process spawning for service-tier plugins (ADR 0114: the host spawns, never the plugin). |
| [`net-connect`](net-connect.md) | Brokered TCP connections for service-tier plugins (API 1.1; ADR 0114's Phase 5 amendment; remote-sessions spec 14.2): the host resolves the name, checks the grant, connects and passes the connected socket to the plugin, which runs its own protocol (and TLS) over it. |
| [`fs2`](fs2.md) | Folder listings with times for service-tier plugins (API 1.5). |
| [`processes`](processes.md) | Running programs by name for service-tier plugins (API 1.5). |
| [`git`](git.md) | The state of the repository a pane's folder is in, for service-tier plugins (API 1.8). |
| [`storage`](storage.md) | Per-plugin storage under the plugin's own data directory (spec 6.7). |
| [`files`](files.md) | Files the user chose in a file dialog (`ui.choose-file`). |
| [`secrets`](secrets.md) | Secrets in the OS keychain (Secret Service on Linux, Credential Manager on Windows), scoped to this plugin: names are stored under the plugin's id and one plugin can never read another's (spec 6.8). |
| [`net`](net.md) | Host-mediated HTTPS (spec 6.9). |
| [`clipboard`](clipboard.md) | The clipboard (spec 6.8). |
| [`timers`](timers.md) | Host-driven timers: plugins never need threads of their own (ADR 0103). |
| [`settings`](settings.md) | This plugin's settings (declared in the manifest's `[settings]`; stored in the user's config file under `[plugin."<id>"]`; edited on the settings screen). |
| [`terminal`](terminal.md) | Panes, tabs and windows: what is open, reading and writing a pane, opening new tabs and splits (spec 6.4). |
| [`events`](events.md) | Events from the terminal (spec 6.5). |
| [`terminal3`](terminal3.md) | Panes that connect with ssh to a host by its alias (API 1.6). |
| [`profiles2`](profiles2.md) | Profiles with ssh facts (API 1.6): `profiles` plus, beside a profile, the connection the host builds the program for, so a tab opened from the new-tab menu is the same kind of pane as one from `terminal3.open-ssh`. |
| [`sessions`](sessions.md) | Sessions of the session daemon (remote-sessions spec 5 and 16.2). |
| [`own-program`](own-program.md) | The plugin's own program in a pane, for service-tier plugins that come with the terminal (API 1.8). |
| [`profiles`](profiles.md) | Profiles this plugin contributes (the SSH manager's hosts). |
| [`terminal2`](terminal2.md) | Terminal additions of API 1.1 (plugins spec 12.2.1, remote-sessions spec 16.2): switching the recording of a pane on and off, and the event kinds that could not be added to `events` without changing its types (spec 6.10: new event kinds come as a new interface and a new export). |
| [`terminal2-guest`](terminal2-guest.md) | Delivery of the 1.1 terminal event kinds. |
| [`log`](log.md) | The plugin's own log, shown in the plugin details page and written to the plugin's log file (capped, rotated). |
| [`ui`](ui.md) | What a plugin can show without native UI code (spec 6.6): notifications, status items, prompts, panels (text, list, form) and file dialogs. |
| [`palette`](palette.md) | Dynamic palette entries (for example one per SSH host). |
| [`ui2`](ui2.md) | Icons for status items (API 1.7). |
| [`ui3`](ui3.md) | Icons for status items, with `branch` (API 1.8). |
| [`views`](views.md) | Views of API 1.3: a tab of a terminal window that the host draws with its terminal renderer from what the plugin answers (search, one source's timeline of commands, one command's details). |
| [`views-guest`](views-guest.md) | The plugin's answers for its views. |
| [`windows`](windows.md) | Windows of API 1.2: what windows this process has, where the desktop lets a window be put, opening and placing windows, bringing back the windows of the last run, and the user's saved layouts.  Every function works on the windows of this process only. |
| [`windows-guest`](windows-guest.md) | The plugin's handler for window events. |
| [`sessions2`](sessions2.md) | Sessions of API 1.2: starting one. |
| [`guest`](guest.md) | What every plugin exports. |
| [`links`](links.md) | Links with a scheme the plugin registered. |
