# Service plugin wire protocol, version 1

The byte-level contract between the host and a service-tier plugin
(`docs/specs/plugins.md` section 8, ADR 0114 and its amendments). Written so
that a second implementation (the Go SDK, with `encoding/binary` and the
standard library only) can be built from this page and checked against the
golden fixtures in `tests/fixtures/`. The Rust implementation is this crate;
where they disagree, the fixtures decide and this page is fixed.

All multi-byte fixed-width integers are **little-endian**. "LEB128" means the
variable-length encoding of section 5.1.

## 1. Channel

One pre-connected duplex byte stream per plugin process, inherited at start.
Nothing listens and nothing has a name.

| Platform | What the plugin gets | Environment variable |
|---|---|---|
| Linux (Unix) | a connected `AF_UNIX` `SOCK_STREAM` socket at descriptor 3 | `CRABITTY_RPC_FD=3` |
| Windows | two anonymous pipe handles: one to read from the host, one to write to it | `CRABITTY_RPC_HANDLES=<read>,<write>` (decimal handle values) |

(`CRABITTY` is the brand's `ENV_PREFIX`.) The environment is otherwise empty
on Linux. Standard input is empty (`/dev/null`, `NUL`); standard output and
standard error go to the plugin's log, never to the protocol. On Windows the
two directions are separate pipes because a synchronous pipe handle
serialises a blocked read with every write.

A plugin adopts the channel once, at start, and answers the hello (section
3.2) before anything else. End of stream means the peer is gone.

## 2. Frames

Every byte on the channel belongs to a frame:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `length`: payload bytes, `u32`, at most 1 048 576 (1 MiB) |
| 4 | 4 | `channel`: `u32`; 0 is control, odd ids are host-initiated calls, even ids (not 0) plugin-initiated calls |
| 8 | 1 | `flags` |
| 9 | `length` | payload |

Flags (bits):

| Bit | Name | Meaning |
|---|---|---|
| `0x01` | `OPEN` | first frame of a request (opens the channel) |
| `0x02` | `END` | last frame of a message |
| `0x04` | `RESET` | the sender abandons the call on this channel; nothing more follows on it |
| `0x08` | `HANDLE` | a descriptor accompanies this frame (section 4.4) |

A receiver rejects, without buffering the payload: a `length` over 1 MiB, and
any flag bit outside `0x0f`. A stream that ends inside a frame is an error.
The host kills a plugin on any protocol error.

## 3. Control channel (channel 0)

### 3.1 Encoding

One control message per frame, `flags` 0, payload at most 65 536 bytes. The
payload is a **tag byte** followed by the message's fields in order:

- `u16`, `u32`, `u64`: fixed width, little-endian;
- `string`: `u32` byte length (at most 1024), then that many bytes of UTF-8;
- `list<string>`: `u32` count (at most 256), then the strings.

Bytes after the last field are an error. These lengths are **fixed-width**,
unlike the LEB128 lengths of call payloads (section 5).

| Tag | Message | Direction | Fields |
|---|---|---|---|
| 1 | `Hello` | host → plugin | `protocol: u16`, `api: string`, `granted: list<string>`, `nonce: u64` |
| 2 | `Ready` | plugin → host | `protocol: u16`, `api: string`, `sdk: string`, `nonce: u64` |
| 3 | `Ping` | host → plugin | `value: u64` |
| 4 | `Pong` | plugin → host | `value: u64` (the ping's) |
| 5 | `Cancel` | either | `channel: u32` |
| 6 | `Shutdown` | host → plugin | (none) |

A message in the wrong direction is a protocol error.

### 3.2 Life of a connection

1. The host sends `Hello`: `protocol` 1; `api`, the WIT package version it
   implements (`1.0.0-draft.1`); `granted`, the plugin's capabilities as
   manifest strings, fixed for the life of the process; a random `nonce`.
2. The plugin answers `Ready` within **5 s**: `protocol` 1 (protocol versions
   must be equal), `api` the version it was built for (the host accepts it by
   the manifest's API range rule), `sdk` a free-form `name/version` for logs
   (`go/0.1.0`), the same `nonce`. Anything else, or nothing in time, and the
   host kills the process.
3. The host sends `Ping` every **5 s** with an increasing value; the plugin
   answers `Pong` with the same value within **2 s**, also while it is busy
   with a call (it must keep reading the channel). A missed pong kills it.
4. `Shutdown`: the plugin finishes (or abandons) its work and exits within
   **2 s**; after that the host kills it.
5. `Cancel(c)`: the sender abandons call channel `c` (as `RESET` does).

## 4. Calls

### 4.1 Channels and messages

A call is one **request message** and one **response message** on the same
channel. The caller picks a channel id of its parity it has never used on
this connection: the host 1, 3, 5, ...; the plugin 2, 4, 6, .... A message is
the concatenation of the payloads of consecutive frames on its channel: the
request's first frame carries `OPEN`, every message's last frame carries
`END` (a one-frame request has `OPEN|END`), and the frames in between carry
neither. A message is at most 17 MiB (17 825 792 bytes); at most 64 calls are
open in each direction. Frames of different channels may interleave.

Either side may send a frame with `RESET` (payload empty) on an open channel
to abandon it; the other side then sends nothing more on it and drops what it
had.

### 4.2 Request payload

```
name: string (LEB128 length, then UTF-8)   e.g. "fs.open"
arguments: each parameter in order, value-encoded (section 5)
```

Names are `<interface>.<function>` with the WIT spelling: lowercase ASCII,
digits, `-` and `.`, 1 to 64 bytes.

### 4.3 Response payload

```
status: u8
  0 = returned: the function's result value follows (nothing for a
      function without a result)
  1 = failed: a string (LEB128 length, UTF-8) saying why the callee could
      not run the call at all: unknown function, malformed arguments
```

A WIT `result<_, error>` that is an error is still status 0: the function
ran and returned its error.

### 4.4 Descriptors (`HANDLE`)

`fs.open` hands the plugin an open file:

- **Linux**: the host sends the response's last frame (flags `END|HANDLE`)
  with one descriptor as `SCM_RIGHTS` ancillary data in the same `sendmsg`.
  The receiver uses `recvmsg` (with `MSG_CMSG_CLOEXEC`) for every read,
  queues received descriptors in arrival order and gives the first queued
  one to each `HANDLE` frame once that frame is complete. The `u32` in
  `ok(u32)` is 0 and is ignored. Plugins never send descriptors to the host.
- **Windows**: the host duplicates the handle into the plugin process; the
  `u32` in `ok(u32)` is its value. `HANDLE` is not set.

## 5. Value encoding (call payloads)

The component-model value encoding as wRPC defines it (verified byte for byte
against `wrpc-transport` 0.30.0, ADR 0114 amendment of 2026-11-16).

### 5.1 LEB128

Unsigned (`u16`, `u32`, `u64`, lengths, case indices): seven bits per byte,
least significant group first, high bit set on every byte except the last.
`300` = `ac 02`. At most 3 / 5 / 10 bytes for `u16` / `u32` / `u64`; a value
over the type's range is an error. Go's `binary.AppendUvarint` and
`binary.Uvarint` implement exactly this (check the byte limit yourself).

Signed (`s32`, `s64`): two's complement, seven bits per byte, the last byte's
bit 6 is the sign. **Not** zigzag: Go's `binary.Varint` is a different
encoding and must not be used. `-1` = `7f`, `-129` = `ff 7e`, `64` = `c0 00`.

```
encode(v):                        decode(bytes):
  loop                              result = 0; shift = 0
    b = v & 0x7f                    loop
    v = v >> 7   (arithmetic)         b = next byte
    if (v == 0 and b & 0x40 == 0)     result |= (b & 0x7f) << shift
       or (v == -1 and b & 0x40 != 0) shift += 7
      emit b; stop                    if b & 0x80 == 0: break
    emit b | 0x80                   if b & 0x40 != 0: result -= 1 << shift
                                    check the range of the type
```

### 5.2 Types

| WIT | Bytes |
|---|---|
| `bool` | one byte, 0 or 1 (other values are errors) |
| `u8` | one byte |
| `u16`, `u32`, `u64` | unsigned LEB128 |
| `s32`, `s64` | signed LEB128 |
| `string` | `u32` LEB128 byte length, then UTF-8 (invalid UTF-8 is an error) |
| `list<T>` | `u32` LEB128 element count, then the elements (`list<u8>`: the raw bytes) |
| `record`, `tuple` | the fields in declaration order, nothing between |
| `enum` | `u32` LEB128 case index |
| `flags` (at most 8 flags) | one byte: bit *i* (value `1 << i`) is the *i*-th flag in declaration order |
| `variant` | `u32` LEB128 case index, then that case's payload, if it has one |
| `option<T>` | `00` (none) or `01` then `T` |
| `result<T, E>` | `00` then `T` if any (ok), or `01` then `E` if any (err) |

A decoder never trusts a length beyond the bytes left in the message.

### 5.3 The types used in Phase 4

From `crates/plugin-api/wit/` (case indices count from 0 in declaration
order):

| Type | Layout |
|---|---|
| `error` (variant) | 0 `denied(string)`, 1 `invalid(string)`, 2 `gone`, 3 `limited`, 4 `quota`, 5 `cancelled`, 6 `unsupported(string)`, 7 `other(string)` |
| `open-mode` (enum) | 0 `read`, 1 `write`, 2 `append` |
| `key-value` | `key: string`, `value: string` |
| `command` | `program: string`, `args: list<string>`, `env: list<key-value>`, `stdin: list<u8>`, `timeout-ms: u32` |
| `output` | `code: option<s32>`, `stdout: list<u8>`, `stderr: list<u8>`, `timed-out: bool` |
| `activation` | `reason: string`, `api-version: string`, `host-version: string`, `granted: list<string>`, `restored-state: option<list<u8>>` |
| `action-context` | `window: option<u64>`, `pane: option<u64>` |

Every other type of the `plugin` world (`pane-info`, `event`, `ui-event`, `prompt`,
`list-row`, `field`, `field-kind`, `net.request`, ...) is encoded the same way from its WIT
declaration. The host's encoder is `plugin-host::service_calls`; `events.kinds` is the one
`flags` type (`panes` = 1, `pane-state` = 2, `commands` = 4, `output` = 8, `bell` = 16,
`settings` = 32, `appearance` = 64, `recording` = 128).

### 5.4 Functions in Phase 4

| Name | Called by | Arguments | Result |
|---|---|---|---|
| `fs.open` | plugin | `path: string`, `mode: open-mode` | `result<u32, error>` (+ descriptor, 4.4) |
| `fs.stat` | plugin | `path: string` | `result<tuple<u64, u64, bool>, error>` |
| `fs.replace` | plugin | `path: string`, `contents: list<u8>` | `result<_, error>` |
| `process.run` | plugin | `command: command` | `result<output, error>` |
| `fs.list-dir` | plugin | `path: string` | `result<list<string>, error>` (added in the final Phase 4 integration) |
| `fs.replace-if` | plugin | `path: string`, `contents: list<u8>`, `expected-sha256: string` | `result<bool, error>` (same) |
| `process.has-askpass` | plugin | (none) | `bool` (same) |
| `guest.activate` | host | `info: activation` | `result<_, string>` |
| `guest.deactivate` | host | (none) | (none) |
| `guest.run-action` | host | `id: string`, `argument: option<string>`, `context: action-context` | `result<_, string>` |
| `guest.on-events` | host | `batch: list<event>` | (none) |
| `guest.on-timer` | host | `id: u64` | (none) |
| `guest.on-ui` | host | `event: ui-event` | (none) |
| `guest.save-state` | host | (none) | `option<list<u8>>` |
| `links.on-uri` | host | `uri: string` | `result<_, string>` (optional: a plugin without it answers `failed`) |

The plugin may call every function of the `plugin` world's imports with the
same envelope and its WIT signature: `log.write`, `terminal.list-panes`,
`terminal.pane`, `terminal.read-rows`, `terminal.send-text`, `terminal.open`,
`terminal.focus`, `profiles.set-profiles`, `events.subscribe`, `ui.notify`,
`ui.set-status`, `ui.open-prompt`, `ui.close-prompt`, `ui.show-text-panel`,
`ui.show-list-panel`, `ui.show-form-panel`, `ui.close-panel`,
`ui.choose-file`, `palette.set-entries`, `storage.get`, `storage.set`,
`storage.delete`, `storage.keys`, `storage.read-file`, `storage.write-file`,
`storage.append-file`, `storage.remove`, `storage.list-dir`, `files.read`,
`files.write`, `secrets.get`, `secrets.set`, `secrets.delete`, `net.fetch`,
`clipboard.write-text`, `clipboard.read-text`, `timers.start`,
`timers.cancel`, `settings.get-all` (the list is
`plugin_rpc::api::names::PLUGIN_WORLD`). The host runs them with the same
checks as a component's calls; a capability that is not granted is the
function's `error::denied`, status 0. An unknown name is status 1.

Calls the plugin makes while it handles a host call are allowed (the host
serves them on other threads), and a plugin keeps answering pings while it
waits for their replies.

### 5.5 Functions of API 1.1 (remote sessions)

The world `service-ext` (`crates/plugin-api/wit/worlds.wit`): everything of
5.4 plus the interfaces below (remote-sessions spec 16.2, plugins spec
12.2.1). Same envelope, same encoding, same `HANDLE` rule; nothing in
sections 2 to 4 changes and `protocol` stays 1 (section 8). The Rust shapes
are `plugin_rpc::remote`; one request and one response of every function are
pinned in `tests/fixtures/` (file names in the last column, without `.hex`).

| Name | Called by | Arguments | Result | Fixtures |
|---|---|---|---|---|
| `net-connect.connect` | plugin | `host: string`, `port: u16` | `result<u32, error>` (+ a connected socket, 4.4) | `request-net-connect`, `frame-response-net-connect`, `response-net-connect-denied` |
| `events2.subscribe` | plugin | `patterns: list<string>` | `result<_, error>` | `request-events2-subscribe`, `response-ok`, `response-events2-subscribe-denied` |
| `events2.emit` | plugin | `name: string`, `data-json: string` | `result<string, error>` | `request-events2-emit`, `response-events2-emit` |
| `hooks.reply` | plugin | `call-id: u64`, `reply: list<u8>` | `result<_, error>` | `request-hooks-reply`, `response-hooks-reply-gone` |
| `hooks.release` | plugin | `call-id: u64` | (none) | `request-hooks-release`, `response-unit` |
| `channels.send` | plugin | `chan: u64`, `data: list<u8>` | `result<_, error>` | `request-channels-send`, `response-channels-send-limited` |
| `channels.close` | plugin | `chan: u64` | (none) | `request-channels-close`, `response-unit` |
| `channels.open` | plugin | `session: u64`, `plugin: string`, `name: string` | `result<u64, error>` | `request-channels-open`, `response-channels-open-unsupported` |
| `sessions.list-sessions` | plugin | (none) | `result<list<session-info>, error>` | `request-sessions-list`, `response-sessions-list` |
| `sessions.pane-info2` | plugin | `pane: u64` | `result<pane-details, error>` | `request-sessions-pane-info2`, `response-sessions-pane-info2` |
| `sessions.open-in-session` | plugin | `session: u64`, `launch: launch`, `cwd: option<string>` | `result<u64, error>` | `request-sessions-open-in-session`, `response-sessions-open-in-session` |
| `terminal2.set-recording` | plugin | `pane: u64`, `on: bool` | `result<_, error>` | `request-terminal2-set-recording`, `response-terminal2-set-recording-denied` |
| `terminal2.subscribe` | plugin | `kinds: terminal2.kinds`, `panes: option<list<u64>>` | `result<_, error>` | `request-terminal2-subscribe`, `response-ok` |
| `events2-guest.on-bus-events` | host | `batch: list<bus-event>`, `dropped: u64` | (none) | `request-on-bus-events`, `response-unit` |
| `hooks-guest.on-hook` | host | `call: hook-call` | `hook-reply` | `request-on-hook`, `response-on-hook-done`, `-pending`, `-none` |
| `channels-guest.on-channel` | host | `event: channel-event` | (none) | `request-on-channel-opened`, `-data`, `-closed`, `response-unit` |
| `channels2-guest.on-channel-peer` | host | `peer: channel-peer` | (none) | `request-on-channel-peer`, `response-unit` |
| `notify-channel.validate` | host | `kind: string`, `options-json: string` | `result<_, string>` | `request-notify-validate`, `response-notify-validate-err` |
| `notify-channel.deliver` | host | `delivery: delivery` | `result<delivered, delivery-error>` | `request-notify-deliver`, `response-notify-deliver-ok`, `-err` |
| `terminal2-guest.on-terminal-events` | host | `batch: list<terminal-event>` | (none) | `request-on-terminal-events`, `response-unit` |

The host-called functions are optional exports: a service that does not
implement one answers status 1 (`failed`), and the host treats that as "not
provided" (as for `links.on-uri`): no bus events, hook calls answered with no
decision, channels refused, the channel kind unavailable.
`channels2-guest.on-channel-peer` (mobile spec 18.3) tells a plugin in the
session daemon whether the client of a channel is an admin peer of the
daemon. The host calls it for a channel a client opened, **before** that
channel's `on-channel(opened)`; a plugin that does not answer it `returned`
treats the client as not admin. It is a function of its own, not a field of
`channel-opened` or a case of `channel-event`, because a plugin built before
it decodes those strictly (trailing bytes and unknown cases are errors) and
would answer `failed`, which refuses the channel; an unknown function's
`failed` is ignored, so such a plugin opens channels as before.
`net-connect.connect` returns its socket exactly as `fs.open` returns a file
(4.4: Linux `SCM_RIGHTS` with `END|HANDLE` and `ok(0)`; Windows the handle
value in `ok(u32)`).

Types (case indices from 0 in declaration order; `flags` one byte, bit *i* =
the *i*-th flag; a set bit beyond the type's flags is an error):

| Type | Layout |
|---|---|
| `bus-event` | `id: string`, `event-type: string`, `time: u64`, `origin: string`, `envelope-json: string` |
| `hook-call` | `call-id: u64`, `hook: string`, `args: list<string>`, `payload: list<u8>`, `pane: option<u64>`, `verified: bool` |
| `hook-reply` (variant) | 0 `done(list<u8>)`, 1 `pending`, 2 `none` |
| `client-role` (enum) | 0 `read-write`, 1 `read-only` |
| `close-reason` (enum) | 0 `normal`, 1 `refused`, 2 `plugin-gone`, 3 `limit`, 4 `detached` |
| `channel-opened` | `chan: u64`, `client: u64`, `role: client-role`, `name: string` |
| `channel-event` (variant) | 0 `opened(channel-opened)`, 1 `data(tuple<u64, list<u8>>)`, 2 `closed(tuple<u64, close-reason>)` |
| `channel-peer` | `chan: u64`, `admin: bool` |
| `delivery` | `event-id: string`, `channel: string`, `kind: string`, `options-json: string`, `secret: option<string>`, `text: string`, `envelope-json: string`, `attempt: u32` |
| `delivered` | `receipt: option<string>` |
| `delivery-error` | `retryable: bool`, `message: string` |
| `session-info` | `id: u64`, `name: string`, `host: string`, `created: u64`, `panes: list<u64>`, `clients: u32` |
| `pane-info` (1.0, `terminal`) | `id: u64`, `tab: u64`, `window: u64`, `title: string`, `cwd: option<string>`, `foreground: option<string>`, `profile: option<string>`, `rows: u16`, `cols: u16`, `focused: bool`, `integrated: bool`, `opened-by-caller: bool` |
| `pane-details` | `info: pane-info`, `session: option<u64>`, `host: option<string>`, `pid: option<u32>` |
| `launch` (variant) | 0 `profile(string)`, 1 `argv(list<string>)` |
| `terminal2.kinds`, `terminal2-guest.kinds2` (flags) | `command-started` = 1, `recording-resized` = 2, `detailed-loss` = 4, `capability-use` = 8 |
| `command-start` | `pane: u64`, `tab: u64`, `window: u64`, `command-line: option<string>`, `cwd: option<string>`, `started: u64` |
| `recording-resize` | `pane: u64`, `offset-ms: u64`, `rows: u16`, `cols: u16` |
| `loss-reason` (enum) | 0 `queue-full`, 1 `plugin-inactive`, 2 `host-limit` |
| `lost-detail` | `kinds: events.kinds`, `kinds2: kinds2`, `count: u64`, `reason: loss-reason` |
| `capability-use` | `plugin: string`, `capability: string`, `used: u32`, `denied: u32`, `first: u64`, `last: u64` |
| `terminal-event` (variant) | 0 `command-started(command-start)`, 1 `recording-resized(recording-resize)`, 2 `lost(lost-detail)`, 3 `capability-summary(list<capability-use>)` |

### 5.6 Functions of API 1.3 (views, capture of command output, channels to a host)

The world `service-ext3` (`crates/plugin-api/wit/worlds.wit`): everything of 5.5 plus the
interfaces of `views.wit` and `capture.wit`. Same envelope, same encoding; nothing in sections 2
to 4 changes and `protocol` stays 1 (section 8). The Rust shapes are `plugin_rpc::views` and
`plugin_rpc::capture`; one request and one response of every function are pinned in
`tests/fixtures/` (file names in the last column, without `.hex`).

| Name | Called by | Arguments | Result | Fixtures |
|---|---|---|---|---|
| `views.open-view` | plugin | `view: string`, `window: option<u64>`, `start: view-start` | `result<_, error>` | `request-views-open-view`, `response-views-open-view-unsupported` |
| `views.close-view` | plugin | `view: string` | `result<_, error>` | `request-views-close-view`, `response-ok` |
| `views.invalidate` | plugin | `view: string`, `source: option<string>` | `result<_, error>` | `request-views-invalidate`, `response-views-invalidate-denied` |
| `capture.run-info` | plugin | (none) | `result<run-details, error>` | `request-capture-run-info`, `response-capture-run-info` |
| `capture.set-capture` | plugin | `on: bool`, `options: capture-options` | `result<_, error>` | `request-capture-set-capture`, `response-capture-set-capture-unsupported` |
| `channels3.open-host` | plugin | `host: option<string>`, `plugin: string`, `name: string` | `result<u64, error>` | `request-channels3-open-host`, `response-channels3-open-host` |
| `channels3.close-detail` | plugin | `chan: u64` | `option<string>` | `request-channels3-close-detail`, `response-channels3-close-detail` |
| `views-guest.search` | host | `view: string`, `query: string`, `next: option<string>`, `max: u32` | `result<hits, string>` | `request-views-search`, `response-views-search` |
| `views-guest.timeline` | host | `view: string`, `source: string`, `anchor: option<string>`, `direction: direction`, `max: u32` | `result<page, string>` | `request-views-timeline`, `response-views-timeline` |
| `views-guest.details` | host | `view: string`, `source: string`, `block: string` | `result<block-details, string>` | `request-views-details`, `response-views-details` |
| `views-guest.on-view-action` | host | `view: string`, `source: string`, `block: string`, `action: string` | `result<_, string>` | `request-views-on-view-action`, `response-views-on-view-action-err` |
| `views-guest.on-view-closed` | host | `view: string` | (none) | `request-views-on-view-closed`, `response-unit` |
| `capture-guest.on-capture-events` | host | `events: list<capture-event>` | (none) | `request-on-capture-events`, `response-unit` |

The host-called functions are optional exports: a service that does not implement one answers
status 1 (`failed`), and the host treats that as "not provided" (a view's request is answered
with a sentence saying the plugin does not answer it; capture events are not delivered). The channel `channels3.open-host` answers is used
with `channels.send`, `channels.close` and `channels-guest.on-channel` exactly as one from
`channels.open`; `channels3.close-detail` then gives, once, the sentence that says why such a
channel closed or could not be opened (`none` when there is none, or for a channel the plugin did
not open). In the terminal window `channels3.open-host` opens the channel (a host by its ssh
alias only for plugins that come with the terminal); in the session daemon it answers
`error.unsupported`. Hosts of this version answer the three view functions `ok` once the grant and
the view's `[[views]]` declaration are checked (`denied` without either); the session daemon
answers them `error.unsupported`. `capture.run-info` answers what this process run is;
`capture.set-capture` answers, once the grant is checked (`denied` without it),
`error.unsupported` until capture of output is built.

Types (case indices from 0 in declaration order):

| Type | Layout |
|---|---|
| `view-start` (variant) | 0 `search(string)`, 1 `timeline(tuple<string, option<string>>)` |
| `tone` (enum) | 0 `normal`, 1 `accent`, 2 `warning`, 3 `error` |
| `hit` | `source: string`, `block: option<string>`, `title: string`, `detail: option<string>`, `excerpt: option<string>`, `badges: list<string>`, `tone: tone`, `at: option<u64>` |
| `hits` | `hits: list<hit>`, `next: option<string>`, `note: option<string>`, `pending: bool` |
| `output-tail` | `skipped: u64`, `bytes: list<u8>` |
| `output` | `bytes: list<u8>`, `cols: u16`, `cut-before: u64`, `tail: option<output-tail>` |
| `body` (variant) | 0 `output(output)`, 1 `lines(list<string>)`, 2 `missing(string)` |
| `block` | `id: string`, `command: string`, `detail: option<string>`, `badges: list<string>`, `tone: tone`, `started: option<u64>`, `ended: option<u64>`, `exit: option<s32>`, `body: body` |
| `direction` (enum) | 0 `older`, 1 `newer`, 2 `around` |
| `page` | `title: string`, `blocks: list<block>`, `older: bool`, `newer: bool`, `note: option<string>`, `pending: bool` |
| `field-value` (variant) | 0 `text(string)`, 1 `time(u64)`, 2 `duration-ms(u64)`, 3 `exit(s32)` |
| `block-details` | `title: string`, `fields: list<tuple<string, field-value>>`, `actions: list<tuple<string, string>>` |
| `host-kind` (enum) | 0 `gui`, 1 `daemon` |
| `run-details` | `run: string`, `host: host-kind`, `machine: string`, `user: string`, `uid: option<u32>`, `pid: u32`, `exe: string`, `dev-build: bool` |
| `fullscreen-mode` (enum) | 0 `marker`, 1 `keep` |
| `capture-options` | `head-bytes: u32`, `tail-bytes: u32`, `fullscreen: fullscreen-mode`, `unmarked: bool` |
| `command-begin` | `capture: u64`, `run: string`, `pane: u64`, `tab: u64`, `window: u64`, `cmd: u64`, `session: option<u64>`, `session-name: option<string>`, `window-title: option<string>`, `tab-title: option<string>`, `command: option<string>`, `cwd: option<string>`, `host: option<string>`, `profile: option<string>`, `user: option<string>`, `started: u64`, `cols: u16`, `rows: u16` |
| `end-state` (enum) | 0 `finished`, 1 `superseded`, 2 `pane-exited` |
| `command-end` | `capture: u64`, `pane: u64`, `state: end-state`, `exit: option<s32>`, `finished: u64`, `total-bytes: u64`, `typed-by: list<string>` |
| `output-data` | `capture: u64`, `pane: u64`, `ms: u32`, `bytes: list<u8>` |
| `output-cut` | `capture: u64`, `pane: u64`, `skipped: u64`, `sgr: list<u8>` |
| `fullscreen-span` | `capture: u64`, `pane: u64`, `ms: u64`, `bytes: u64` |
| `pane-resize` | `capture: u64`, `pane: u64`, `cols: u16`, `rows: u16` |
| `elevation` | `capture: u64`, `pane: u64`, `how: string`, `by: option<string>` |
| `slice-begin` | `capture: u64`, `pane: u64`, `run: string`, `started: u64`, `cols: u16`, `rows: u16` |
| `slice-finish` | `capture: u64`, `pane: u64`, `finished: u64`, `total-bytes: u64` |
| `lost-output` | `pane: u64`, `capture: option<u64>`, `bytes: u64` |
| `capture-event` (variant) | 0 `begin(command-begin)`, 1 `data(output-data)`, 2 `cut(output-cut)`, 3 `fullscreen(fullscreen-span)`, 4 `resize(pane-resize)`, 5 `end(command-end)`, 6 `elevated(elevation)`, 7 `slice(slice-begin)`, 8 `slice-end(slice-finish)`, 9 `lost(lost-output)` |

The limits the WIT states (a `data` event at most 64 KiB; a batch at most 256 events and 1 MiB;
`sgr` at most 256 bytes; the view limits of `views-guest`) are kept by the side that produces a
value and checked by the side that stores or shows it; the decoder itself accepts any length
that fits in the message.

### 5.7 Functions of API 1.4 (where a pane runs)

The world `service-ext4` (`crates/plugin-api/wit/worlds.wit`): everything of 5.6 plus the
interface `sessions3` of `remote.wit`. Same envelope, same encoding; nothing in sections 2 to 4
changes and `protocol` stays 1 (section 8). The Rust shapes are `plugin_rpc::place`; one request
and one response are pinned in `tests/fixtures/`.

| Name | Called by | Arguments | Result | Fixtures |
|---|---|---|---|---|
| `sessions3.pane-place` | plugin | `pane: u64` | `result<place, error>` | `request-sessions3-pane-place`, `response-sessions3-pane-place` |

Types (case indices from 0 in declaration order):

| Type | Layout |
|---|---|
| `service-link` (enum) | 0 `this-service`, 1 `other-computer`, 2 `other-account` |
| `service-pane` | `session: u64`, `pane: u64`, `link: service-link`, `read-only: bool`, `tmux: bool` |
| `place` (variant) | 0 `here`, 1 `session(service-pane)` |

The call needs the grant `terminal.info` (`denied` without it). It answers `error.gone` for a pane
the host does not have, and `error.unsupported` for a pane of a session window whose ids in the
service the window does not know yet. In the session service every pane is `session` with the
service's own ids and `this-service`.

### 5.8 Functions of API 1.5 (folders with times, running programs)

The world `service-ext5` (`crates/plugin-api/wit/worlds.wit`): everything of 5.7 plus the
interfaces `fs2` and `processes` of `service.wit`. Same envelope, same encoding; nothing in
sections 2 to 4 changes and `protocol` stays 1 (section 8). The Rust shapes, and the two calls on
`PluginConn`, are `plugin_rpc::procs`. No fixtures are pinned for them yet.

| Name | Called by | Arguments | Result |
|---|---|---|---|
| `fs2.list-dir-timed` | plugin | `path: string` | `result<list<dir-entry>, error>` |
| `processes.list-running` | plugin | `names: list<string>` | `result<list<process-info>, error>` |

Types:

| Type | Layout |
|---|---|
| `dir-entry` | `name: string`, `is-folder: bool`, `size: u64`, `modified-ms: u64` |
| `process-info` | `pid: u32`, `parent: u32`, `started: u64`, `cwd: option<string>`, `name: string`, `ancestors: list<u32>` |

`fs2.list-dir-timed` follows the rules of `fs.list-dir` (the grant `fs.read:<dir>/<pattern>`, at
most 4096 entries) and sorts by modification time, newest first, before it cuts the list.
`processes.list-running` needs the grant `processes.list:<name>,...` covering every name asked for
(`denied` otherwise; an empty list asks for every declared name), answers `limited` beyond 4 calls
a second, and returns at most 256 processes and 256 KiB.

### 5.9 Functions of API 1.6 (shares, quiet channels to a host, ssh panes)

The world `service-ext6` (`crates/plugin-api/wit/worlds.wit`): everything of 5.8 plus the
interfaces of `hosts.wit`. Same envelope, same encoding; nothing in sections 2 to 4 changes and
`protocol` stays 1 (section 8). The Rust shapes are `plugin_rpc::hosts`. No fixtures are pinned
for them yet.

| Name | Called by | Arguments | Result |
|---|---|---|---|
| `shares.read` | plugin | `plugin: string`, `name: string` | `result<list<u8>, error>` |
| `channels4.open-host-quiet` | plugin | `host: string`, `plugin: string`, `name: string`, `timeout-ms: u32` | `result<u64, error>` |
| `channels4.close-kind` | plugin | `chan: u64` | `option<reach-kind>` |
| `terminal3.open-ssh` | plugin | `request: ssh-open` | `result<u64, error>` |
| `profiles2.set-profiles` | plugin | `profiles: list<profile2>` | `result<_, error>` |
| `capture2-guest.on-pane-via` | host | `vias: list<pane-via>` | (none) |
| `terminal3-guest.on-ssh-marks-failed` | host | `pane: u64`, `alias: string` | (none) |
| `views2-guest.selected-at-first` | host | `view: string`, `query: string` | `option<u32>` |

Types (case indices from 0 in declaration order):

| Type | Layout |
|---|---|
| `reach-kind` (enum) | 0 `offline`, 1 `needs-sign-in`, 2 `host-key-unknown`, 3 `host-key-changed`, 4 `no-program`, 5 `too-old`, 6 `no-plugin`, 7 `refused`, 8 `other` |
| `ssh-marks` (enum) | 0 `plain`, 1 `posix`, 2 `powershell` |
| `placement` (enum) | 0 `new-tab`, 1 `split-right`, 2 `split-down`, 3 `new-window` |
| `ssh-launch` | `alias: string`, `wsl-distro: option<string>`, `marks: ssh-marks`, `target: option<string>`, `jump: option<string>`, `group: option<string>` |
| `ssh-open` | `launch: ssh-launch`, `placement: placement`, `window: option<u64>` |
| `pane-via` | `run: string`, `pane: u64`, `alias: string`, `env: option<string>`, `target: option<string>`, `jump: option<string>`, `group: option<string>`, `marks: string`, `source: string` |
| `profile2` | `name: string`, `argv: list<string>`, `cwd: option<string>`, `env: list<key-value>`, `keywords: string`, `theme: option<string>`, `ssh: option<ssh-launch>` |

`shares.read` answers the file `shared/<name>` of the publishing plugin's data folder, at most
256 KiB, as it is. Both plugins must come with the terminal and declare the share (`[[share]]`
without `plugin` in the publisher's manifest, with it in the reader's); otherwise
`error.denied`. A publisher that is not installed or is switched off is
`error.unsupported("unavailable")`; a file that does not exist yet is `error.gone`; a name that is
not one, a link, a folder or a larger file is `error.invalid`.
`channels4.open-host-quiet` opens a channel as `channels3.open-host` with a host does, without any
question to the person; the wait is held to 1000 to 30000 milliseconds; the session daemon answers
`error.unsupported`. `channels4.close-kind` gives, once, why a channel this plugin opened to a host
closed, as a kind (`none` when there is none). `terminal3.open-ssh` needs the grant
`pane.open:ssh` (and `pane.open:wsl` with a WSL distribution); the host checks the alias, refuses
`target` and `jump` over 300 bytes and `group` over 64 bytes with `error.invalid`, cleans the
texts, and builds the program and its arguments itself; marks other than `plain` are honoured only
for plugins that come with the terminal. The host-called functions are optional exports: a
service that does not implement one answers status 1 (`failed`), and the host stops calling it.
`on-pane-via` carries at most 256 records and goes only to plugins granted `terminal.capture`;
`on-ssh-marks-failed` goes only to the plugin that opened the pane.
`selected-at-first` is asked right after `views-guest.search` answered a first page (`next` was
`none`), before anything else is asked of the plugin; its answer is an index into that page's
hits, the one selected when the page is shown (`none`, or an index past the page: the first).

### 5.10 Functions of API 1.7 (an icon for a status item)

The world `service-ext7` (`crates/plugin-api/wit/worlds.wit`): everything of 5.9 plus the
interface `ui2` of `ui2.wit`. Same envelope, same encoding; nothing in sections 2 to 4 changes and
`protocol` stays 1 (section 8). The Rust shapes, and the call on `PluginConn`, are
`plugin_rpc::status`; the Go service package has `Conn.SetStatusIcon`. No fixtures are pinned for
it yet.

| Name | Called by | Arguments | Result |
|---|---|---|---|
| `ui2.set-status-icon` | plugin | `item: string`, `window: option<u64>`, `icon: option<status-icon>`, `short: option<string>` | `result<_, error>` |

Types (case indices from 0 in declaration order):

| Type | Layout |
|---|---|
| `status-icon` (enum) | 0 `check`, 1 `cross`, 2 `robot`, 3 `shield`, 4 `record`, 5 `plug`, 6 `people`, 7 `lock`, 8 `alert`, 9 `bell`, 10 `search` |

The call follows the rules of `ui.set-status`: the grant `ui.status`, an item the manifest
declares (`invalid` otherwise), the same limit of 10 updates a second per item, shared by the two
calls. An icon index past 10 does not decode: the host answers status 1 (`failed`) and keeps
nothing, never a guessed icon. `short` is cut to 12 characters after control and
bidirectional-formatting characters are removed. A host older than API 1.7 answers status 1 with
`unknown function ui2.set-status-icon`; a service goes on without the icon then. The session
daemon answers `error.unsupported`, as for every `ui` call.

### 5.11 Functions of API 1.8 (own program, a pane's repository, the icon `branch`)

The world `service-ext8` (`crates/plugin-api/wit/worlds.wit`): everything of 5.10 plus the
interfaces `own-program` and `git` of `service.wit` and `ui3` of `ui3.wit`. Same envelope, same
encoding; nothing in sections 2 to 4 changes and `protocol` stays 1 (section 8). The Rust shapes,
and the calls on `PluginConn`, are `plugin_rpc::own`; the Go service package has
`Conn.OpenOwnProgram`, `Conn.PaneState` and `Conn.SetStatusIcon3`. No fixtures are pinned for them
yet.

| Name | Called by | Arguments | Result |
|---|---|---|---|
| `own-program.open` | plugin | `args: list<string>`, `cwd: option<string>`, `placement: placement`, `window: option<u64>` | `result<u64, error>` |
| `git.pane-state` | plugin | `pane: u64` | `result<option<repository-state>, error>` |
| `ui3.set-status-icon` | plugin | `item: string`, `window: option<u64>`, `icon: option<status-icon>`, `short: option<string>` | `result<_, error>` |

Types (case indices from 0 in declaration order):

| Type | Layout |
|---|---|
| `placement` (enum, of `terminal`) | 0 `new-tab`, 1 `split-right`, 2 `split-down`, 3 `new-window` |
| `repository-state` | `root: string`, `branch: option<string>`, `commit: option<string>`, `follows: option<string>`, `ahead: option<u32>`, `behind: option<u32>`, `staged: u32`, `changed: u32`, `untracked: u32`, `conflicts: u32`, `stashes: u32`, `state-read: bool`, `why-not: option<string>` |
| `status-icon` of `ui3` (enum) | 0 to 10 as in 5.10, 11 `branch` |

`own-program.open` starts the plugin's own executable, which the host finds from the manifest, with
`args`. It answers `error.denied` unless the plugin comes with the terminal and holds
`pane.open:<the executable's file name>`, `error.invalid` for arguments or a folder
`terminal.open` would refuse, and `error.unsupported` in the session daemon.

`git.pane-state` needs `process.spawn:git` and `terminal.info` (`error.denied` otherwise). A pane
whose folder is in no repository answers `ok` with `none` (the bytes `00 00`). It answers
`error.gone` for a pane the host does not have, `error.unsupported` when no folder of this
computer is known for the pane and in the session daemon, and `error.limited` beyond 4 calls a
second or while another call of the plugin runs. `why-not` is `settings`, `no-git`, `failed` or
`timed-out`; a service treats any other text as `failed`.

`ui3.set-status-icon` is `ui2.set-status-icon` (5.10) with one icon more; an index past 11 does not
decode. A host older than API 1.8 answers each of the three with status 1 and
`unknown function <name>`.

## 6. Worked examples

`Hello{protocol 1, api "1.0.0-draft.1", granted ["fs.read:~/.ssh/config",
"process.spawn:ssh"], nonce 0x0123456789abcdef}` (`control-hello.hex`):

```
01                      tag 1 (Hello)
01 00                   protocol 1 (u16 LE)
0d 00 00 00             api length 13 (u32 LE)
31 2e 30 ... 2e 31      "1.0.0-draft.1"
02 00 00 00             2 capabilities (u32 LE)
15 00 00 00  66 73 ...  21 bytes "fs.read:~/.ssh/config"
11 00 00 00  70 72 ...  17 bytes "process.spawn:ssh"
ef cd ab 89 67 45 23 01 nonce (u64 LE)
```

Request `fs.open("~/.ssh/config", read)` on plugin channel 2
(`frame-request-fs-open.hex`):

```
17 00 00 00             payload length 23
02 00 00 00             channel 2
03                      OPEN|END
07 66 73 2e 6f 70 65 6e name: LEB128 length 7, "fs.open"
0d 7e 2f ... 69 67      path: LEB128 length 13, "~/.ssh/config"
00                      open-mode.read
```

Its response, with the descriptor beside it (`frame-response-fs-open.hex`):

```
03 00 00 00  02 00 00 00  0a    length 3, channel 2, END|HANDLE
00                              status: returned
00 00                           result ok, u32 0
```

## 7. Fixtures

`tests/fixtures/*.hex`: `#` starts a comment to the end of the line; the rest
is pairs of hex digits with any whitespace between pairs. Each file is one
byte string; its first comment line says what it encodes. `tests/golden.rs`
checks the Rust encoder and decoder against them. Files: `control-*` (every
control message), `frame-*` (whole frames), `request-*` and `response-*`
(call payloads; the API 1.1 ones are listed in 5.5, the API 1.3 ones in 5.6, the API 1.4
ones in 5.7; API 1.5 to API 1.8 have none yet),
`value-integers`.

## 8. Versioning

`protocol` is 1. Any change to sections 2 to 5 bumps it, and both sides
require equality. Adding functions (new names) is not a wire change; the
WIT API version in `Hello`/`Ready` governs which functions exist.
